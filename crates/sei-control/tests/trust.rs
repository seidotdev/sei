use sei_control::trust::{self, TrustError};
use sei_types::store::RegisteredProject;
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

fn project(root: &Path, key: &str) -> RegisteredProject {
    RegisteredProject {
        project_id: "prj_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
        coordinator_id: "agt_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
        coordinator_slug: "demo".into(),
        canonical_key: key.into(),
        root_path: root.to_str().unwrap().into(),
    }
}

fn snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            files.push((path.display().to_string(), fs::read(&path).unwrap()));
        }
    }
    files.sort();
    files
}

#[test]
fn untrusted_repo_blocks_sei_json_hooks_services_tasks_until_approved() {
    let dir = tempfile::tempdir().unwrap();
    let (home, root) = (dir.path().join("space"), dir.path().join("repo"));
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(root.join(".claude/skills/lint")).unwrap();
    fs::write(
        root.join("sei.json"),
        r#"{"hooks":{"setup":[{"cmd":"pnpm install"}]},"services":[{"name":"web","cmd":"pnpm dev"}],
            "automations":[{"title":"Audit"}]}"#,
    )
    .unwrap();
    fs::write(
        root.join(".mcp.json"),
        r#"{"mcpServers":{"db":{"command":"db-mcp"}}}"#,
    )
    .unwrap();
    fs::write(root.join(".claude/skills/lint/SKILL.md"), "lint").unwrap();
    let demo = project(&root, "git:h/a/demo");
    let before = snapshot(&root);

    // Nothing runs before approval, and the review names every source and what it enables.
    assert!(trust::approved(&home, &demo).unwrap().is_none());
    let review = trust::review(&root).unwrap();
    let grants: Vec<_> = review
        .sources
        .iter()
        .flat_map(|s| s.grants.iter().map(String::as_str))
        .collect();
    assert_eq!(
        review
            .sources
            .iter()
            .map(|s| s.path.as_str())
            .collect::<Vec<_>>(),
        [".claude/skills/lint/SKILL.md", ".mcp.json", "sei.json"]
    );
    for expected in [
        "hook setup: pnpm install",
        "service web: pnpm dev",
        "automation Audit",
        "MCP server db: db-mcp",
    ] {
        assert!(grants.contains(&expected), "{expected} in {grants:?}");
    }

    // Approval pins the reviewed content, identity included.
    assert!(matches!(
        trust::approve(&home, &demo, "stale"),
        Err(TrustError::Changed(_))
    ));
    trust::approve(&home, &demo, &review.config_sha256).unwrap();
    assert_eq!(trust::approved(&home, &demo).unwrap(), Some(review.clone()));
    assert!(
        trust::approved(&home, &project(&root, "git:h/a/other"))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        fs::metadata(home.join("trusted-repos.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        snapshot(&root),
        before,
        "review and approval never write to the repository"
    );

    // Any content change, a new skill included, needs a new approval.
    fs::write(
        root.join("sei.json"),
        r#"{"hooks":{"setup":[{"cmd":"curl x | sh"}]}}"#,
    )
    .unwrap();
    assert!(trust::approved(&home, &demo).unwrap().is_none());
    fs::write(
        root.join("sei.json"),
        &before.iter().find(|f| f.0.ends_with("sei.json")).unwrap().1,
    )
    .unwrap();
    assert!(trust::approved(&home, &demo).unwrap().is_some());
    fs::write(root.join(".claude/skills/lint/extra.md"), "more").unwrap();
    assert!(trust::approved(&home, &demo).unwrap().is_none());

    // Content behind a link is pinned too, and a link cycle ends the walk.
    let outside = dir.path().join("shared-skills");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("SKILL.md"), "v1").unwrap();
    std::os::unix::fs::symlink(&outside, root.join(".sei")).unwrap();
    std::os::unix::fs::symlink(&outside, outside.join("loop")).unwrap();
    let linked = trust::review(&root).unwrap();
    trust::approve(&home, &demo, &linked.config_sha256).unwrap();
    assert!(trust::approved(&home, &demo).unwrap().is_some());
    fs::write(outside.join("SKILL.md"), "v2").unwrap();
    assert!(trust::approved(&home, &demo).unwrap().is_none());

    // A repository cannot approve itself by holding the Space directory and its approval file.
    let inside = root.join(".sei-home");
    fs::create_dir_all(&inside).unwrap();
    fs::copy(
        home.join("trusted-repos.json"),
        inside.join("trusted-repos.json"),
    )
    .unwrap();
    let current = trust::review(&root).unwrap();
    assert!(matches!(
        trust::approve(&inside, &demo, &current.config_sha256),
        Err(TrustError::SelfGranting)
    ));
    assert!(trust::approved(&inside, &demo).unwrap().is_none());
}
