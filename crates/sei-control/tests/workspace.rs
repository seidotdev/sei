//! Workspace checkouts against real git repositories in disposable directories.
use sei_control::workspace::{Disk, HookState, Workspaces};
use sei_store::{ProjectStore, sqlite::StorePool};
use sei_types::{
    error::ErrorCode,
    id::ProjectId,
    schema::{CheckoutKind, ProjectKind, WorkspaceTriageStatus},
    store::{ProjectRegistration, StoreCaller},
};
use sei_worker::checkout::Created;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "init.defaultBranch=main",
        ])
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A repository with one commit, pushed to a bare `origin`.
fn repo(dir: &Path, name: &str, files: &[(&str, &str)]) -> PathBuf {
    let root = dir.join(name);
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q"]);
    for (path, body) in files {
        if let Some(parent) = Path::new(path).parent() {
            fs::create_dir_all(root.join(parent)).unwrap();
        }
        fs::write(root.join(path), body).unwrap();
    }
    git(&root, &["config", "core.autocrlf", "false"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "init"]);
    let origin = dir.join(format!("{name}.git"));
    git(dir, &["init", "-q", "--bare", &origin.to_string_lossy()]);
    git(
        &root,
        &["remote", "add", "origin", &origin.to_string_lossy()],
    );
    git(&root, &["push", "-q", "origin", "main"]);
    root
}

struct Space {
    _dir: tempfile::TempDir,
    dir: PathBuf,
    home: PathBuf,
    store: StorePool,
    workspaces: Workspaces,
}

fn space() -> Space {
    let dir = tempfile::tempdir().unwrap();
    let path = sei_os::fs::full(dir.path()).unwrap();
    let home = path.join("space");
    let store = StorePool::open(&home).unwrap();
    let workspaces = Workspaces::new(home.clone(), store.clone());
    Space {
        _dir: dir,
        dir: path,
        home,
        store,
        workspaces,
    }
}

impl Space {
    async fn sources(&self, projects: [ProjectId; 2]) -> Vec<sei_control::workspace::Source> {
        let mut all = Vec::new();
        for id in projects {
            all.push(self.workspaces.own(&self.store.project(id).await.unwrap()));
        }
        all
    }

    async fn project(&self, root: &Path, key: &str) -> ProjectId {
        self.store
            .register_project(
                &StoreCaller::Host,
                &ProjectRegistration {
                    idempotency_key: key.into(),
                    canonical_key: format!("git:test/{key}"),
                    kind: ProjectKind::Git,
                    title: key.into(),
                    root_path: root.to_string_lossy().into_owned(),
                },
            )
            .await
            .unwrap()
            .project_id
    }

    /// Give the checkout an owner, as a Bot working in it would.
    fn own(&self, checkout: &str) {
        let db = rusqlite::Connection::open(self.home.join("sei.db")).unwrap();
        db.execute_batch(&format!(
            "INSERT INTO segments(segment_uuid,created_at) VALUES(lower(hex(randomblob(16))),'now');
             INSERT INTO segment_paths VALUES(last_insert_rowid(),last_insert_rowid(),NULL);
             INSERT INTO agents(id,kind,head_segment_id,checkout_id,title,model_config_json,created_at,updated_at)
             VALUES('agt_01ARZ3NDEKTSV4RRFFQ69G5F{:02}','bot',last_insert_rowid(),'{checkout}','w','{{}}','now','now');",
            db.query_row("SELECT count(*) FROM agents", [], |r| r.get::<_, i64>(0)).unwrap()
        ))
        .unwrap();
    }

    fn audit(&self, file: &str) -> Vec<serde_json::Value> {
        fs::read_to_string(self.home.join("audit").join(file))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

const ACTOR: Option<&str> = Some("owner@local");

/// Any user may make one of these, and most programs take it for a folder.
#[cfg(windows)]
fn junction(at: &Path, to: &Path) {
    let made = Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .args([at, to])
        .output();
    assert!(made.unwrap().status.success());
}

#[cfg(windows)]
#[test]
fn neither_an_explicit_path_nor_a_delivery_follows_a_junction() {
    let dir = tempfile::tempdir().unwrap();
    let root = repo(dir.path(), "repo", &[("a", "initial")]);
    let outside = dir.path().join("elsewhere");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("mine"), "mine").unwrap();
    git(&root, &["switch", "-qc", "next"]);
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/new"), "new").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "deliver"]);
    let next = git(&root, &["rev-parse", "HEAD"]);
    git(&root, &["update-ref", "refs/sei/integration/main", &next]);
    git(&root, &["switch", "-q", "main"]);
    let head = git(&root, &["rev-parse", "HEAD"]);
    junction(&root.join("src"), &outside);
    let paths = ["src".to_owned()];
    assert!(sei_worker::checkpoint::with_paths(&root, &head, &paths, "test").is_err());
    assert!(sei_worker::checkpoint::put_back(&root, &next, &paths, &root).is_err());
    let sub = root.join("sub");
    fs::create_dir(&sub).unwrap();
    assert!(sei_worker::delivery::apply(&sub, "main", &next).is_err());
    assert!(sei_worker::delivery::apply(&root, "main", &next).is_err());
    assert_eq!(git(&root, &["rev-parse", "HEAD"]), head);
    assert!(!outside.join("new").exists());
    assert_eq!(read(&outside.join("mine")), "mine");
    fs::remove_dir(root.join("src")).unwrap();
    assert!(sei_worker::checkpoint::put_back(&root, &next, &paths, &root).is_err());
    assert!(!root.join("src").exists());
    sei_worker::delivery::apply(&root, "main", &next).unwrap();
    assert_eq!(read(&root.join("src/new")), "new");
    let file = ["src/new".to_owned()];
    assert!(sei_worker::checkpoint::put_back(&root, "missing-tree", &file, &root).is_err());
    assert_eq!(read(&root.join("src/new")), "new");
    fs::write(root.join("src/new"), "modified").unwrap();
    sei_worker::checkpoint::put_back(&root, &next, &file, &root).unwrap();
    assert_eq!(read(&root.join("src/new")), "new");
}

/// Neither going back nor deleting a worktree reaches through a junction that was made in it.
#[cfg(windows)]
#[tokio::test]
async fn what_a_junction_leads_to_is_left_alone() {
    let s = space();
    let files = [
        ("a.txt", "0"),
        ("src/c.txt", "c"),
        (".gitignore", "node_modules/\n"),
    ];
    let root = repo(&s.dir, "app", &files);
    let outside = s.dir.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("mine.txt"), "mine").unwrap();
    let kept = || {
        assert_eq!(read(&outside.join("mine.txt")), "mine");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    };
    let project = s.project(&root, "app").await;
    let (ws, wt, agent) = s.workspace(project, CheckoutKind::Worktree, "k").await;
    let cps = s.checkpoints();
    cps.baseline(ws, agent).await.unwrap();
    let base = s.store.checkpoints(ws).await.unwrap()[0].id;

    // One new, one ignored, one in a new folder, one back to the start, and one in place of a
    // folder that Git knows.
    fs::create_dir(wt.join("new")).unwrap();
    fs::write(wt.join("new/b.txt"), "b").unwrap();
    fs::remove_dir_all(wt.join("src")).unwrap();
    for name in ["linked", "node_modules", "new\\deep", "src"] {
        junction(&wt.join(name), &outside);
    }
    junction(&wt.join("round"), &wt);
    fs::write(wt.join("a.txt"), "1").unwrap();
    let turn = (cps.capture(ws, agent, CheckpointKind::TurnEnd, None)).await;
    let turn = turn.unwrap().refs_json["gitRef"].clone();
    let had = ["ls-tree", "-r", "--name-only", turn.as_str().unwrap()];
    assert_eq!(git(&wt, &had), ".gitignore\na.txt\nnew/b.txt");

    // The folder that it had is behind a junction now.
    let refused = cps.rollback(base).await.unwrap_err();
    assert!(refused.message.contains("src is a link"), "{refused:?}");
    assert_eq!(read(&wt.join("a.txt")), "1");
    kept();
    fs::remove_dir(wt.join("src")).unwrap();
    let back = cps.rollback(base).await.unwrap();
    assert_eq!(back["mode"], "in_place", "{back}");
    assert_eq!(read(&wt.join("a.txt")), "0");
    assert_eq!(read(&wt.join("src/c.txt")), "c");
    assert!(!wt.join("new/b.txt").exists());
    kept();

    let done = s
        .workspaces
        .archive(&StoreCaller::Host, ws, ACTOR, "done", true);
    let done = done.await.unwrap();
    assert!(!wt.exists(), "{:?}", done.disk);
    kept();
}

#[tokio::test]
async fn worktree_creation_writes_metadata_never_index_and_isolates_siblings() {
    let s = space();
    let root = repo(
        &s.dir,
        "app",
        &[
            ("src/main.rs", "fn main() {}"),
            (".gitignore", "target/\n.env\n.cache-secret/\n"),
        ],
    );
    fs::create_dir_all(root.join("target/debug")).unwrap();
    fs::write(root.join("target/debug/out"), "built").unwrap();
    fs::write(root.join(".env"), "TOKEN=1").unwrap();
    fs::create_dir_all(root.join(".cache-secret")).unwrap();
    fs::write(root.join(".cache-secret/key"), "k").unwrap();
    fs::write(root.join("src/main.rs"), "uncommitted").unwrap();
    let project = s.project(&root, "app").await;

    let a = s
        .workspaces
        .create(
            &StoreCaller::Host,
            project,
            Some("Fix login".into()),
            CheckoutKind::Worktree,
            false,
            None,
            vec![],
            "key-a".into(),
        )
        .await
        .unwrap();
    let wt = PathBuf::from(&a.workspace.root_path);
    let parent = wt.parent().unwrap();
    assert!(
        wt.starts_with(s.home.join("worktrees")),
        "outside the source repository"
    );
    assert_eq!(
        fs::read_to_string(wt.join("src/main.rs")).unwrap(),
        "fn main() {}",
        "no uncommitted source changes"
    );
    assert!(
        !wt.join(".env").exists(),
        "root-level ignored files are never warmed"
    );
    assert!(
        !wt.join(".cache-secret").exists(),
        "hidden directories outside the share list stay out"
    );
    match &a.checkouts[..] {
        [Created::Cloned] => assert!(wt.join("target/debug/out").exists(), "warmed build output"),
        [Created::Plain { reason }] => {
            eprintln!("NOTE: copy-on-write and warming not verified, fell back: {reason}")
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(
        git(&wt, &["branch", "--show-current"]),
        a.workspace.branch.clone().unwrap()
    );
    assert_eq!(
        git(&wt, &["rev-parse", "HEAD"]),
        git(&root, &["rev-parse", "HEAD"])
    );
    let mut siblings: Vec<_> = fs::read_dir(parent)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    siblings.sort();
    let expected: Vec<&str> = if cfg!(target_os = "macos") {
        vec![".metadata_never_index", "app"]
    } else {
        vec!["app"]
    };
    assert_eq!(siblings, expected);

    // A sibling gets its own parent; a retry with the same key returns the same workspace.
    let b = s
        .workspaces
        .create(
            &StoreCaller::Host,
            project,
            Some("Fix login".into()),
            CheckoutKind::Worktree,
            false,
            None,
            vec![],
            "key-b".into(),
        )
        .await
        .unwrap();
    assert_ne!(Path::new(&b.workspace.root_path).parent(), Some(parent));
    // Warmed files are copies: a change in one worktree reaches neither source nor sibling.
    let sibling = Path::new(&b.workspace.root_path);
    if b.checkouts == [Created::Cloned] {
        fs::write(wt.join("target/debug/out"), "changed here").unwrap();
        assert_eq!(
            fs::read_to_string(root.join("target/debug/out")).unwrap(),
            "built"
        );
        assert_eq!(
            fs::read_to_string(sibling.join("target/debug/out")).unwrap(),
            "built"
        );
    }
    let again = s
        .workspaces
        .create(
            &StoreCaller::Host,
            project,
            Some("Fix login".into()),
            CheckoutKind::Worktree,
            false,
            None,
            vec![],
            "key-a".into(),
        )
        .await
        .unwrap();
    assert_eq!(again.workspace.workspace_id, a.workspace.workspace_id);

    // A repository with submodules or no working directory takes the plain path on the same commit.
    let bare = s.dir.join("app.git");
    let bare_project = s.project(&bare, "bare").await;
    let plain = s
        .workspaces
        .create(
            &StoreCaller::Host,
            bare_project,
            None,
            CheckoutKind::Worktree,
            false,
            Some("main".into()),
            vec![],
            "key-c".into(),
        )
        .await
        .unwrap();
    assert_eq!(
        plain.checkouts,
        [Created::Plain {
            reason: "bare repository".into()
        }]
    );
    let sub = repo(
        &s.dir,
        "withsub",
        &[
            (
                ".gitmodules",
                "[submodule \"x\"]\n\tpath = x\n\turl = ./x\n",
            ),
            ("a", "a"),
        ],
    );
    let sub_project = s.project(&sub, "withsub").await;
    let fallback = s
        .workspaces
        .create(
            &StoreCaller::Host,
            sub_project,
            None,
            CheckoutKind::Worktree,
            false,
            None,
            vec![],
            "key-d".into(),
        )
        .await
        .unwrap();
    assert!(
        matches!(&fallback.checkouts[..], [Created::Plain { .. }]),
        "{:?}",
        fallback.checkouts
    );
    assert_eq!(
        git(
            Path::new(&fallback.workspace.root_path),
            &["rev-parse", "HEAD"]
        ),
        git(&sub, &["rev-parse", "HEAD"])
    );

    // Within the hour a new worktree gets the build output last warmed; after it, today's.
    if b.checkouts == [Created::Cloned] {
        fs::write(root.join("target/debug/out"), "rebuilt").unwrap();
        let template = s.home.join("templates").join(project.to_string());
        let next = |name: &str| {
            let wt = s.dir.join(name).join("app");
            sei_worker::checkout::create_worktree(&root, &template, &wt, name, "HEAD").unwrap();
            fs::read_to_string(wt.join("target/debug/out")).unwrap()
        };
        assert_eq!(next("early"), "built");
        let stamp = fs::read_dir(template.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.to_string_lossy().ends_with("warmed"))
            .expect("the template's warm time");
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3601);
        fs::File::options()
            .write(true)
            .open(stamp)
            .unwrap()
            .set_modified(hour_ago)
            .unwrap();
        assert_eq!(next("late"), "rebuilt");
    }

    // A target that already holds the user's files is refused and left as it was.
    let taken = s.dir.join("taken/app");
    fs::create_dir_all(&taken).unwrap();
    fs::write(taken.join("mine.txt"), "mine").unwrap();
    sei_worker::checkout::create_worktree(&root, &s.home.join("t"), &taken, "sei/taken", "HEAD")
        .unwrap_err();
    assert_eq!(fs::read_dir(&taken).unwrap().count(), 1);
    assert_eq!(fs::read_to_string(taken.join("mine.txt")).unwrap(), "mine");
    assert!(git(&root, &["branch", "--list", "sei/taken"]).is_empty());

    // A target inside the source repository is refused.
    let inside = sei_worker::checkout::create_worktree(
        &root,
        &s.home.join("t"),
        &root.join("nested/wt"),
        "x",
        "HEAD",
    );
    assert_eq!(
        inside.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
}

#[tokio::test]
async fn cleanup_names_work_that_git_status_does_not_show() {
    let s = space();
    let root = repo(&s.dir, "app", &[("a.txt", "a")]);
    let lib = repo(&s.dir, "lib", &[("b.txt", "b")]);
    let project = s.project(&root, "app").await;
    let made = (s.workspaces)
        .create(
            &StoreCaller::Host,
            project,
            Some("task".into()),
            CheckoutKind::Worktree,
            false,
            None,
            vec![],
            "k1".into(),
        )
        .await;
    let w = made.unwrap().workspace;
    let wt = PathBuf::from(&w.root_path);
    s.own(&w.checkout_id.to_string());
    let archive =
        || (s.workspaces).archive(&StoreCaller::Host, w.workspace_id, ACTOR, "done", false);
    let lost = async |what: &str| {
        let e = archive().await.expect_err(what);
        let lost = e.details.unwrap()["losses"][0].clone();
        assert!(
            lost[what].as_array().is_some_and(|l| l.len() == 1),
            "{lost}"
        );
        lost[what][0].as_str().unwrap().to_owned()
    };

    // The commits of its branch, while something else is checked out.
    git(&wt, &["commit", "-qm", "on the branch", "--allow-empty"]);
    git(&wt, &["checkout", "-q", "--detach", "HEAD~1"]);
    assert!(lost("unpushed").await.ends_with("on the branch"));
    git(&wt, &["checkout", "-q", w.branch.as_deref().unwrap()]);
    git(&wt, &["push", "-q", "origin", "HEAD"]);

    // A merge that changes no file and is not finished.
    git(&root, &["commit", "-qm", "elsewhere", "--allow-empty"]);
    let other = git(&root, &["rev-parse", "HEAD"]);
    git(
        &wt,
        &["merge", "-q", "--no-commit", "--no-ff", other.trim()],
    );
    assert_eq!(lost("uncommitted").await, "MERGE_HEAD (not finished)");
    git(&wt, &["merge", "--abort"]);

    // A commit in a submodule whose own server never got it.
    let from = lib.to_str().unwrap();
    let allow = "protocol.file.allow=always";
    git(
        &wt,
        &["-c", allow, "submodule", "--quiet", "add", from, "lib"],
    );
    git(
        &wt.join("lib"),
        &["commit", "-qm", "in lib", "--allow-empty"],
    );
    git(&wt, &["add", "-A"]);
    git(&wt, &["commit", "-qm", "use lib"]);
    git(&wt, &["push", "-q", "origin", "HEAD"]);
    assert!(lost("unpushed").await.ends_with("in lib"));
    // Its repository is still there when it is not checked out, and when nothing names it.
    git(&wt, &["submodule", "--quiet", "deinit", "-f", "lib"]);
    assert!(lost("unpushed").await.ends_with("in lib"));
    git(&wt, &["rm", "-q", "lib"]);
    git(&wt, &["commit", "-qm", "no lib"]);
    git(&wt, &["push", "-q", "origin", "HEAD"]);
    assert!(lost("unpushed").await.ends_with("in lib"));
    assert!(wt.exists());

    let own = git(&wt, &["rev-parse", "--absolute-git-dir"]);
    let own = format!("{}/modules/lib", own.trim());
    let push = ["push", "-q", "origin", "HEAD:refs/heads/kept"];
    git(
        &root,
        &[&["--git-dir", &own, "--work-tree", &own], &push[..]].concat(),
    );
    assert!(matches!(archive().await.unwrap().disk, Disk::Deleted));
}

#[tokio::test]
async fn shared_checkout_archive_enforces_refcount_loss_manifest_actor_and_quarantine() {
    let s = space();
    let root = repo(&s.dir, "app", &[("a.txt", "a")]);
    let project = s.project(&root, "app").await;
    let open = |key: &'static str| {
        s.workspaces.create(
            &StoreCaller::Host,
            project,
            Some("task".into()),
            CheckoutKind::Worktree,
            false,
            None,
            vec![],
            key.into(),
        )
    };
    let w = open("k1").await.unwrap().workspace;
    let wt = PathBuf::from(&w.root_path);
    s.own(&w.checkout_id.to_string());

    // No verified actor, no cleanup, and nothing changes.
    let e = s
        .workspaces
        .archive(&StoreCaller::Host, w.workspace_id, None, "done", false)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::Unauthorized);

    // Uncommitted and unpushed work blocks deletion and is listed; the workspace stays active.
    fs::write(wt.join("new.txt"), "draft").unwrap();
    let e = s
        .workspaces
        .archive(&StoreCaller::Host, w.workspace_id, ACTOR, "done", false)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::DirtyWorktree);
    assert!(e.details.as_ref().unwrap().to_string().contains("new.txt"));
    git(&wt, &["add", "-A"]);
    git(&wt, &["commit", "-qm", "work"]);
    let e = s
        .workspaces
        .archive(&StoreCaller::Host, w.workspace_id, ACTOR, "done", false)
        .await
        .unwrap_err();
    assert!(
        e.details.as_ref().unwrap()["losses"][0]["unpushed"][0]
            .as_str()
            .unwrap()
            .ends_with("work")
    );
    assert_eq!(
        s.store_view(w.workspace_id).await,
        WorkspaceTriageStatus::Active
    );
    assert!(wt.exists());

    // Nor is what an agent left in a worktree of its own, in a directory that Git ignores there.
    git(&wt, &["push", "-q", "origin", "HEAD"]);
    fs::write(root.join(".git/info/exclude"), ".claude/\n").unwrap();
    let inner = wt.join(".claude/worktrees/helper");
    git(
        &wt,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            ".claude/worktrees/helper",
        ],
    );
    let lost = async || {
        let archived = (s.workspaces)
            .archive(&StoreCaller::Host, w.workspace_id, ACTOR, "done", false)
            .await;
        archived.unwrap_err().details.unwrap()["losses"][0].clone()
    };
    fs::write(inner.join("found.txt"), "draft").unwrap();
    assert_eq!(
        lost().await["uncommitted"],
        serde_json::json!([".claude/worktrees/helper/found.txt"])
    );
    git(&inner, &["add", "-A"]);
    git(&inner, &["commit", "-qm", "found"]);
    let commits = lost().await["unpushed"].clone();
    assert_eq!(commits.as_array().unwrap().len(), 1);
    assert!(commits[0].as_str().unwrap().ends_with("found"));
    assert!(inner.join("found.txt").exists());
    // A branch stays in the repository, so this one holds nothing back.
    git(&inner, &["switch", "-qc", "helper"]);

    // Once pushed, the checkout is deleted with its branch, and the audit names who and why.
    let done = s
        .workspaces
        .archive(&StoreCaller::Host, w.workspace_id, ACTOR, "merged", false)
        .await
        .unwrap();
    assert!(matches!(done.disk, Disk::Deleted));
    assert!(!wt.exists());
    assert!(git(&root, &["branch", "--list", w.branch.as_deref().unwrap()]).is_empty());
    let audit = s.audit("cleanup.jsonl");
    assert_eq!(
        (audit[0]["actor"].as_str(), audit[0]["reason"].as_str()),
        (ACTOR, Some("merged"))
    );

    // Another live workspace on the same checkout keeps the directory.
    let shared = open("k2").await.unwrap().workspace;
    s.own(&shared.checkout_id.to_string());
    let db = rusqlite::Connection::open(s.home.join("sei.db")).unwrap();
    db.execute(
        "INSERT INTO workspaces(id,project_id,host_id,checkout_id,title,created_at,updated_at)
         SELECT 'wks_01ARZ3NDEKTSV4RRFFQ69G5FAV',project_id,host_id,checkout_id,'twin','now','now' FROM workspaces WHERE id=?",
        [shared.workspace_id.to_string()],
    )
    .unwrap();
    let kept = s
        .workspaces
        .archive(
            &StoreCaller::Host,
            shared.workspace_id,
            ACTOR,
            "done",
            false,
        )
        .await
        .unwrap();
    assert!(matches!(kept.disk, Disk::Kept { why: "shared" }));
    assert!(Path::new(&shared.root_path).exists());

    // A workspace with no task or agent is never deleted; its unsaved content is reported.
    let orphan = open("k3").await.unwrap().workspace;
    fs::write(Path::new(&orphan.root_path).join("notes.md"), "unsaved").unwrap();
    let kept = s
        .workspaces
        .archive(&StoreCaller::Host, orphan.workspace_id, ACTOR, "done", true)
        .await
        .unwrap();
    assert!(matches!(
        kept.disk,
        Disk::Kept {
            why: "no_task_or_agent"
        }
    ));
    assert!(kept.losses[0].uncommitted.contains(&"notes.md".to_owned()));
    assert!(Path::new(&orphan.root_path).join("notes.md").exists());

    // A directory Sei cannot prove it made is archived, kept and quarantined, never deleted.
    let swapped = open("k4").await.unwrap().workspace;
    s.own(&swapped.checkout_id.to_string());
    git(
        Path::new(&swapped.root_path),
        &["checkout", "-qb", "someone-else"],
    );
    let q = s
        .workspaces
        .archive(
            &StoreCaller::Host,
            swapped.workspace_id,
            ACTOR,
            "done",
            false,
        )
        .await
        .unwrap();
    assert!(matches!(q.disk, Disk::Quarantined { .. }));
    assert_eq!(q.workspace.triage_status, WorkspaceTriageStatus::Archived);
    assert!(Path::new(&swapped.root_path).exists());
    assert_eq!(
        s.audit("quarantine.jsonl")[0]["path"].as_str(),
        Some(swapped.root_path.as_str())
    );
}

#[tokio::test]
async fn unmanaged_local_checkout_archive_never_deletes_user_directory() {
    let s = space();
    let root = repo(&s.dir, "mine", &[("a.txt", "a")]);
    fs::write(root.join("draft.txt"), "unsaved").unwrap();
    let project = s.project(&root, "mine").await;
    let w = s
        .workspaces
        .create(
            &StoreCaller::Host,
            project,
            None,
            CheckoutKind::LocalCheckout,
            false,
            None,
            vec![],
            "k".into(),
        )
        .await
        .unwrap()
        .workspace;
    assert_eq!(w.root_path, root.to_string_lossy());
    s.own(&w.checkout_id.to_string());
    let done = s
        .workspaces
        .archive(&StoreCaller::Host, w.workspace_id, ACTOR, "done", true)
        .await
        .unwrap();
    assert!(matches!(
        done.disk,
        Disk::Kept {
            why: "user_directory"
        }
    ));
    assert_eq!(
        fs::read_to_string(root.join("draft.txt")).unwrap(),
        "unsaved"
    );
    assert!(root.join(".git").exists());
}

#[tokio::test]
async fn multi_repo_task_folder_rolls_back_on_partial_creation_failure() {
    let s = space();
    let api = repo(&s.dir, "api", &[("a", "a")]);
    let web = repo(&s.dir, "web", &[("b", "b")]);
    git(&web, &["branch", "only-web"]);
    let lead = s.project(&api, "api").await;
    let second = s.project(&web, "web").await;
    // `only-web` exists in `web` only, so the first member succeeds and the second fails.
    let e = s
        .workspaces
        .create(
            &StoreCaller::Host,
            lead,
            None,
            CheckoutKind::TaskFolder,
            false,
            Some("only-web".into()),
            s.sources([second, lead]).await,
            "k2".into(),
        )
        .await
        .unwrap_err();
    assert!(e.message.contains("api"), "{}", e.message);
    // Nothing is left: no worktree, branch or directory in either repository or the Space. The
    // per-source copy-on-write template is a shared cache and may stay.
    let templates = s.home.join("templates");
    for repo in [&api, &web] {
        let list = git(repo, &["worktree", "list"]);
        let left: Vec<_> = list
            .lines()
            .skip(1)
            .filter(|l| !l.starts_with(&*templates.to_string_lossy()))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        assert!(git(repo, &["branch", "--list", "sei/*"]).is_empty());
    }
    let left: Vec<_> = fs::read_dir(s.home.join("worktrees").join(lead.to_string()))
        .map(|d| d.collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "{left:?}");

    // A task folder that succeeds records every member.
    let ok = s
        .workspaces
        .create(
            &StoreCaller::Host,
            lead,
            None,
            CheckoutKind::TaskFolder,
            false,
            None,
            s.sources([lead, second]).await,
            "k3".into(),
        )
        .await
        .unwrap();
    assert_eq!(
        ok.workspace
            .repos
            .as_ref()
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // The whole folder goes with it, so a worktree that an agent made beside a member counts too.
    let folder = ok.workspace;
    s.own(&folder.checkout_id.to_string());
    let member = Path::new(&folder.root_path).join("web/web");
    git(&member, &["worktree", "add", "-q", "--detach", "../helper"]);
    let beside = sei_os::fs::full(&member.with_file_name("helper")).unwrap();
    fs::write(beside.join("found.txt"), "draft").unwrap();
    let archived = (s.workspaces)
        .archive(
            &StoreCaller::Host,
            folder.workspace_id,
            ACTOR,
            "done",
            false,
        )
        .await;
    let lost = archived.unwrap_err().details.unwrap()["losses"].to_string();
    let file = beside.join("found.txt");
    let named = serde_json::json!(file).to_string();
    assert!(lost.contains(&named), "{lost}");
    assert!(file.exists());
}

#[tokio::test]
async fn approved_hooks_run_from_the_snapshot_and_settle_stops_marked_services() {
    let s = space();
    let config = r#"{
        "hooks": {"setup": [{"cmd": "echo set > setup-ran"}], "onSettle": [{"cmd": "echo s > settled"}],
                  "teardown": [{"cmd": "echo t > ../../torn-$PPID"}]},
        "services": [{"name": "web", "cmd": "while :; do echo x >>../../web; sleep 0.1; done", "stopOnSettle": true},
                     {"name": "db", "cmd": "while :; do echo x >>../../db; sleep 0.1; done"}]
    }"#;
    let root = repo(&s.dir, "app", &[("sei.json", config)]);
    let project = s.project(&root, "app").await;
    let open = |key: &'static str| {
        s.workspaces.create(
            &StoreCaller::Host,
            project,
            None,
            CheckoutKind::Worktree,
            false,
            None,
            vec![],
            key.into(),
        )
    };
    let first = open("k1").await.unwrap();
    let HookState::NeedsApproval { config_sha256 } = first.hooks else {
        panic!("{:?}", first.hooks)
    };
    assert!(
        !Path::new(&first.workspace.root_path)
            .join("setup-ran")
            .exists()
    );
    // Approval records consent and runs nothing.
    s.workspaces
        .approve_hooks(first.workspace.workspace_id, config_sha256)
        .await
        .unwrap();
    assert!(
        !Path::new(&first.workspace.root_path)
            .join("setup-ran")
            .exists()
    );

    let second = open("k2").await.unwrap();
    let cwd = PathBuf::from(&second.workspace.root_path);
    assert!(
        matches!(second.hooks, HookState::Ran { .. }),
        "{:?}",
        second.hooks
    );
    assert!(cwd.join("setup-ran").exists());
    let beside = cwd.parent().unwrap().parent().unwrap().to_owned();
    // It writes all the time.
    let alive = async |service: &str| {
        let wrote = || fs::metadata(beside.join(service)).map_or(0, |file| file.len());
        let before = wrote();
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        wrote() > before
    };
    assert!(alive("web").await && alive("db").await);

    s.workspaces
        .settle(second.workspace.workspace_id)
        .await
        .unwrap();
    assert!(cwd.join("settled").exists());
    assert!(!alive("web").await, "stop-on-settle service left running");
    assert!(alive("db").await);

    s.own(&second.workspace.checkout_id.to_string());
    fs::remove_file(cwd.join("setup-ran")).unwrap();
    fs::remove_file(cwd.join("settled")).unwrap();
    s.workspaces
        .archive(
            &StoreCaller::Host,
            second.workspace.workspace_id,
            ACTOR,
            "done",
            false,
        )
        .await
        .unwrap();
    assert!(!alive("db").await, "archive stops every service");
}

trait View {
    async fn store_view(&self, id: sei_types::id::WorkspaceId) -> WorkspaceTriageStatus;
}

impl View for Space {
    async fn store_view(&self, id: sei_types::id::WorkspaceId) -> WorkspaceTriageStatus {
        use sei_store::WorkspaceStore;
        self.store.workspace(id).await.unwrap().triage_status
    }
}

// ---- Checkpoints ----

use sei_control::checkpoint::Checkpoints;
use sei_store::{CheckpointStore, WorkspaceStore};
use sei_types::{
    id::{AgentId, CheckpointId, WorkspaceId},
    schema::CheckpointKind,
};

impl Space {
    fn checkpoints(&self) -> Checkpoints {
        Checkpoints::new(
            self.home.clone(),
            self.store.clone(),
            "hst_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
        )
    }

    /// A Bot bound to the checkout, by its ID.
    fn agent(&self, checkout: &str) -> AgentId {
        self.own(checkout);
        let db = rusqlite::Connection::open(self.home.join("sei.db")).unwrap();
        db.query_row(
            "SELECT id FROM agents WHERE checkout_id=? ORDER BY rowid DESC LIMIT 1",
            [checkout],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
        .parse()
        .unwrap()
    }

    async fn workspace(
        &self,
        project: ProjectId,
        kind: CheckoutKind,
        key: &str,
    ) -> (WorkspaceId, PathBuf, AgentId) {
        let opened = self
            .workspaces
            .create(
                &StoreCaller::Host,
                project,
                None,
                kind,
                false,
                None,
                vec![],
                key.into(),
            )
            .await
            .unwrap();
        let agent = self.agent(&opened.workspace.checkout_id.to_string());
        (
            opened.workspace.workspace_id,
            PathBuf::from(&opened.workspace.root_path),
            agent,
        )
    }
}

#[tokio::test]
async fn a_purged_snapshot_leaves_the_repository_even_when_its_worktree_is_gone() {
    let space = space();
    let repo = repo(&space.dir, "app", &[("a.txt", "a")]);
    let project = space.project(&repo, "app").await;
    let (ws, root, agent) = space.workspace(project, CheckoutKind::Worktree, "w").await;
    let checkpoints = space.checkpoints();
    let mut ids = Vec::new();
    for _ in 0..3 {
        let taken = checkpoints.capture(ws, agent, CheckpointKind::Manual, None);
        ids.push(taken.await.unwrap().id);
    }
    let refs = || git(&repo, &["for-each-ref", "--format=%(refname)", "refs/sei"]);
    let name = |id: &CheckpointId| format!("refs/sei/checkpoints/{id}");
    let db = rusqlite::Connection::open(space.home.join("sei.db")).unwrap();
    let purged = |id: &CheckpointId| {
        let sql = "UPDATE checkpoints SET status='stale' WHERE id=?";
        assert_eq!(db.execute(sql, [id.to_string()]).unwrap(), 1);
    };
    // Kept for a delivery as well, in Sei's own repository and, to start from, in this one.
    let root_of = repo.to_str().unwrap();
    let lines = sei_control::checkpoint::kept(&space.home, (project, root_of), root_of);
    git(&repo, &["init", "-q", "--bare", lines.to_str().unwrap()]);
    let work = |id: &CheckpointId| format!("refs/sei/candidates/t/{id}");
    let to = format!("HEAD:{}", work(&ids[0]));
    git(&repo, &["push", "-q", lines.to_str().unwrap(), &to]);
    git(&repo, &["update-ref", &work(&ids[0]), "HEAD"]);
    let held = git(&repo, &["rev-parse", "HEAD:"]);
    let has = |what: &str| {
        let mut git = Command::new("git");
        git.arg("-C").arg(&lines).args(["cat-file", "-e", what]);
        git.output().unwrap().status.success()
    };
    // Loose and packed alike.
    git(&lines, &["repack", "-a", "-d", "-q"]);
    let loose = git(&lines, &["commit-tree", &held, "-m", "in no pack"]);
    assert!(has(&held) && has(&loose));
    let before = observable(&repo);
    purged(&ids[0]);
    let why = checkpoints.rollback(ids[0]).await.unwrap_err();
    assert_eq!(why.code, ErrorCode::Conflict);
    // Nor is it used while the repository still has it.
    let why = checkpoints.diff(ids[0], None).await.unwrap_err();
    assert!(why.message.contains("was purged"), "{}", why.message);
    sei_control::checkpoint::forget_purged(&space.home, &space.store)
        .await
        .unwrap();
    assert_eq!(
        refs().lines().collect::<Vec<_>>(),
        [name(&ids[1]), name(&ids[2])]
    );
    assert_eq!(git(&lines, &["for-each-ref"]), "");
    assert!(!has(&held) && !has(&loose), "what it held is still there");
    assert!(checkpoints.diff(ids[0], None).await.is_err());

    // The directory it was taken in is gone, and somebody removed the ref already.
    git(
        &repo,
        &["worktree", "remove", "--force", root.to_str().unwrap()],
    );
    git(&repo, &["update-ref", "-d", &name(&ids[2])]);
    purged(&ids[1]);
    purged(&ids[2]);
    sei_control::checkpoint::forget_purged(&space.home, &space.store)
        .await
        .unwrap();
    assert_eq!(refs(), "");
    assert_eq!(observable(&repo), before);
    assert!(
        space
            .store
            .discarded_checkpoints()
            .await
            .unwrap()
            .is_empty()
    );
}

/// Everything a user can see of their repository's state.
fn observable(root: &Path) -> (String, String, String, Vec<u8>, String) {
    (
        git(root, &["status", "--porcelain=v1", "-uall"]),
        git(root, &["diff", "--cached"]),
        git(root, &["rev-parse", "HEAD"]),
        fs::read(root.join(".git/index")).unwrap(),
        git(
            root,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/heads",
                "refs/tags",
                "refs/remotes",
            ],
        ),
    )
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

#[tokio::test]
async fn checkpoint_capture_leaves_user_git_index_and_status_untouched() {
    let s = space();
    let root = repo(&s.dir, "app", &[("a.txt", "a"), ("b.txt", "b")]);
    let project = s.project(&root, "app").await;
    let (ws, _, agent) = s.workspace(project, CheckoutKind::LocalCheckout, "k").await;
    // A partly staged change, an unstaged one and an untracked file.
    fs::write(root.join("a.txt"), "staged").unwrap();
    git(&root, &["add", "a.txt"]);
    fs::write(root.join("a.txt"), "staged then edited").unwrap();
    fs::write(root.join("b.txt"), "unstaged").unwrap();
    fs::write(root.join("new.txt"), "untracked").unwrap();
    let before = observable(&root);

    let cp = s
        .checkpoints()
        .capture(ws, agent, CheckpointKind::Manual, None)
        .await
        .unwrap();

    assert_eq!(
        observable(&root),
        before,
        "status, staged diff, HEAD, index bytes and branches"
    );
    // The snapshot holds the work tree as it was, untracked file included.
    let commit = cp.refs_json["repos"][0]["commit"].as_str().unwrap();
    assert_eq!(
        git(&root, &["show", &format!("{commit}:a.txt")]),
        "staged then edited"
    );
    assert_eq!(
        git(&root, &["show", &format!("{commit}:new.txt")]),
        "untracked"
    );
    assert_eq!(
        git(
            &root,
            &["rev-parse", &format!("refs/sei/checkpoints/{}", cp.id)]
        ),
        commit
    );
    let left: Vec<_> = fs::read_dir(root.join(".git"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("sei-checkpoint-")
        })
        .collect();
    assert!(left.is_empty(), "the private index is removed");
}

#[tokio::test]
async fn three_turn_rollback_creates_pre_rollback_and_is_itself_undoable() {
    let s = space();
    let root = repo(&s.dir, "app", &[("a.txt", "0")]);
    let project = s.project(&root, "app").await;
    let (ws, wt, agent) = s.workspace(project, CheckoutKind::Worktree, "k").await;
    let cps = s.checkpoints();
    cps.baseline(ws, agent).await.unwrap();
    let mut turns = Vec::new();
    for (n, extra) in [(1, "one.txt"), (2, "two.txt"), (3, "three.txt")] {
        fs::write(wt.join("a.txt"), n.to_string()).unwrap();
        fs::write(wt.join(extra), "x").unwrap();
        turns.push(
            cps.capture(ws, agent, CheckpointKind::TurnEnd, Some(format!("t{n}")))
                .await
                .unwrap(),
        );
    }
    let head = git(&wt, &["rev-parse", "HEAD"]);

    let back = cps.rollback(turns[1].id).await.unwrap();
    assert_eq!(back["mode"], "in_place", "{back}");
    assert_eq!(read(&wt.join("a.txt")), "2");
    assert!(wt.join("two.txt").exists());
    assert!(!wt.join("three.txt").exists(), "turn 3's new file is gone");
    assert_eq!(
        git(&wt, &["rev-parse", "HEAD"]),
        head,
        "history is not rewritten"
    );

    let pre: CheckpointId = back["protection_checkpoint_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let protection = s.store.find_checkpoint(pre).await.unwrap();
    assert_eq!(protection.kind, CheckpointKind::PreRollback);
    assert_eq!(protection.ordinal, 5, "after the baseline and three turns");
    assert_eq!(
        protection.refs_json["rollback"]["checkpoint_id"],
        turns[1].id.to_string()
    );

    // The rollback is itself undoable: back to turn 3, in place.
    let undo = cps.rollback(pre).await.unwrap();
    assert_eq!(undo["mode"], "in_place", "{undo}");
    assert_eq!(read(&wt.join("a.txt")), "3");
    assert!(wt.join("three.txt").exists());

    // Both rollbacks are on the agent's timeline.
    let db = rusqlite::Connection::open(s.home.join("sei.db")).unwrap();
    let facts: i64 = db
        .query_row(
            "SELECT count(*) FROM timeline_events e JOIN agents a ON a.head_segment_id=e.segment_id
             WHERE a.id=? AND e.kind='checkpoint'",
            [agent.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(facts, 2);
}

#[tokio::test]
async fn rollback_preserves_gitignored_build_artifacts_while_cleaning_new_tracked_files() {
    let s = space();
    let root = repo(
        &s.dir,
        "app",
        &[
            ("src/main.rs", "fn main() {}"),
            (".gitignore", "target/\nnode_modules/\n"),
        ],
    );
    let project = s.project(&root, "app").await;
    let (ws, wt, agent) = s.workspace(project, CheckoutKind::Worktree, "k").await;
    let cps = s.checkpoints();
    cps.baseline(ws, agent).await.unwrap();
    let base = s.store.checkpoints(ws).await.unwrap()[0].id;

    fs::create_dir_all(wt.join("src/gen")).unwrap();
    fs::write(wt.join("src/gen/new.rs"), "// new").unwrap();
    git(&wt, &["add", "src/gen/new.rs"]);
    fs::write(wt.join("src/main.rs"), "fn main() { changed() }").unwrap();
    for built in ["target/debug/app", "node_modules/pkg/index.js"] {
        fs::create_dir_all(wt.join(built).parent().unwrap()).unwrap();
        fs::write(wt.join(built), "built").unwrap();
    }
    cps.capture(ws, agent, CheckpointKind::TurnEnd, None)
        .await
        .unwrap();
    let staged = git(&wt, &["diff", "--cached", "--name-only"]);

    let back = cps.rollback(base).await.unwrap();
    assert_eq!(back["mode"], "in_place", "{back}");
    assert!(
        !wt.join("src/gen/new.rs").exists(),
        "new source file removed"
    );
    assert!(
        !wt.join("src/gen").exists(),
        "and the directory it left empty"
    );
    assert_eq!(read(&wt.join("src/main.rs")), "fn main() {}");
    assert_eq!(
        read(&wt.join("target/debug/app")),
        "built",
        "ignored build output kept"
    );
    assert_eq!(read(&wt.join("node_modules/pkg/index.js")), "built");
    assert_eq!(
        git(&wt, &["diff", "--cached", "--name-only"]),
        staged,
        "the user's staging area is untouched"
    );
}

#[tokio::test]
async fn multi_repo_rollback_recovers_atomically_if_second_repo_fails() {
    let s = space();
    let api = repo(&s.dir, "api", &[("a", "a0")]);
    let web = repo(&s.dir, "web", &[("b", "b0")]);
    let lead = s.project(&api, "api").await;
    let second = s.project(&web, "web").await;
    let opened = s
        .workspaces
        .create(
            &StoreCaller::Host,
            lead,
            None,
            CheckoutKind::TaskFolder,
            false,
            None,
            s.sources([lead, second]).await,
            "k".into(),
        )
        .await
        .unwrap();
    let ws = opened.workspace.workspace_id;
    let agent = s.agent(&opened.workspace.checkout_id.to_string());
    let members: Vec<PathBuf> = opened
        .workspace
        .repos
        .as_ref()
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|m| PathBuf::from(m["worktreePath"].as_str().unwrap()))
        .collect();
    let cps = s.checkpoints();
    cps.baseline(ws, agent).await.unwrap();
    let base = s.store.checkpoints(ws).await.unwrap()[0].clone();
    fs::write(members[0].join("a"), "a1").unwrap();
    fs::write(members[1].join("b"), "b1").unwrap();
    cps.capture(ws, agent, CheckpointKind::TurnEnd, None)
        .await
        .unwrap();

    // Several repositories always restore into a separate directory; the originals stay.
    let ok = cps.rollback(base.id).await.unwrap();
    assert_eq!(ok["mode"], "isolated", "{ok}");
    let dirs: Vec<PathBuf> = ok["dirs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d.as_str().unwrap().into())
        .collect();
    assert_eq!(read(&dirs[0].join("a")), "a0");
    assert_eq!(read(&dirs[1].join("b")), "b0");
    assert_eq!(read(&members[0].join("a")), "a1");
    assert_eq!(read(&members[1].join("b")), "b1");

    // The second repository loses the snapshot; the first one's restore is undone.
    let lost = base.refs_json["repos"][1]["commit"]
        .as_str()
        .unwrap()
        .to_owned();
    let web_main = PathBuf::from(base.refs_json["repos"][1]["repoPath"].as_str().unwrap());
    // The user discards the successful restore first, so nothing else holds the commit.
    let api_main = PathBuf::from(base.refs_json["repos"][0]["repoPath"].as_str().unwrap());
    git(
        &api_main,
        &["worktree", "remove", "--force", &dirs[0].to_string_lossy()],
    );
    git(
        &web_main,
        &["worktree", "remove", "--force", &dirs[1].to_string_lossy()],
    );
    git(
        &web_main,
        &[
            "update-ref",
            "-d",
            &format!("refs/sei/checkpoints/{}", base.id),
        ],
    );
    git(&web_main, &["reflog", "expire", "--expire=now", "--all"]);
    git(&web_main, &["gc", "-q", "--prune=now"]);
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&web_main)
            .args(["cat-file", "-e", &lost])
            .status()
            .unwrap()
            .code()
            != Some(0)
    );
    let before: Vec<_> = members.iter().map(|m| observable_worktree(m)).collect();

    let e = cps.rollback(base.id).await.unwrap_err();
    assert!(
        e.message.contains("web"),
        "names the failing repository: {}",
        e.message
    );
    let details = e.details.unwrap();
    let pre: CheckpointId = details["protection_checkpoint_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        !s.home.join("restores").join(pre.to_string()).exists(),
        "nothing left of the attempt"
    );
    let after: Vec<_> = members.iter().map(|m| observable_worktree(m)).collect();
    assert_eq!(after, before, "each original repository is unchanged");
    let receipt = s.store.find_checkpoint(pre).await.unwrap();
    assert!(
        receipt.refs_json["rollback"]["error"].is_string(),
        "the failure is recorded"
    );
    for m in &members {
        let list = git(m, &["worktree", "list"]);
        assert!(!list.contains(&pre.to_string()), "{list}");
    }
}

fn observable_worktree(root: &Path) -> (String, String, String) {
    (
        git(root, &["status", "--porcelain=v1", "-uall"]),
        git(root, &["rev-parse", "HEAD"]),
        fs::read_dir(root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_file())
            .map(|e| read(&e.path()))
            .collect(),
    )
}

#[tokio::test]
async fn rollback_rejects_when_another_session_holds_checkout_mutation_lock() {
    let s = space();
    let root = repo(&s.dir, "app", &[("a.txt", "0")]);
    let project = s.project(&root, "app").await;
    let (ws, wt, agent) = s.workspace(project, CheckoutKind::LocalCheckout, "k").await;
    let cps = s.checkpoints();
    cps.baseline(ws, agent).await.unwrap();
    let base = s.store.checkpoints(ws).await.unwrap()[0].id;
    fs::write(wt.join("a.txt"), "1").unwrap();
    cps.capture(ws, agent, CheckpointKind::TurnEnd, None)
        .await
        .unwrap();
    let checkout = s.store.workspace(ws).await.unwrap().checkout_id;

    // Another Session's turn holds the shared checkout.
    let turn = cps.hold(checkout).unwrap();
    let e = cps.rollback(base).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict, "{}", e.message);
    assert_eq!(read(&wt.join("a.txt")), "1");
    drop(turn);

    // A Git command outside Sei holds the index.
    fs::write(root.join(".git/index.lock"), "").unwrap();
    let e = cps.rollback(base).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict, "{}", e.message);
    fs::remove_file(root.join(".git/index.lock")).unwrap();

    // Neither refusal took a protection snapshot or touched the files.
    assert_eq!(s.store.checkpoints(ws).await.unwrap().len(), 2);
    assert_eq!(read(&wt.join("a.txt")), "1");
    assert_eq!(cps.rollback(base).await.unwrap()["mode"], "in_place");
    assert_eq!(read(&wt.join("a.txt")), "0");
}

#[tokio::test]
async fn plain_directory_rolls_back_by_manifest_and_isolates_outside_changes() {
    let s = space();
    let root = s.dir.join("notes");
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("sub/a.md"), "a0").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("sub/a.md", root.join("link")).unwrap();
    let project = s
        .store
        .register_project(
            &StoreCaller::Host,
            &ProjectRegistration {
                idempotency_key: "notes".into(),
                canonical_key: "dir:test/notes".into(),
                kind: ProjectKind::Folder,
                title: "notes".into(),
                root_path: root.to_string_lossy().into_owned(),
            },
        )
        .await
        .unwrap()
        .project_id;
    let (ws, _, agent) = s.workspace(project, CheckoutKind::Directory, "k").await;
    let cps = s.checkpoints();
    cps.baseline(ws, agent).await.unwrap();
    let base = s.store.checkpoints(ws).await.unwrap()[0].clone();
    assert_eq!(base.refs_json["kind"], "fs_cas");

    fs::write(root.join("sub/a.md"), "a1").unwrap();
    fs::write(root.join("new.md"), "n").unwrap();
    cps.capture(ws, agent, CheckpointKind::TurnEnd, None)
        .await
        .unwrap();
    let back = cps.rollback(base.id).await.unwrap();
    assert_eq!(back["mode"], "in_place", "{back}");
    assert_eq!(read(&root.join("sub/a.md")), "a0");
    assert!(!root.join("new.md").exists());
    #[cfg(unix)]
    assert_eq!(
        fs::read_link(root.join("link")).unwrap(),
        Path::new("sub/a.md")
    );

    // An edit Sei never saw: restore beside the directory, not over it.
    fs::write(root.join("sub/a.md"), "edited by hand").unwrap();
    let side = cps.rollback(base.id).await.unwrap();
    assert_eq!(side["mode"], "isolated", "{side}");
    assert_eq!(read(&root.join("sub/a.md")), "edited by hand");
    let dir = PathBuf::from(side["dirs"][0].as_str().unwrap());
    assert_eq!(read(&dir.join("sub/a.md")), "a0");

    // A link out of the directory is refused, and nothing is recorded.
    #[cfg(unix)]
    std::os::unix::fs::symlink("../../etc/passwd", root.join("sub/out")).unwrap();
    #[cfg(windows)]
    junction(&root.join("sub").join("out"), &s.dir);
    let count = s.store.checkpoints(ws).await.unwrap().len();
    let e = cps
        .capture(ws, agent, CheckpointKind::Manual, None)
        .await
        .unwrap_err();
    assert!(e.message.contains("outside"), "{}", e.message);
    assert_eq!(s.store.checkpoints(ws).await.unwrap().len(), count);
}

#[tokio::test]
async fn approved_worktree_paths_are_shared_or_copied_and_previews_stay_on_loopback() {
    let s = space();
    let config = r#"{
        "worktree": {"sharedPaths": [".vscode", "tracked.txt", "draft.txt", "missing", "../out", "escape"],
                     "copyInclude": [".worktreeinclude"]},
        "hooks": {"setup": [{"cmd": "cat .env.local > setup-saw"}]},
        "services": [{"name": "web", "cmd": "exec sleep 313", "previewUrl": "http://localhost:3000", "autoOpenPreview": true},
                     {"name": "api", "cmd": "exec sleep 314", "previewUrl": "http://evil.test/"}]
    }"#;
    let root = repo(
        &s.dir,
        "app",
        &[
            ("sei.json", config),
            (
                ".gitignore",
                ".vscode/\n.env.local\n.cache/\nsecrets/\nescape\n",
            ),
            (
                ".worktreeinclude",
                "# private copies\n.env.local\n.cache\n*.key\n!x\nsecrets/../.git\n",
            ),
            ("tracked.txt", "t"),
        ],
    );
    fs::create_dir_all(root.join(".vscode")).unwrap();
    fs::write(root.join(".vscode/settings.json"), "{}").unwrap();
    fs::write(root.join(".env.local"), "TOKEN=synthetic-marker").unwrap();
    fs::create_dir_all(root.join(".cache/deep")).unwrap();
    fs::write(root.join(".cache/deep/blob"), "c").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("/etc", root.join("escape")).unwrap();
    #[cfg(windows)]
    junction(&root.join("escape"), Path::new("C:\\Windows"));
    // Untracked but not ignored: the user's work in progress, not shared state.
    fs::write(root.join("draft.txt"), "wip").unwrap();
    let project = s.project(&root, "app").await;
    let open = |key: &'static str| {
        s.workspaces.create(
            &StoreCaller::Host,
            project,
            None,
            CheckoutKind::Worktree,
            false,
            None,
            vec![],
            key.into(),
        )
    };
    // Nothing is shared or copied until the configuration, include list included, is approved.
    let first = open("k1").await.unwrap();
    let wt = PathBuf::from(&first.workspace.root_path);
    assert!(first.paths.is_empty() && !wt.join(".env.local").exists());
    let review = s
        .workspaces
        .hooks_review(first.workspace.workspace_id)
        .await
        .unwrap();
    let shown = review.to_string();
    assert!(
        shown.contains("copy into new worktrees: .env.local"),
        "{shown}"
    );
    assert!(
        shown.contains("share with new worktrees: .vscode"),
        "{shown}"
    );
    let HookState::NeedsApproval { config_sha256 } = first.hooks else {
        panic!()
    };
    s.workspaces
        .approve_hooks(first.workspace.workspace_id, config_sha256)
        .await
        .unwrap();

    let second = open("k2").await.unwrap();
    let wt = PathBuf::from(&second.workspace.root_path);
    let action = |p: &str| {
        second
            .paths
            .iter()
            .find(|l| l.path == p)
            .map(|l| l.action)
            .unwrap_or("absent")
    };
    #[cfg(windows)]
    assert_eq!(action(".vscode"), "skipped");
    #[cfg(unix)]
    assert_eq!(action(".vscode"), "shared");
    #[cfg(unix)]
    assert_eq!(
        fs::read_link(wt.join(".vscode")).unwrap(),
        root.join(".vscode").canonicalize().unwrap()
    );
    assert_eq!(action(".env.local"), "copied");
    assert!(
        !fs::symlink_metadata(wt.join(".env.local"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "a private copy"
    );
    assert_eq!(action(".cache"), "copied");
    assert_eq!(read(&wt.join(".cache/deep/blob")), "c");
    assert_eq!(
        action("tracked.txt"),
        "skipped",
        "the checkout already has tracked files"
    );
    assert_eq!(
        action("draft.txt"),
        "skipped",
        "only ignored entries are shared: {:?}",
        second.paths
    );
    assert!(!wt.join("draft.txt").exists());
    assert_eq!(action("missing"), "skipped");
    assert_eq!(action("../out"), "skipped");
    assert_eq!(
        action("escape"),
        "skipped",
        "a link out of the source is never shared"
    );
    assert_eq!(action("*.key"), "absent", "globs are ignored");
    assert!(!wt.join("escape").exists());
    // Setup ran after the copies, and saw them.
    assert_eq!(read(&wt.join("setup-saw")), "TOKEN=synthetic-marker");
    let HookState::Ran { previews, .. } = &second.hooks else {
        panic!("{:?}", second.hooks)
    };
    assert_eq!(previews.len(), 1, "{previews:?}");
    assert_eq!(previews[0]["url"], "http://localhost:3000");
    assert_eq!(previews[0]["auto_open"], true);

    // The include list changing on disk after approval neither widens the copy nor runs.
    fs::write(root.join(".worktreeinclude"), ".env.local\nsecrets\n").unwrap();
    fs::create_dir_all(root.join("secrets")).unwrap();
    fs::write(root.join("secrets/k"), "k").unwrap();
    git(&root, &["add", ".worktreeinclude"]);
    git(&root, &["commit", "-qm", "widen"]);
    let third = open("k3").await.unwrap();
    assert!(
        matches!(third.hooks, HookState::NeedsApproval { .. }),
        "{:?}",
        third.hooks
    );
    assert!(
        !PathBuf::from(&third.workspace.root_path)
            .join("secrets")
            .exists()
    );
    s.workspaces
        .settle(second.workspace.workspace_id)
        .await
        .unwrap();
    for w in [
        first.workspace.workspace_id,
        second.workspace.workspace_id,
        third.workspace.workspace_id,
    ] {
        let _ = s
            .workspaces
            .archive(&StoreCaller::Host, w, ACTOR, "done", true)
            .await;
    }
    let _ = Command::new("pkill").args(["-f", "sleep 31[34]"]).status();
}

#[cfg(unix)]
#[tokio::test]
async fn worktree_include_blocks_copy_on_untrusted_repo_and_cleans_on_failure() {
    use std::os::unix::fs::PermissionsExt;
    let s = space();
    let files = [
        (
            "sei.json",
            r#"{"worktree": {"copyInclude": [".worktreeinclude"]}}"#,
        ),
        (".gitignore", "local/\n.env\n"),
        (".worktreeinclude", "local/keys\n.env\n"),
    ];
    let root = repo(&s.dir, "app", &files);
    fs::create_dir_all(root.join("local/keys")).unwrap();
    fs::write(root.join("local/keys/a"), "synthetic").unwrap();
    fs::write(root.join("local/keys/b"), "synthetic").unwrap();
    fs::set_permissions(root.join("local/keys/b"), fs::Permissions::from_mode(0o000)).unwrap();
    fs::write(root.join(".env"), "A=1").unwrap();
    let project = s.project(&root, "app").await;
    let open = async |key: &str| {
        let (kind, host) = (CheckoutKind::Worktree, &StoreCaller::Host);
        let made =
            (s.workspaces).create(host, project, None, kind, false, None, vec![], key.into());
        made.await.unwrap()
    };
    let has = |at: &str, name: &str| PathBuf::from(at).join(name).exists();
    let first = open("k1").await;
    assert!(first.paths.is_empty());
    for name in ["local", ".env"] {
        assert!(!has(&first.workspace.root_path, name), "{name}");
    }

    let HookState::NeedsApproval { config_sha256 } = first.hooks else {
        panic!()
    };
    let id = first.workspace.workspace_id;
    s.workspaces.approve_hooks(id, config_sha256).await.unwrap();
    let second = open("k2").await;
    let did: Vec<_> = (second.paths.iter())
        .map(|linked| (linked.path.as_str(), linked.action))
        .collect();
    assert_eq!(did, [("local/keys", "skipped"), (".env", "copied")]);
    assert!(second.paths[0].reason.is_some());
    let at = &second.workspace.root_path;
    assert!(!has(at, "local") && has(at, ".env"));
}

#[tokio::test]
async fn checkpoint_refs_follow_the_data_contract_and_diff_reads_without_recording() {
    let s = space();
    let root = repo(&s.dir, "app", &[("a.txt", "1\n2\n")]);
    let project = s.project(&root, "app").await;
    let (ws, wt, agent) = s.workspace(project, CheckoutKind::Worktree, "k").await;
    let cps = s.checkpoints();
    cps.baseline(ws, agent).await.unwrap();
    let base = s.store.checkpoints(ws).await.unwrap()[0].clone();
    fs::write(wt.join("a.txt"), "1\nchanged\nadded\n").unwrap();
    fs::write(wt.join("b.txt"), "b\n").unwrap();
    let turn = cps
        .capture(ws, agent, CheckpointKind::TurnEnd, Some("t1".into()))
        .await
        .unwrap();

    let r = &turn.refs_json;
    assert_eq!(r["kind"], "git");
    assert_eq!(r["gitRef"], format!("refs/sei/checkpoints/{}", turn.id));
    assert_eq!(r["headSha"], git(&wt, &["rev-parse", "HEAD"]));
    assert_eq!(
        r["repoPath"],
        sei_os::fs::full(&wt).unwrap().to_string_lossy().as_ref()
    );
    // Against the baseline: a.txt changed (1 line out, 2 in) and b.txt was added.
    assert_eq!(
        (
            r["filesChanged"].as_u64(),
            r["insertions"].as_u64(),
            r["deletions"].as_u64()
        ),
        (Some(2), Some(3), Some(1))
    );
    assert_eq!(r["repos"][0]["filesChanged"], 2);
    assert_eq!(
        (r["portable"].clone(), r["host_id"].is_string()),
        (false.into(), true)
    );

    let noted = cps
        .capture_noted(
            ws,
            agent,
            CheckpointKind::Manual,
            None,
            Some("before the refactor".into()),
        )
        .await
        .unwrap();
    assert_eq!(noted.refs_json["note"], "before the refactor");
    assert_eq!(
        noted.refs_json["filesChanged"], 0,
        "nothing changed since the turn"
    );

    let between = cps.diff(base.id, Some(turn.id)).await.unwrap();
    let files = &between["repos"][0]["files"];
    assert_eq!(files.as_array().unwrap().len(), 2, "{between}");
    assert!(
        files
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["path"] == "b.txt" && f["status"] == "added")
    );
    // Against the files now: reads only, records and pins nothing.
    fs::remove_file(wt.join("b.txt")).unwrap();
    let refs_before = git(&wt, &["for-each-ref", "refs/sei"]);
    let count = s.store.checkpoints(ws).await.unwrap().len();
    let now = cps.diff(turn.id, None).await.unwrap();
    assert_eq!(now["repos"][0]["files"][0]["path"], "b.txt", "{now}");
    assert_eq!(now["repos"][0]["files"][0]["status"], "deleted");
    assert_eq!(s.store.checkpoints(ws).await.unwrap().len(), count);
    assert_eq!(git(&wt, &["for-each-ref", "refs/sei"]), refs_before);

    // A row in the earlier shape, `repos` with `head` and no change counts, still reads and restores.
    let old = &base.refs_json["repos"][0];
    let legacy = serde_json::json!({ "kind": "git", "repos": [{ "repoPath": old["repoPath"], "commit": old["commit"],
        "tree": old["tree"], "head": old["headSha"] }], "portable": false });
    let db = rusqlite::Connection::open(s.home.join("sei.db")).unwrap();
    db.execute(
        "INSERT INTO checkpoints(id,workspace_id,agent_id,ordinal,kind,refs_json,captured_at)
         VALUES('cpk_01ARZ3NDEKTSV4RRFFQ69G5FAV',?,?,99,'manual',?,'2026-12-21T00:00:00Z')",
        (ws.to_string(), agent.to_string(), legacy.to_string()),
    )
    .unwrap();
    let legacy_id: CheckpointId = "cpk_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    assert!(cps.diff(legacy_id, Some(turn.id)).await.is_ok());
    // b.txt was deleted outside Sei, so the restore goes beside the worktree.
    let back = cps.rollback(legacy_id).await.unwrap();
    assert_eq!(back["mode"], "isolated", "{back}");
    assert_eq!(
        read(&PathBuf::from(back["dirs"][0].as_str().unwrap()).join("a.txt")),
        "1\n2\n"
    );
}

#[tokio::test]
async fn a_worktree_a_crash_left_unrecorded_is_listed_once_and_never_deleted() {
    let s = space();
    let root = repo(&s.dir, "app", &[("a.txt", "a")]);
    let project = s.project(&root, "app").await;
    let kept = s
        .workspaces
        .create(
            &StoreCaller::Host,
            project,
            None,
            CheckoutKind::Worktree,
            false,
            None,
            vec![],
            "recorded".into(),
        )
        .await
        .unwrap();
    // As if the daemon died after making the directory and before recording it.
    let left = s
        .home
        .join("worktrees")
        .join(project.to_string())
        .join("0123456789abcdef");
    fs::create_dir_all(left.join("app")).unwrap();
    fs::write(left.join("app/draft.txt"), "unsaved").unwrap();
    s.workspaces.quarantine_orphans().await.unwrap();
    s.workspaces.quarantine_orphans().await.unwrap();
    let listed = s.audit("quarantine.jsonl");
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0]["path"].as_str(), left.to_str());
    assert_eq!(
        fs::read_to_string(left.join("app/draft.txt")).unwrap(),
        "unsaved"
    );
    assert!(Path::new(&kept.workspace.root_path).exists());
}
