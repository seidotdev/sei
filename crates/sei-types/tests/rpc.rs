use sei_types::{
    envelope::{Envelope, RPC_SCHEMA},
    error::ErrorCode,
};
use serde_json::Value;

#[test]
fn rpc_wire_examples_round_trip_and_inconsistent_replies_fail() {
    let frames: Value = serde_json::from_str(include_str!("fixtures/rpc.json")).unwrap();
    for frame in frames["valid"].as_array().unwrap() {
        let decoded: Envelope = serde_json::from_value(frame.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), *frame);
    }
    for frame in frames["invalid"].as_array().unwrap() {
        assert!(
            serde_json::from_value::<Envelope>(frame.clone()).is_err(),
            "{frame}"
        );
    }
    let schema: Value = serde_json::from_str(RPC_SCHEMA).unwrap();
    for name in schema["$defs"]["error"]["properties"]["code"]["enum"]
        .as_array()
        .unwrap()
    {
        let code: ErrorCode = serde_json::from_value(name.clone()).unwrap();
        assert_eq!(serde_json::to_value(code).unwrap(), *name);
    }
}
