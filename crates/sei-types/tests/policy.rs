use sei_types::policy::Policy;

#[test]
fn policy_config_rejects_negative_nan_budget_and_wildcard_grants() {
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
