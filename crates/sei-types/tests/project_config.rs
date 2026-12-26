use sei_types::config::ProjectConfig;

#[test]
fn project_config_parses_declarations_but_cannot_approve_them() {
    let config: ProjectConfig = serde_json::from_str(
        r#"{
        "worktree":{"sharedPaths":[".vscode"],"copyInclude":[".worktreeinclude"]},
        "hooks":{"setup":[{"cmd":"cargo fetch","async":false}]},
        "services":[{"name":"docs","cmd":"serve","stopOnSettle":true}],
        "automations":[],
        "relay":{"enabled":true,"endpoint":"relay.example:443","use_tls":true,"public_use_tls":true}
    }"#,
    )
    .unwrap();
    assert_eq!(config.hooks.setup[0].cmd, "cargo fetch");
    assert!(serde_json::from_str::<ProjectConfig>(r#"{"trusted":true}"#).is_err());
    for path in [
        "../keys",
        "/tmp/secrets",
        "C:\\secrets",
        "nested/../../escape",
    ] {
        let value = serde_json::json!({"worktree":{"sharedPaths":[path]}});
        assert!(serde_json::from_value::<ProjectConfig>(value).is_err());
    }
}
