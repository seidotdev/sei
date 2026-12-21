use sei_types::event::ExecutionObservation;
use serde_json::json;

#[test]
fn losing_observation_never_confirms_that_a_tool_stopped() {
    let mut event = json!({
        "scope":"tool", "phase":"observation_lost", "tool_call_id":"call_a",
        "outcome":"unknown", "reason":"transport_closed",
        "capture":{"source":"host","completeness":"partial"}
    });
    assert!(serde_json::from_value::<ExecutionObservation>(event.clone()).is_ok());
    event["outcome"] = json!("succeeded");
    assert!(serde_json::from_value::<ExecutionObservation>(event.clone()).is_err());
    event["phase"] = json!("started");
    assert!(serde_json::from_value::<ExecutionObservation>(event.clone()).is_err());
    event.as_object_mut().unwrap().remove("outcome");
    event.as_object_mut().unwrap().remove("tool_call_id");
    assert!(serde_json::from_value::<ExecutionObservation>(event).is_err());
}

#[test]
fn newer_events_preserve_unrecognized_fields_without_decoding() {
    use sei_types::schema::ReadEvent;
    let input = json!({"schema_version":999,"kind":"later.kind","payload_json":{"new":[1,2]}});
    let event: ReadEvent = serde_json::from_value(input.clone()).unwrap();
    assert!(matches!(event, ReadEvent::Newer(_)));
    assert_eq!(serde_json::to_value(event).unwrap(), input);
    assert!(
        serde_json::from_value::<ReadEvent>(json!({"schema_version":1,"kind":"later.kind"}))
            .is_err()
    );
}
