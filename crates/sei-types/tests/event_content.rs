use sei_types::event::EventContent;
use serde_json::json;

#[test]
fn appends_require_the_payload_for_the_declared_kind() {
    for kind in [
        "tool.call",
        "tool.result",
        "execution.observed",
        "handoff",
        "message.system",
    ] {
        assert!(
            serde_json::from_value::<EventContent>(json!({"kind":kind,"payload_json":{}})).is_err()
        );
    }
    let frame = json!({"kind":"tool.call","payload_json":{"tool_call_id":"abc","tool_name":"read",
        "input":"unparsed","input_is_raw_string":true,"producer":{"provider":null,"api":null,"model":null}}});
    let parsed: EventContent = serde_json::from_value(frame.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), frame);
}

#[test]
fn handoff_rejects_overlapping_ranges_and_duplicate_exceptions() {
    let range = json!({"segment_id":2,"from_stream_seq":1,"to_stream_seq":3,"mode":"direct"});
    let mut intent = json!({"kind":"handoff","payload_json":{"phase":"intent","handoff_id":"h",
        "target_physical_session_id":"psn_01ARZ3NDEKTSV4RRFFQ69G5FAV","target_native_id":null,
        "delivery_mode":"inline","ranges":[range],"exceptions":[],"projection_version":1,
        "projection_digest":"0000000000000000000000000000000000000000000000000000000000000000"}});
    assert!(serde_json::from_value::<EventContent>(intent.clone()).is_ok());
    intent["payload_json"]["ranges"] = json!([range, range]);
    assert!(serde_json::from_value::<EventContent>(intent.clone()).is_err());
    intent["payload_json"]["ranges"] = json!([range]);
    let e = json!({"event_id":"evt_01ARZ3NDEKTSV4RRFFQ69G5FAV","mode":"omitted"});
    intent["payload_json"]["exceptions"] = json!([e, e]);
    assert!(serde_json::from_value::<EventContent>(intent).is_err());
}

#[test]
fn coverage_checks_exceptions_against_the_frozen_path() {
    use sei_types::event::Handoff;
    let event = json!({"phase":"intent","handoff_id":"h",
        "target_physical_session_id":"psn_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        "target_native_id":null,"delivery_mode":"inline",
        "ranges":[{"segment_id":2,"from_stream_seq":3,"to_stream_seq":5,"mode":"direct"}],
        "exceptions":[{"event_id":"evt_01ARZ3NDEKTSV4RRFFQ69G5FAV","mode":"omitted"}],
        "projection_version":1,"projection_digest":"0000000000000000000000000000000000000000000000000000000000000000"});
    let intent: Handoff = serde_json::from_value(event).unwrap();
    let segment = |id| sei_types::store::ReadSegment {
        segment_id: id,
        after_stream_seq: 1,
        through_stream_seq: 5,
    };
    let path = [segment(2)];
    assert!(
        intent
            .validate_coverage(&path, |_, seq| [2, 5].contains(&seq), |_| Some((2, 4)))
            .is_ok()
    );
    assert!(
        intent
            .validate_coverage(&path, |_, _| true, |_| Some((2, 2)))
            .is_err()
    );
    assert!(
        intent
            .validate_coverage(&path, |_, _| false, |_| Some((2, 4)))
            .is_err()
    );
    assert!(
        intent
            .validate_coverage(&[segment(1)], |_, _| true, |_| Some((2, 4)))
            .is_err()
    );
}
