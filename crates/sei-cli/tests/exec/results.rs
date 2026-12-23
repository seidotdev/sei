//! What one Task finds out and another one looks for, through the real CLI, daemon and Worker.
use super::tasks::{create, ready, run};
use super::*;
use serde_json::{Value, json};

#[test]
fn a_finding_reaches_another_task_until_the_user_rejects_it() {
    let (dir, project, log, _up) = ready();
    let dir = dir.path();
    let answer = |args: &[&str]| -> Value {
        let out = sei(dir, "hang", args);
        assert!(out.status.success(), "{}", text(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap_or_default()
    };
    // The model asks for this, and gets that back.
    let asks = |title: &str, tool: &str, given: Value| -> Value {
        let objective = format!("fake:diary {tool} {given}");
        let task = create(dir, &project, &["--objective", &objective, title]);
        let (code, _, said) = run(dir, &task, &["--pass-env", "SYNTH_SECRET"]);
        assert_eq!(code, 0, "{said}");
        let got = fs::read(log.with_extension("log.diary")).unwrap();
        let got: Value = serde_json::from_slice(&got).unwrap();
        let told = got["contentItems"][0]["text"].as_str().unwrap();
        assert_eq!(got["success"], true, "{told}");
        serde_json::from_str(told).unwrap()
    };
    let set = [
        "project", "results", &project, "--share", "on", "--read", "on",
    ];
    let is = answer(&set);
    assert!(is["share"] == true && is["read"] == true, "{is}");

    // The model knows the secret from its environment; Sei never saw it in the objective.
    let found =
        json!({ "title": "The write lock", "summary": "SQLite held it; key $SYNTH_SECRET" });
    let kept = asks("first", "sei_share_finding", found);
    assert_eq!(kept["shared"], true, "{kept}");
    let look = || {
        asks(
            "second",
            "sei_find_results",
            json!({ "query": "write lock" }),
        )
    };
    let page = look();
    let one = &page["results"][0];
    assert_eq!(
        (&one["result"], &one["checked"]),
        (&kept["result"], &json!(false))
    );
    assert_eq!(one["summary"], "SQLite held it; key [REDACTED]");
    let all = answer(&["results", "list", &project, "--json"]);
    assert!(
        all[0]["shared"] == true && all[0]["title"] == "The write lock",
        "{all}"
    );

    let result = kept["result"].as_str().unwrap();
    answer(&["results", "verify", result]);
    assert_eq!(look()["results"][0]["checked"], true);
    answer(&["results", "reject", result]);
    let page = look();
    assert!(
        page["results"] == json!([]) && page["has_more"] == false,
        "{page}"
    );
}
