//! Actions towards the outside, against a receiver on this machine that keeps all it is told to
//! do. A process of its own does each and is killed on the way.
use sei_control::{
    cancel,
    effects::{Remote, carry_out, reconcile},
};
use sei_store::{
    EffectStore, ProjectStore, TaskStore, WorkspaceStore,
    sqlite::{StoreError, StorePool},
};
use sei_types::{
    id::AgentId,
    schema::{CheckoutKind, ProjectKind, WorkItemKind},
    store::{
        Choice, EffectFact, EffectIntent, EffectView, ProjectRegistration, RunRequest, StoreCaller,
        WorkItemChange, WorkItemDraft, WorkspaceCreate,
    },
};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::Path,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const CRASH: &str = "SEI_TEST_EFFECT_CRASH";

/// Does whatever it is told, as often as it is told, so that a repetition shows.
#[derive(Clone)]
struct Receiver {
    at: SocketAddr,
    done: Arc<Mutex<Vec<Value>>>,
    mute: Arc<AtomicBool>,
}

impl Receiver {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let new = Self {
            at: listener.local_addr().unwrap(),
            done: Arc::default(),
            mute: Arc::default(),
        };
        let own = new.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                own.serve(stream.unwrap());
            }
        });
        new
    }

    fn serve(&self, mut stream: TcpStream) {
        let mut line = String::new();
        let _ = BufReader::new(&stream).read_line(&mut line);
        let Ok(told) = serde_json::from_str::<Value>(&line) else {
            return;
        };
        let mut done = self.done.lock().unwrap();
        if told["do"].is_string() {
            done.push(told.clone());
        }
        let id = [&told["do"], &told["ask"]]
            .into_iter()
            .find(|v| v.is_string());
        let has = done.iter().position(|d| Some(&d["do"]) == id);
        if !self.mute.load(Ordering::Relaxed) {
            let _ = writeln!(stream, "{}", json!({ "has": has.map(|n| format!("r{n}")) }));
        }
    }

    fn count(&self) -> usize {
        self.done.lock().unwrap().len()
    }
}

struct Loopback {
    at: SocketAddr,
    /// Where this process dies.
    crash: Option<String>,
}

impl Loopback {
    fn dies(&self, at: &str) {
        if self.crash.as_deref() == Some(at) {
            #[cfg(unix)]
            nix::sys::signal::kill(nix::unistd::Pid::this(), nix::sys::signal::SIGKILL).unwrap();
            // Nothing of this process runs on its way out, no destructor either.
            #[cfg(windows)]
            std::process::abort();
            // The signal may reach another thread first; nothing more may happen here.
            #[cfg(unix)]
            loop {
                std::thread::park();
            }
        }
    }

    fn tell(&self, what: Value) -> EffectFact {
        let mut stream = TcpStream::connect(self.at).unwrap();
        writeln!(stream, "{what}").unwrap();
        self.dies("sent");
        let mut line = String::new();
        let _ = BufReader::new(&stream).read_line(&mut line);
        self.dies("received");
        match serde_json::from_str::<Value>(&line) {
            Err(_) => EffectFact::Unknown("no answer".into()),
            Ok(said) => match said["has"].as_str() {
                Some(its) => EffectFact::Arrived(its.into()),
                None => EffectFact::NeverArrived("it is not there".into()),
            },
        }
    }
}

impl Remote for Loopback {
    async fn send(&self, effect: &EffectView, payload: &Value) -> EffectFact {
        self.dies("claimed");
        self.tell(json!({ "do": effect.operation_id, "what": payload }))
    }

    async fn look_up(&self, effect: &EffectView) -> EffectFact {
        self.tell(json!({ "ask": effect.operation_id }))
    }
}

fn release(key: &str) -> WorkItemDraft {
    WorkItemDraft {
        uses: vec![],
        no_review: false,
        independent_review: false,
        notify: false,
        check: None,
        ongoing: false,
        copied_from: None,
        how: Default::default(),
        goes_on: None,
        idempotency_key: key.into(),
        kind: WorkItemKind::Task,
        project_id: "prj_01JX0000000000000000000000".parse().unwrap(),
        parent_id: None,
        goal_id: None,
        title: "Release".into(),
        objective: None,
        done_when: None,
        verify: None,
        depends_on: Vec::new(),
        draft: false,
        from_task: None,
        budget: None,
    }
}

/// A Task whose first run is at a step that has not begun, and an action that a grant allows.
async fn fixture(space: &Path) -> (StorePool, AgentId, EffectIntent) {
    let host = &StoreCaller::Host;
    let store = StorePool::open(space).unwrap();
    store.init_space().await.unwrap();
    let root = std::path::absolute("/work/demo").unwrap();
    let root = root.to_str().unwrap().to_owned();
    let project = ProjectRegistration {
        idempotency_key: "p".into(),
        canonical_key: "git:h/a/demo".into(),
        kind: ProjectKind::Git,
        title: "Demo".into(),
        root_path: root.clone(),
    };
    let project_id = (store.register_project(host, &project).await.unwrap()).project_id;
    let workspace = WorkspaceCreate {
        idempotency_key: "w".into(),
        project_id,
        title: "w".into(),
        kind: CheckoutKind::LocalCheckout,
        root_path: root.clone(),
        branch: None,
        base_ref: None,
        managed: false,
        repos: None,
    };
    let workspace = store.create_workspace(host, &workspace).await.unwrap();
    let task = WorkItemDraft {
        project_id,
        ..release("t")
    };
    let task_id = store.create_work_item(host, &task).await.unwrap();
    let run = RunRequest {
        idempotency_key: "r".into(),
        request: json!({}),
        task_id,
        revision: 1,
        workspace_id: Some(workspace.workspace_id),
        choice: Some(Choice {
            provider: "codex".into(),
            model: None,
            effort: None,
        }),
        fresh_context: None,
        reviewed: false,
        retry: None,
        batch: None,
        for_lead: false,
        scheduled_at: None,
        launch: json!({}),
    };
    let run = store.run_task(host, &run).await.unwrap();
    let agent_id = run.session.session_id.agent();
    db(space)
        .execute(
            "INSERT INTO standing_grants(id,bot_id,scope,model,grant_kind,policy_json,granted_by_member,expires_at,created_at)
             VALUES('grt_1',?,'post','m','outbound_action','{\"destinations\":[\"here\"]}','owner','2999-01-01T00:00:00Z','now')",
            [agent_id.to_string()],
        )
        .unwrap();
    let intent = EffectIntent {
        operation_id: "release-1".into(),
        agent_id,
        task_id: Some(task_id),
        run_id: Some(run.run_id),
        action: "post".into(),
        destination: "here".into(),
        payload: json!({ "text": "released" }),
        grant_ref: "grt_1".into(),
    };
    (store, agent_id, intent)
}

fn db(space: &Path) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(space.join("sei.db")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db
}

/// A process that another test starts holds a copy of the closed store's lock until it runs.
async fn reopen(space: &Path) -> StorePool {
    let start = Instant::now();
    loop {
        match StorePool::open(space) {
            Err(StoreError::WriterActive) if start.elapsed() < Duration::from_secs(5) => {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            opened => return opened.unwrap(),
        }
    }
}

/// Not a test: the process that [`reconcile_on_restart_after_send_or_revocation`] starts.
#[tokio::test]
async fn one_that_dies() {
    let Ok(given) = std::env::var(CRASH) else {
        return;
    };
    let given: Value = serde_json::from_str(&given).unwrap();
    let text = |key: &str| given[key].as_str().unwrap().to_owned();
    let store = reopen(Path::new(&text("space"))).await;
    let intent = EffectIntent {
        operation_id: "release-1".into(),
        agent_id: text("agent").parse().unwrap(),
        task_id: Some(text("task").parse().unwrap()),
        run_id: Some(text("run")),
        action: "post".into(),
        destination: "here".into(),
        payload: json!({ "text": "released" }),
        grant_ref: "grt_1".into(),
    };
    let remote = Loopback {
        at: text("at").parse().unwrap(),
        crash: Some(text("crash")),
    };
    remote.dies("nothing");
    if text("crash") == "intent" {
        store.intend(&intent).await.unwrap();
        remote.dies("intent");
    }
    carry_out(&store, &remote, &intent).await.unwrap();
    remote.dies("settled");
}

/// Let a process of its own carry it out and die at `crash`.
async fn die(
    space: &Path,
    intent: &EffectIntent,
    receiver: &Receiver,
    crash: &str,
    arrived: usize,
) {
    let given = json!({ "space": space, "agent": intent.agent_id, "task": intent.task_id,
        "run": intent.run_id, "at": receiver.at.to_string(), "crash": crash });
    let died = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "one_that_dies"])
        .env(CRASH, given.to_string())
        .output()
        .unwrap();
    #[cfg(unix)]
    let killed = std::os::unix::process::ExitStatusExt::signal(&died.status) == Some(9);
    // What `abort` ends with: STATUS_STACK_BUFFER_OVERRUN.
    #[cfg(windows)]
    let killed = died.status.code() == Some(0xC000_0409_u32 as i32);
    assert!(killed, "{crash}: {died:?}");
    let start = Instant::now();
    while receiver.count() < arrived && start.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(receiver.count(), arrived, "{crash}");
}

fn revoke(space: &Path) {
    db(space)
        .execute(
            "UPDATE standing_grants SET revoked_at='now',revoked_reason='r'",
            [],
        )
        .unwrap();
}

#[tokio::test]
async fn one_that_died_before_the_intent_or_after_the_receipt_leaves_nothing_open() {
    for (crash, arrived) in [("nothing", 0), ("settled", 1)] {
        for revoked in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let space = dir.path().join("space");
            let (store, _, intent) = fixture(&space).await;
            drop(store);
            let receiver = Receiver::start();
            die(&space, &intent, &receiver, crash, arrived).await;
            if revoked {
                revoke(&space);
            }
            let store = reopen(&space).await;
            let remote = Loopback {
                at: receiver.at,
                crash: None,
            };
            assert!(reconcile(&store, &remote).await.unwrap().is_empty());
            assert_eq!(store.due_steps(true).await.unwrap().len(), 1);
            let again = carry_out(&store, &remote, &intent).await;
            let refused = revoked && arrived == 0;
            assert_eq!(again.is_err(), refused, "{crash}, {revoked}: {again:?}");
            assert_eq!(receiver.count(), usize::from(!refused));
        }
    }
}

#[tokio::test]
async fn reconcile_on_restart_after_send_or_revocation() {
    // Where it died, whether the other side has it, and what is known of it in the end.
    for (crash, arrived, ends) in [
        ("intent", 0, "sent"),
        ("claimed", 0, "failed"),
        ("sent", 1, "sent"),
        ("received", 1, "sent"),
    ] {
        for since in ["nothing", "revoked", "cancelled", "no answer"] {
            let case = format!("{crash}, then {since}");
            let dir = tempfile::tempdir().unwrap();
            let space = dir.path().join("space");
            let (store, agent, intent) = fixture(&space).await;
            drop(store);
            let receiver = Receiver::start();
            die(&space, &intent, &receiver, crash, arrived).await;

            let store = reopen(&space).await;
            // The run does not go on before it is known what it did.
            assert!(store.due_steps(true).await.unwrap().is_empty(), "{case}");
            match since {
                "revoked" => revoke(&space),
                "cancelled" => {
                    let ended = store.drop_step(agent, true, "stopped").await.unwrap();
                    assert_eq!(ended.unwrap().outcome.as_deref(), Some("cancelled"));
                }
                "no answer" => receiver.mute.store(true, Ordering::Relaxed),
                _ => {}
            }
            let allowed = !matches!(since, "revoked" | "cancelled");
            let (ends, count) = match crash {
                // Nobody had begun to send it, so it is sent now, or never.
                "intent" if allowed => (ends, 1),
                "intent" => ("withdrawn", 0),
                _ => (ends, arrived),
            };
            let remote = Loopback {
                at: receiver.at,
                crash: None,
            };
            let left = reconcile(&store, &remote).await.unwrap();
            if since == "no answer" {
                assert_eq!(left[0].state, "unknown", "{case}");
                assert!(store.due_steps(true).await.unwrap().is_empty(), "{case}");
                // It may be asked again as often as it takes. That does nothing there.
                reconcile(&store, &remote).await.unwrap();
                assert_eq!(receiver.count(), count, "{case}");
                receiver.mute.store(false, Ordering::Relaxed);
                reconcile(&store, &remote).await.unwrap();
            }
            // Whoever comes with the same action again learns how it went.
            assert!(
                reconcile(&store, &remote).await.unwrap().is_empty(),
                "{case}"
            );
            if allowed {
                let again = carry_out(&store, &remote, &intent).await.unwrap();
                assert_eq!(again.state, ends, "{case}");
            }
            let shown = store.work_items(None).await.unwrap()[0].runs[0].effects[0].clone();
            assert_eq!(shown.state, ends, "{case}");
            assert_eq!(shown.external_ref.is_some(), ends == "sent", "{case}");
            assert_eq!(receiver.count(), count, "{case}");
            let due = store.due_steps(true).await.unwrap().len();
            assert_eq!(due, usize::from(since != "cancelled"), "{case}");
        }
    }
}

/// A Task turns out to need another one first while something it does is on its way out.
#[tokio::test]
async fn late_prerequisite_blocks_delivery() {
    // Where it was when that was said, and what has arrived in the end.
    for (crash, ends, count) in [
        ("", "", 0),
        ("intent", "withdrawn", 0),
        ("claimed", "failed", 0),
        ("sent", "sent", 1),
        ("received", "sent", 1),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let space = dir.path().join("space");
        let (store, agent, intent) = fixture(&space).await;
        let task = intent.task_id.unwrap();
        let host = &StoreCaller::Host;
        let project = store.work_items(Some(task)).await.unwrap()[0].project_id;
        let first = WorkItemDraft {
            project_id: project.unwrap(),
            ..release("first")
        };
        let first = store.create_work_item(host, &first).await.unwrap();
        let receiver = Receiver::start();
        drop(store);
        if !crash.is_empty() {
            die(&space, &intent, &receiver, crash, count).await;
        }
        let store = reopen(&space).await;
        let late = WorkItemChange::Update {
            uses: vec![],
            not_uses: vec![],
            share_results: None,
            depends_on: vec![first],
            not_depends_on: vec![],
            goal_id: None,
            max_open: None,
            max_drafts: None,
            budget: None,
        };
        (store.change_work_item(host, "late", task, &late).await).unwrap();
        let remote = Loopback {
            at: receiver.at,
            crash: None,
        };
        // What may have happened is looked up, and nothing is sent.
        reconcile(&store, &remote).await.unwrap();
        let of_run = store.work_items(Some(task)).await.unwrap()[0].runs[0]
            .effects
            .clone();
        let state = of_run.first().map_or("", |effect| effect.state.as_str());
        assert_eq!((state, receiver.count()), (ends, count), "{crash}");
        let more = EffectIntent {
            operation_id: "release-2".into(),
            ..intent
        };
        let refused = carry_out(&store, &remote, &more).await.unwrap_err();
        assert!(refused.message.contains("depends on"), "{refused:?}");
        assert_eq!(receiver.count(), count, "{crash}");
        // Nor is it accepted as done, and what it did until now is kept.
        store.drop_step(agent, true, "stopped").await.unwrap();
        let done = store.change_work_item(host, "done", task, &WorkItemChange::Complete);
        assert!(done.await.is_err(), "{crash}");
    }
}

/// A turn that does not end is told to a person as such, and never taken for one that did.
#[tokio::test]
async fn what_does_not_stop_in_time_is_reported_and_stays_open() {
    let dir = tempfile::tempdir().unwrap();
    let (store, agent, intent) = fixture(&dir.path().join("space")).await;
    let task = intent.task_id.unwrap();
    let turn = store.open_step(agent).await.unwrap().0;
    store.claim_step(&turn, "d").await.unwrap();
    let cancel = WorkItemChange::Cancel;
    (store
        .change_work_item(&StoreCaller::Host, "c", task, &cancel)
        .await)
        .unwrap();
    let told = std::cell::Cell::new(0);
    let limit = Duration::from_millis(200);
    let left = cancel::tree(&store, task, limit, |session| {
        assert_eq!(session, agent);
        told.set(told.get() + 1);
    });
    let left = left.await.unwrap();
    assert_eq!(
        left,
        [json!({ "work_item_id": task, "session_id": sei_types::id::SessionId::from(agent) })]
    );
    assert!(told.get() > 1);
    let view = store.work_items(Some(task)).await.unwrap().remove(0);
    assert_eq!(
        (view.lifecycle.as_str(), view.runs[0].outcome.as_deref()),
        ("open", None)
    );
}
