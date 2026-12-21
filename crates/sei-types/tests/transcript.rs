use sei_types::transcript::{Event, Target, import, project};
use serde_json::{Value, json};

fn round_trip(data: Value, host_kind: &str) -> sei_types::event::EventContent {
    let event = json!({"provenance":{"record_index":8,"block_index":2,"source_id":"msg-9","harness":"h"}, "data":data});
    let portable: Event = serde_json::from_value(event.clone()).unwrap();
    let host = import(portable).unwrap();
    let stored = serde_json::to_value(host).unwrap();
    assert_eq!(stored["kind"], host_kind);
    let host = serde_json::from_value(stored).unwrap();
    assert_eq!(
        serde_json::to_value(project(&host, Target::Archive).unwrap()).unwrap(),
        event
    );
    host
}

#[test]
fn system_content_retains_its_privilege_boundary() {
    let host = round_trip(
        json!({"kind":"message","role":"system","text":"policy","content_blocks":[]}),
        "message.system",
    );
    assert_eq!(
        serde_json::to_value(&host).unwrap()["payload_json"]["privileged"],
        true
    );
    assert_eq!(
        project(&host, Target::Handoff).unwrap_err().dropped["privileged"],
        1
    );
}

#[test]
fn transcript_evidence_survives_storage_without_activating_it() {
    let producer = json!({"provider":"p","api":"a","model":"m"});
    let text = json!([{"type":"text","text":"failed"}]);
    let cases = [
        (
            "message.user",
            json!({"kind":"message","role":"user","text":"inspect","content_blocks":text}),
        ),
        (
            "message.assistant",
            json!({"kind":"message","role":"assistant","text":"inspecting","content_blocks":[],"producer":producer}),
        ),
        (
            "tool.call",
            json!({"kind":"tool_call","tool_call_id":"a","tool_name":"read","producer":producer,"input":{"path":"one"},"input_is_raw_string":false}),
        ),
        (
            "tool.call",
            json!({"kind":"tool_call","tool_call_id":"b","tool_name":"read","namespace":"fs","producer":producer,"input":"two","input_is_raw_string":true}),
        ),
        (
            "tool.result",
            json!({"kind":"tool_result","tool_call_id":"b","is_error":true,"content_blocks":text,"exit_code":1}),
        ),
        (
            "tool.result",
            json!({"kind":"tool_result","tool_call_id":"a","is_error":false,"content_blocks":[],"blob_sha256":"abc"}),
        ),
        (
            "message.thinking",
            json!({"kind":"thinking","visibility":"readable","text":"private","producer":producer}),
        ),
        (
            "message.thinking",
            json!({"kind":"thinking","visibility":"redacted","producer":producer}),
        ),
        (
            "message.thinking",
            json!({"kind":"thinking","visibility":"encrypted","producer":producer,"replay_signature":{"provider":"p","api":"a","model":"m","opaque":"signature"}}),
        ),
        (
            "compaction",
            json!({"kind":"compaction","boundary_stream_seq":42,"source_subtype":"summary","summary_text":"checked"}),
        ),
        (
            "context",
            json!({"kind":"context","privileged":true,"source":"environment","content_blocks":text}),
        ),
        (
            "provider.unhandled",
            json!({"kind":"opaque","raw_kind":"new_frame","raw_protocol":"v2","vendor_ext":{"allowed":123}}),
        ),
    ];
    for (kind, data) in cases {
        let host = round_trip(data, kind);
        let category = match kind {
            "message.thinking" => "thinking",
            "provider.unhandled" => "opaque",
            "context" => "privileged",
            "tool.call" | "tool.result" => "tool_history",
            _ => {
                assert_eq!(
                    serde_json::to_value(project(&host, Target::Handoff).unwrap()).unwrap(),
                    serde_json::to_value(project(&host, Target::Archive).unwrap()).unwrap()
                );
                continue;
            }
        };
        let loss = project(&host, Target::Handoff).unwrap_err();
        assert_eq!(loss.dropped[category], 1);
    }
}

#[test]
fn unmappable_evidence_reports_loss_without_quoting_its_body() {
    let event = json!({"data":{"kind":"thinking","visibility":"redacted","text":"secret", "producer":{"provider":null,"api":null,"model":null}}});
    let loss = sei_types::transcript::decode(event).unwrap_err();
    assert_eq!(loss.dropped["invalid_transcript"], 1);
    assert!(!serde_json::to_string(&loss).unwrap().contains("secret"));
    let host = serde_json::from_value(json!({"kind":"context.reset","payload_json":{"secret":1}}))
        .unwrap();
    assert_eq!(
        project(&host, Target::Archive).unwrap_err().dropped["host_event"],
        1
    );
}

#[test]
fn append_and_import_enforce_the_same_retention_rules() {
    let invalid = json!({"visibility":"redacted","text":"private","producer":{"provider":null,"api":null,"model":null}});
    assert!(
        serde_json::from_value::<sei_types::event::EventContent>(
            json!({"kind":"message.thinking","payload_json":invalid})
        )
        .is_err()
    );
    let extended = json!({"data":{"kind":"message","role":"user","text":"hi","content_blocks":[],"new_control":"hidden"}});
    assert_eq!(
        sei_types::transcript::decode(extended).unwrap_err().dropped["unmapped_field"],
        1
    );
}

#[test]
fn offline_signature_replay_needs_verified_origin_and_destination() {
    use sei_types::transcript::{Producer, native_signature};
    let producer = json!({"provider":"p","api":"a","model":"m"});
    let host = round_trip(
        json!({"kind":"thinking","visibility":"encrypted","producer":producer,
        "replay_signature":{"provider":"p","api":"a","model":"m","opaque":"signed"}}),
        "message.thinking",
    );
    let mut target: Producer = serde_json::from_value(producer).unwrap();
    assert!(native_signature(&host, "h", &target, |sig| sig.opaque == "signed").is_ok());
    assert!(native_signature(&host, "h", &target, |_| false).is_err());
    assert!(native_signature(&host, "other", &target, |_| true).is_err());
    target.model = None;
    assert!(native_signature(&host, "h", &target, |_| true).is_err());
}

#[test]
fn offline_call_ids_pair_by_source_when_sessions_reuse_ids() {
    use sei_types::transcript::remap_tool_pairs;
    let call = json!({"kind":"tool_call","tool_call_id":"7","tool_name":"read","producer":{"provider":null,"api":null,"model":null},"input":{},"input_is_raw_string":false});
    let result =
        json!({"kind":"tool_result","tool_call_id":"7","content_blocks":[],"is_error":false});
    let mut events = Vec::new();
    for (session, data) in [
        ("s1", &call),
        ("s2", &call),
        ("s2", &result),
        ("s1", &result),
    ] {
        let host = sei_types::transcript::decode(
            json!({"data":data,"provenance":{"record_index":0,"source_session":session}}),
        )
        .unwrap();
        events.push(project(&host, Target::Archive).unwrap());
    }
    assert_eq!(
        remap_tool_pairs(&mut events[..3]),
        Err("unpaired_tool_record")
    );
    remap_tool_pairs(&mut events).unwrap();
    let ids: Vec<_> = events
        .into_iter()
        .map(|e| serde_json::to_value(e).unwrap()["data"]["tool_call_id"].clone())
        .collect();
    assert_eq!(ids[0], ids[3]);
    assert_eq!(ids[1], ids[2]);
    assert_ne!(ids[0], ids[1]);
}

#[test]
fn native_confirmation_requires_native_ranges_and_evidence() {
    use sei_types::event::EventContent;
    let range = json!({"segment_id":1,"from_stream_seq":2,"to_stream_seq":4,"mode":"native"});
    let mut confirmation =
        json!({"kind":"native.confirmed","payload_json":{"ranges":[range],"evidence":"turn_ack"}});
    assert!(serde_json::from_value::<EventContent>(confirmation.clone()).is_ok());
    confirmation["payload_json"]["ranges"][0]["mode"] = json!("direct");
    assert!(serde_json::from_value::<EventContent>(confirmation.clone()).is_err());
    confirmation["payload_json"] = json!({});
    assert!(serde_json::from_value::<EventContent>(confirmation).is_err());
}
