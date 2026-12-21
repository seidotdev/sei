use sei_types::sanitize::canonical_content_sha256;
use serde_json::json;

#[test]
fn canonical_content_sha256_is_key_order_invariant() {
    let hash = |v| canonical_content_sha256(&v).unwrap();
    assert_eq!(
        hash(json!({})),
        "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
    );
    assert_eq!(hash(json!({"b":2,"a":1})), hash(json!({"a":1,"b":2})));
    // RFC 8785 compares UTF-16 code units, including surrogate pairs.
    assert_eq!(
        hash(json!({"\u{e000}":2,"😀":1})),
        "04208f6cdb854e2ab1b07dd3633a39dec854344fe72824cf7f2fdb4e2e33129e"
    );
    assert_ne!(hash(json!({"a":2})), hash(json!({"a":1})));
}
