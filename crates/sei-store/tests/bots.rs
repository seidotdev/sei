//! Bots: where they may work, what they may start without asking, and what a pause stops.
use futures_lite::future::block_on;
use sei_store::{
    BotStore, ProjectStore, QueueStore, SessionStore, TaskStore, WorkspaceStore, sqlite::StorePool,
};
use sei_types::{
    error::SeiError,
    event::Outcome,
    id::{AgentId, ProjectId, QueueItemId, WorkItemId},
    schema::{BotRole, CheckoutKind, ProjectKind},
    store::{
        BotChange, BotDraft, BotView, Choice, DelegatedSession, InputOrigin, ProjectRegistration,
        Proposal, Proposed, QueueInput, RunRequest, RunStarted, StoreCaller, TurnSettlement,
        WorkItemChange, WorkspaceCreate,
    },
};
use serde_json::json;

type Answer<T> = Result<T, SeiError>;

struct Space {
    pool: StorePool,
    _dir: tempfile::TempDir,
    a: ProjectId,
    b: ProjectId,
}

fn project(pool: &StorePool, name: &str) -> ProjectId {
    block_on(pool.register_project(
        &StoreCaller::Host,
        &ProjectRegistration {
            idempotency_key: name.into(),
            canonical_key: format!("git:h/a/{name}"),
            kind: ProjectKind::Git,
            title: name.into(),
            root_path: format!("/work/{name}"),
        },
    ))
    .unwrap()
    .project_id
}

fn space() -> Space {
    let dir = tempfile::tempdir().unwrap();
    let pool = StorePool::open(&dir.path().join("space")).unwrap();
    block_on(pool.init_space()).unwrap();
    let (a, b) = (project(&pool, "alpha"), project(&pool, "beta"));
    Space {
        pool,
        _dir: dir,
        a,
        b,
    }
}

fn codex() -> Choice {
    Choice {
        provider: "codex".into(),
        model: None,
    }
}

fn draft(slug: &str, projects: &[ProjectId]) -> BotDraft {
    BotDraft {
        idempotency_key: format!("create-{slug}"),
        slug: slug.into(),
        title: "Tests".into(),
        specialty: "Keeps the tests honest.".into(),
        projects: projects.to_vec(),
        choice: Some(codex()),
    }
}

fn why<T: std::fmt::Debug>(answer: Answer<T>) -> String {
    answer.unwrap_err().to_string()
}

impl Space {
    fn create(&self, draft: &BotDraft) -> Answer<BotView> {
        block_on(self.pool.create_bot(&StoreCaller::Host, draft))
    }

    fn change(&self, key: &str, bot: AgentId, to: BotChange) -> Answer<BotView> {
        block_on(self.pool.change_bot(&StoreCaller::Host, key, bot, &to))
    }

    fn view(&self, bot: AgentId) -> BotView {
        let mut all = block_on(self.pool.bots(Some(&bot.to_string()))).unwrap();
        all.pop().unwrap()
    }

    fn say(&self, bot: AgentId, key: &str, attended: bool) -> Answer<QueueItemId> {
        let input = QueueInput {
            idempotency_key: key.into(),
            session_id: bot,
            content: "tidy up".into(),
            pass_env: Vec::new(),
            origin: InputOrigin::LocalUser(nix::unistd::geteuid().as_raw()),
            steer: false,
            turn: None,
            attended,
        };
        Ok(block_on(self.pool.enqueue(&input))?.queue_item_id)
    }

    /// The Bot takes a turn that a person started, or that something else did.
    fn turn(&self, bot: AgentId, key: &str, attended: bool) -> DelegatedSession {
        let item = self.say(bot, key, attended).unwrap();
        block_on(self.pool.dispatch(item)).unwrap().unwrap().0
    }

    fn end(&self, turn: &DelegatedSession, outcome: Outcome) {
        let end = TurnSettlement {
            outcome,
            reason: "test".into(),
            native_thread_id: Some("t1".into()),
            turn_id: Some("v1".into()),
            model: None,
            verification: None,
            usage: None,
            cause: None,
        };
        block_on(self.pool.finish_session(turn, end)).unwrap();
    }

    fn propose(
        &self,
        turn: &DelegatedSession,
        call: &str,
        project: ProjectId,
        title: &str,
    ) -> Answer<WorkItemId> {
        block_on(self.pool.propose(
            turn.physical_session_id,
            call,
            &Proposal {
                project_id: project,
                title: title.into(),
                objective: None,
                done_when: None,
            },
        ))
    }

    /// A whole turn that suggests these Tasks, and what the host made of them.
    fn suggests(
        &self,
        bot: AgentId,
        key: &str,
        attended: bool,
        named: Option<ProjectId>,
        tasks: &[(ProjectId, &str)],
    ) -> Proposed {
        let turn = self.turn(bot, key, attended);
        for (i, (project, title)) in tasks.iter().enumerate() {
            self.propose(&turn, &i.to_string(), *project, title)
                .unwrap();
        }
        self.end(&turn, Outcome::Succeeded);
        block_on(
            self.pool
                .settle_proposals(turn.physical_session_id, named.into_iter().collect()),
        )
        .unwrap()
    }

    fn approve(&self, task: WorkItemId) -> Answer<()> {
        let key = format!("approve-{task}");
        let change = WorkItemChange::Approve;
        block_on((self.pool).change_work_item(&StoreCaller::Host, &key, task, &change)).map(|_| ())
    }

    fn run(&self, task: WorkItemId, key: &str) -> Answer<RunStarted> {
        let workspace = block_on(self.pool.create_workspace(
            &StoreCaller::Host,
            &WorkspaceCreate {
                idempotency_key: format!("w-{task}"),
                project_id: self.a,
                title: "w".into(),
                kind: CheckoutKind::LocalCheckout,
                root_path: "/work/alpha".into(),
                branch: None,
                base_ref: None,
                managed: false,
                repos: None,
            },
        ))
        .unwrap();
        block_on(self.pool.run_task(
            &StoreCaller::Host,
            &RunRequest {
                idempotency_key: key.into(),
                request: json!({}),
                task_id: task,
                revision: 1,
                workspace_id: Some(workspace.workspace_id),
                choice: Some(codex()),
                fresh_context: None,
                reviewed: false,
                retry: None,
                batch: None,
                launch: json!({ "place": "here" }),
            },
        ))
    }
}

#[test]
fn a_bot_is_one_identity_that_works_only_where_it_is_bound() {
    let s = space();
    let bot = s.create(&draft("tester", &[s.a])).unwrap();
    assert_eq!(bot.role, BotRole::Specialist);
    assert_eq!(bot.projects, [s.a]);
    // Asked again it is the same one, and nobody else gets its name in any project.
    assert_eq!(s.create(&draft("tester", &[s.a])).unwrap().id, bot.id);
    let other = BotDraft {
        idempotency_key: "elsewhere".into(),
        ..draft("tester", &[s.b])
    };
    assert!(why(s.create(&other)).contains("has this name already"));
    for slug in ["", "-a", "A", "all projects", "*"] {
        assert!(s.create(&draft(slug, &[])).is_err(), "{slug}");
    }
    assert!(
        s.create(&BotDraft {
            specialty: " ".into(),
            ..draft("vague", &[])
        })
        .is_err()
    );

    let turn = s.turn(bot.id, "one", true);
    assert_eq!(turn.workspace_id, None);
    assert_eq!(turn.coordinator_id, bot.id);
    assert!(why(s.propose(&turn, "1", s.b, "Elsewhere")).contains("does not work in that project"));
    let task = s.propose(&turn, "1", s.a, "Tidy up").unwrap();
    // The same call told twice is one suggestion.
    assert_eq!(s.propose(&turn, "1", s.a, "Tidy up").unwrap(), task);
    assert_eq!(s.view(bot.id).proposals, [task]);
    s.end(&turn, Outcome::Succeeded);
    // The turn is over, and so is its say.
    assert!(s.propose(&turn, "2", s.a, "Late").is_err());

    // @sei works everywhere, and nobody binds a coordinator.
    let all = block_on(s.pool.bots(None)).unwrap();
    let sei = &all[0];
    assert_eq!(sei.role, BotRole::SpaceCoordinator);
    assert_eq!(sei.projects.len(), 2);
    let bind = BotChange::Projects {
        bind: vec![s.a],
        unbind: vec![],
    };
    assert!(why(s.change("c", sei.id, bind)).contains("coordinator"));
}

#[test]
fn bot_propose_first_holds_dispatch_until_approved_and_pause_freezes_all_children() {
    let s = space();
    let bot = s.create(&draft("tester", &[s.a, s.b])).unwrap().id;
    let title = |n: u32| format!("Task {n}");

    // A person at the screen, one plain Task, and one project that they named.
    let done = s.suggests(bot, "k1", true, Some(s.a), &[(s.a, &title(1))]);
    let ready = done.ready.expect("it may start");
    assert_eq!(done.waiting, []);

    // Each of the conditions alone keeps it a suggestion.
    let mut waits = Vec::new();
    for (key, attended, named, tasks) in [
        (
            "two",
            true,
            Some(s.a),
            vec![(s.a, title(2)), (s.a, title(3))],
        ),
        ("unnamed", true, None, vec![(s.a, title(4))]),
        ("another", true, Some(s.b), vec![(s.a, title(5))]),
        ("nobody", false, Some(s.a), vec![(s.a, title(6))]),
    ] {
        let tasks: Vec<_> = tasks.iter().map(|(p, t)| (*p, t.as_str())).collect();
        let done = s.suggests(bot, key, attended, named, &tasks);
        assert_eq!(done.ready, None, "{key}");
        assert_eq!(done.waiting.len(), tasks.len(), "{key}");
        waits.extend(done.waiting);
    }
    assert!(why(s.run(waits[0], "r0")).contains("not ready"));
    // A turn that failed decides nothing.
    let turn = s.turn(bot, "failed", true);
    s.propose(&turn, "1", s.a, &title(7)).unwrap();
    s.end(&turn, Outcome::Failed);
    let settled = block_on(s.pool.settle_proposals(turn.physical_session_id, vec![s.a])).unwrap();
    assert_eq!(settled.ready, None);

    // Approved, it runs in the Bot's name.
    s.approve(waits[0]).unwrap();
    let run = s.run(ready, "r1").unwrap();
    assert_eq!(run.session.coordinator_id, bot);

    // Paused, it takes nothing in and nothing in its charge starts. What runs is named, so that
    // each can be stopped and confirmed by itself.
    let paused = s.change("pause", bot, BotChange::Pause).unwrap();
    assert!(paused.paused_at.is_some());
    assert_eq!(
        block_on(s.pool.at_work_for(bot)).unwrap(),
        [run.session.session_id]
    );
    assert!(why(s.say(bot, "while paused", true)).contains("paused"));
    assert!(why(s.run(waits[0], "r2")).contains("paused"));
    s.end(&run.session, Outcome::Cancelled);
    assert_eq!(block_on(s.pool.at_work_for(bot)).unwrap(), []);
    // Another Bot goes on.
    let other = s.create(&draft("other", &[s.a])).unwrap().id;
    s.say(other, "other", true).unwrap();

    s.change("resume", bot, BotChange::Resume).unwrap();
    s.run(waits[0], "r3").unwrap();
    s.say(bot, "after", true).unwrap();
}

#[test]
fn a_standing_permission_holds_for_one_project_and_one_model_until_either_changes() {
    let s = space();
    let bot = s.create(&draft("tester", &[s.a, s.b])).unwrap().id;
    let allow = |key: &str| {
        s.change(
            key,
            bot,
            BotChange::AllowDispatch {
                project_id: s.a,
                max_open: 1,
                days: 7,
            },
        )
        .unwrap()
    };
    let alone = |key: &str, project, title: &str| {
        s.suggests(bot, key, false, None, &[(project, title)]).ready
    };
    let ended = |bot: AgentId| s.view(bot).dispatch[0].revoked_reason.clone();

    assert_eq!(allow("g1").dispatch[0].revoked_reason, None);
    assert_eq!(alone("other project", s.b, "One"), None);
    let first = alone("mine", s.a, "Two").expect("it is allowed");
    // One may be open, and one is.
    assert_eq!(alone("full", s.a, "Three"), None);
    let change = |key: &str, task, to| {
        block_on(s.pool.change_work_item(&StoreCaller::Host, key, task, &to)).unwrap()
    };
    change("done", first, WorkItemChange::Complete);

    // What somebody turned down does not start because it is suggested again.
    let no = s.suggests(bot, "asks", false, None, &[(s.a, "Four"), (s.a, "Five")]);
    for (i, task) in no.waiting.iter().enumerate() {
        change(&format!("no{i}"), *task, WorkItemChange::Cancel);
    }
    assert_eq!(alone("again", s.a, " four "), None);
    assert!(alone("new", s.a, "Six").is_some());

    let model = Choice {
        provider: "claude".into(),
        model: None,
    };
    s.change("model", bot, BotChange::Choose(model)).unwrap();
    assert_eq!(ended(bot).as_deref(), Some("model_changed"));
    allow("g2");
    s.change("withdraw", bot, BotChange::ProposeFirst { project_id: s.a })
        .unwrap();
    assert_eq!(ended(bot).as_deref(), Some("withdrawn"));
    allow("g3");
    let ready = s.view(bot).proposals[0];
    s.approve(ready).unwrap();
    let unbind = BotChange::Projects {
        bind: vec![],
        unbind: vec![s.a],
    };
    let left = s.change("unbind", bot, unbind).unwrap();
    assert_eq!(left.projects, [s.b]);
    assert_eq!(ended(bot).as_deref(), Some("project_unbound"));
    let turn = s.turn(bot, "left", true);
    assert!(s.propose(&turn, "1", s.a, "Seven").is_err());
}
