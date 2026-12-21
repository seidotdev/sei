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
    let path = dir.path().canonicalize().unwrap();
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
            None,
            vec![],
            "key-b".into(),
        )
        .await
        .unwrap();
    assert_ne!(Path::new(&b.workspace.root_path).parent(), Some(parent));
    let again = s
        .workspaces
        .create(
            &StoreCaller::Host,
            project,
            Some("Fix login".into()),
            CheckoutKind::Worktree,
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

    // Once pushed, the checkout is deleted with its branch, and the audit names who and why.
    git(&wt, &["push", "-q", "origin", "HEAD"]);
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
            Some("only-web".into()),
            vec![second, lead],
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
            None,
            vec![lead, second],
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
}

#[tokio::test]
async fn approved_hooks_run_from_the_snapshot_and_settle_stops_marked_services() {
    let s = space();
    let config = r#"{
        "hooks": {"setup": [{"cmd": "echo set > setup-ran"}], "onSettle": [{"cmd": "echo s > settled"}],
                  "teardown": [{"cmd": "echo t > ../../torn-$PPID"}]},
        "services": [{"name": "web", "cmd": "exec sleep 311", "stopOnSettle": true},
                     {"name": "db", "cmd": "exec sleep 312"}]
    }"#;
    let root = repo(&s.dir, "app", &[("sei.json", config)]);
    let project = s.project(&root, "app").await;
    let open = |key: &'static str| {
        s.workspaces.create(
            &StoreCaller::Host,
            project,
            None,
            CheckoutKind::Worktree,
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
    let alive = |arg: &str| {
        Command::new("pgrep")
            .args(["-f", arg])
            .output()
            .unwrap()
            .status
            .success()
    };
    assert!(alive("sleep 311") && alive("sleep 312"));

    s.workspaces
        .settle(second.workspace.workspace_id)
        .await
        .unwrap();
    assert!(cwd.join("settled").exists());
    assert!(!alive("sleep 311"), "stop-on-settle service left running");
    assert!(alive("sleep 312"));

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
    assert!(!alive("sleep 312"), "archive stops every service");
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
