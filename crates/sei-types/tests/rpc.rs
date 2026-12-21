use sei_types::envelope::Envelope;
use serde_json::{Value, json};

#[test]
fn rpc_wire_examples_round_trip_and_inconsistent_replies_fail() {
    for frame in [
        json!({"t":"req","id":"r_1","method":"agent.send","params":{"text":"Hi"}}),
        json!({"t":"res","id":"r_1","ok":true,"result":null}),
        json!({"t":"res","id":"r_1","ok":false,"error":{"code":"GATE_REQUIRED","message":"approval required","retryable":false}}),
        json!({"t":"evt","sub_id":"sub_1","topic":"agent.timeline","ephemeral":false,"seq":2,"cursor":"offset","data":{}}),
        json!({"t":"evt","sub_id":"sub_1","topic":"agent.delta","ephemeral":true,"data":{}}),
        json!({"t":"cancel","id":"r_2"}),
    ] {
        let decoded: Envelope = serde_json::from_value(frame.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), frame);
    }
    for frame in [
        json!({"t":"res","id":"r_1","ok":true}),
        json!({"t":"res","id":"r_1","ok":true,"result":null,"error":{"code":"INTERNAL","message":"unknown","retryable":false}}),
        json!({"t":"res","id":"r_1","ok":false,"result":null}),
        json!({"t":"res","id":"r_1","ok":true,"error":{}}),
        json!({"t":"evt","sub_id":"s","topic":"agent.timeline","ephemeral":false,"data":Value::Null}),
    ] {
        assert!(serde_json::from_value::<Envelope>(frame).is_err());
    }
}
