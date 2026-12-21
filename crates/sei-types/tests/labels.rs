use sei_types::sanitize::sanitize_device_label;

#[test]
fn sanitize_device_label_strips_control_and_bidi_spoofing() {
    assert_eq!(
        sanitize_device_label(" test\u{202e}\n laptop ").unwrap(),
        "test laptop"
    );
    assert!(sanitize_device_label(" \u{2066}\t ").is_err());
    let boundary = "a".repeat(63);
    assert_eq!(
        sanitize_device_label(&format!("{boundary}🛰")).unwrap(),
        boundary
    );
}
