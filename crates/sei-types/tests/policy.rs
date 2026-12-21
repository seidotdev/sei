use sei_types::policy::Policy;

#[test]
fn policy_config_rejects_negative_nan_budget_and_wildcard_grants() {
    for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert!(sei_types::policy::SpendingLimit::try_from(invalid).is_err());
    }
    let good = r#"{"budget":{"maxUsdPerDay":0},"runaway":{"turnBackstopSec":300},"outboundGrants":["git:push:refs/heads/topic"]}"#;
    assert!(serde_json::from_str::<Policy>(good).is_ok());
    for bad in [
        r#"{"budget":{"maxUsdPerDay":-1}}"#,
        r#"{"budget":{"maxUsdPerTaskEstimated":NaN}}"#,
        r#"{"budget":{"maxTokensPerTask":-1}}"#,
        r#"{"runaway":{"perInferenceTimeoutSec":0}}"#,
        r#"{"runaway":{"turnBackstopSec":0}}"#,
        r#"{"outboundGrants":["git:push:*"]}"#,
        r#"{"sharedResultReadProjects":["*"]}"#,
    ] {
        assert!(serde_json::from_str::<Policy>(bad).is_err(), "{bad}");
    }
}

#[test]
fn flattened_settings_cannot_issue_diary_read_grants() {
    use sei_types::policy::DiaryReadGrant;
    let grant = serde_json::json!({
        "sourceSessionId":"agt_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        "taskId":"wrk_01ARZ3NDEKTSV4RRFFQ69G5FAV"
    });
    let raw = serde_json::json!({"diaryReadGrants":[grant],"theme":"old"});
    let policy: Policy = serde_json::from_value(raw).unwrap();
    assert!(!policy.settings.contains_key("diaryReadGrants"));
    let saved = serde_json::to_value(policy).unwrap();
    assert_eq!(saved["theme"], "old");
    assert!(saved.get("diaryReadGrants").is_none());
    let mut bad = grant.clone();
    bad["projectWide"] = true.into();
    assert!(serde_json::from_value::<DiaryReadGrant>(bad).is_err());
    assert!(serde_json::from_value::<DiaryReadGrant>(grant).is_ok());
}
