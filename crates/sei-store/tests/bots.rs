//! Bots: where they may work, what they may start without asking, and what a pause stops.
use futures_lite::future::block_on;
use sei_store::{
    BotStore, DutyStore, EffectStore, FeedStore, ProjectStore, QueueStore, SessionStore, StopStore,
    TakeoverStore, TaskStore, WorkspaceStore, sqlite::StorePool,
};
use sei_types::{
    error::{ErrorCode, SeiError},
    event::Outcome,
    id::{AgentId, EventId, ProjectId, QueueItemId, WorkItemId, WorkspaceId},
    schema::{
        ActorKind, BotRole, CheckoutKind, DiaryChannel, ProjectKind, TrustRole, WorkItemKind,
    },
    store::{
        BotChange, BotDraft, BotView, Choice, ConflictSide, DelegatedSession, EffectClaim,
        EffectIntent, FeedCard, GateAnswer, GateAnswered, InputOrigin, NewEvent,
        ProjectRegistration, Proposal, Proposed, QueueInput, RunRequest, RunStarted,
        SessionDelegation, StopScope, StoppedTurn, StoreCaller, Takeover, TurnSettlement,
        WorkItemChange, WorkItemDraft, WorkspaceCreate,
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

    /// The one workspace of the first project.
    fn place(&self) -> WorkspaceId {
        self.workspace("place", CheckoutKind::LocalCheckout, "/work/alpha".into())
    }

    /// One that nothing gets out of.
    fn sandbox(&self) -> WorkspaceId {
        let path = format!("/s/sandboxes/{}/0123456789abcdef/work/alpha", self.a);
        self.workspace("sandbox", CheckoutKind::Worktree, path)
    }

    fn workspace(&self, key: &str, kind: CheckoutKind, root_path: String) -> WorkspaceId {
        let new = WorkspaceCreate {
            idempotency_key: key.into(),
            project_id: self.a,
            title: "w".into(),
            managed: kind == CheckoutKind::Worktree,
            kind,
            root_path,
            branch: None,
            base_ref: None,
            repos: None,
        };
        let made = block_on(self.pool.create_workspace(&StoreCaller::Host, &new));
        made.unwrap().workspace_id
    }

    fn run(&self, task: WorkItemId, key: &str) -> Answer<RunStarted> {
        self.run_in(task, key, self.place())
    }

    fn run_in(&self, task: WorkItemId, key: &str, place: WorkspaceId) -> Answer<RunStarted> {
        block_on(self.pool.run_task(
            &StoreCaller::Host,
            &RunRequest {
                idempotency_key: key.into(),
                request: json!({}),
                task_id: task,
                revision: 1,
                workspace_id: Some(place),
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

fn task(s: &Space, key: &str) -> WorkItemDraft {
    WorkItemDraft {
        idempotency_key: key.into(),
        kind: WorkItemKind::Task,
        project_id: s.a,
        parent_id: None,
        goal_id: None,
        title: key.into(),
        objective: None,
        done_when: None,
        verify: None,
        depends_on: vec![],
        draft: false,
        from_task: None,
        budget: None,
        no_review: false,
        notify: false,
    }
}

impl Space {
    fn add(&self, draft: &WorkItemDraft) -> WorkItemId {
        block_on(self.pool.create_work_item(&StoreCaller::Host, draft)).unwrap()
    }

    fn cards(&self) -> Vec<FeedCard> {
        block_on(self.pool.cards(None)).unwrap()
    }

    /// One whole run of the Task.
    fn runs(&self, task: WorkItemId, key: &str, outcome: Outcome) {
        self.ran(self.run(task, key).unwrap(), outcome);
    }

    fn ran(&self, run: RunStarted, outcome: Outcome) {
        block_on(self.pool.claim_step(&run.session, "d")).unwrap();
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
        block_on(self.pool.finish_step(&run.session, end, None)).unwrap();
    }

    fn set(&self, key: &str, task: WorkItemId, to: WorkItemChange) -> Answer<()> {
        block_on((self.pool).change_work_item(&StoreCaller::Host, key, task, &to)).map(|_| ())
    }
}

#[test]
fn only_completions_owing_a_human_action_enter_needs_you() {
    let s = space();
    for i in 0..10 {
        let quiet = WorkItemDraft {
            no_review: true,
            ..task(&s, &format!("quiet{i}"))
        };
        let id = s.add(&quiet);
        s.runs(id, &format!("q{i}"), Outcome::Succeeded);
        // It is closed: another run of it is refused.
        assert!(why(s.run(id, &format!("again{i}"))).contains("closed"));
    }
    assert_eq!(s.cards(), []);

    let owing: Vec<_> = (0..3)
        .map(|i| s.add(&task(&s, &format!("mine{i}"))))
        .collect();
    for (i, id) in owing.iter().enumerate() {
        s.runs(*id, &format!("m{i}"), Outcome::Succeeded);
    }
    let shown = |s: &Space| -> Vec<(String, String, bool)> {
        let all = s.cards().into_iter();
        all.map(|c| (c.card_id, c.kind, c.needs_you)).collect()
    };
    let review: Vec<_> = (owing.iter())
        .map(|id| (id.to_string(), "review".to_string(), true))
        .collect();
    assert_eq!(shown(&s), review);

    // What nobody has to accept still is not done when its run was not.
    let failed = s.add(&WorkItemDraft {
        no_review: true,
        ..task(&s, "broken")
    });
    s.runs(failed, "b1", Outcome::Failed);
    let last = s.cards().pop().unwrap();
    assert_eq!((last.kind.as_str(), last.needs_you), ("failed", true));
    assert!(last.options.iter().any(|o| o.id == "retry"));
    s.runs(failed, "b2", Outcome::Succeeded);
    assert_eq!(shown(&s), review);

    // Asked for: said once, below everything that waits for a person.
    let told = s.add(&WorkItemDraft {
        no_review: true,
        notify: true,
        ..task(&s, "told")
    });
    s.runs(told, "t1", Outcome::Succeeded);
    let mut all = review.clone();
    all.push((told.to_string(), "done".into(), false));
    assert_eq!(shown(&s), all);
    s.set("seen", told, WorkItemChange::Seen).unwrap();
    assert_eq!(shown(&s), review);

    // Accepted is accepted: no second card, and the version of the others stays.
    let before = s.cards();
    s.set("ok", owing[0], WorkItemChange::Complete).unwrap();
    assert_eq!(s.cards(), before[1..]);
}

#[test]
fn a_task_in_parts_closes_with_its_last_part_or_asks() {
    let s = space();
    for (name, no_review) in [("closes", true), ("asks", false)] {
        let whole = s.add(&WorkItemDraft {
            no_review,
            ..task(&s, name)
        });
        let part = |key: &str| {
            s.add(&WorkItemDraft {
                no_review: true,
                parent_id: Some(whole),
                ..task(&s, key)
            })
        };
        let (one, two) = (part(&format!("{name}1")), part(&format!("{name}2")));
        s.runs(one, &format!("{name}r1"), Outcome::Succeeded);
        assert_eq!(s.cards(), []);
        s.runs(two, &format!("{name}r2"), Outcome::Succeeded);
        let left: Vec<_> = s.cards().into_iter().map(|c| c.card_id).collect();
        assert_eq!(
            left,
            if no_review {
                vec![]
            } else {
                vec![whole.to_string()]
            }
        );
    }
}

#[test]
fn contradicting_goals_pause_only_conflicting_actions_and_raise_one_owner_card() {
    let s = space();
    let bot = s.create(&draft("tests", &[s.a])).unwrap().id;
    let goal = |key: &str| {
        s.add(&WorkItemDraft {
            kind: WorkItemKind::Goal,
            ..task(&s, key)
        })
    };
    let of = |goal, key: &str| {
        s.add(&WorkItemDraft {
            goal_id: Some(goal),
            ..task(&s, key)
        })
    };
    let (fast, small) = (goal("fast"), goal("small"));
    let (inline, cache) = (of(fast, "inline"), of(fast, "cache"));
    let (shrink, docs) = (of(small, "shrink"), of(small, "docs"));
    let side = |goal_id, tasks: &[WorkItemId], demand: &str| ConflictSide {
        goal_id,
        tasks: tasks.to_vec(),
        demand: demand.into(),
    };
    let sides = [
        side(fast, &[inline], "copy the parser everywhere"),
        side(small, &[shrink], "keep one parser"),
    ];
    let turn = s.turn(bot, "look", true);
    let report = |key: &str, sides: &[ConflictSide; 2]| {
        block_on((s.pool).report_conflict(turn.physical_session_id, key, sides))
    };
    let foreign = [side(fast, &[shrink], "x"), sides[1].clone()];
    assert!(why(report("c0", &foreign)).contains("open Tasks of each Goal"));
    let same = [sides[0].clone(), sides[0].clone()];
    assert!(why(report("c0", &same)).contains("two different Goals"));
    let gate = report("c1", &sides).unwrap();
    // Said again, by the same call or by another one, in either order: still one question.
    assert_eq!(report("c1", &sides).unwrap(), gate);
    let [a, b] = sides.clone();
    assert_eq!(report("c2", &[b, a]).unwrap(), gate);
    let cards = s.cards();
    assert_eq!(cards.len(), 1);
    assert_eq!((cards[0].kind.as_str(), cards[0].needs_you), ("gate", true));
    assert_eq!(cards[0].lead, Some(bot.to_string()));
    let options: Vec<_> = cards[0].options.iter().map(|o| o.id.clone()).collect();
    assert_eq!(options.len(), 3);
    assert!(options.contains(&fast.to_string()) && options.contains(&small.to_string()));

    // Only what was named waits. The Bot itself goes on as well.
    for (i, held) in [inline, shrink].into_iter().enumerate() {
        assert!(why(s.run(held, &format!("h{i}"))).contains("contradict another Goal"));
    }
    s.runs(cache, "r1", Outcome::Succeeded);
    s.runs(docs, "r2", Outcome::Succeeded);
    s.end(&turn, Outcome::Succeeded);
    let next = s.turn(bot, "still here", true);

    let answer = |key: &str, approve, choice: Option<String>| -> Answer<GateAnswered> {
        let answer = GateAnswer {
            idempotency_key: key.into(),
            gate_id: gate,
            approve,
            note: None,
            choice,
        };
        block_on(s.pool.resolve_gate(&StoreCaller::Host, &answer))
    };
    for (approve, choice) in [
        (true, None),
        (false, None),
        (false, Some("both".into())),
        (true, Some(docs.to_string())),
    ] {
        assert!(why(answer("bad", approve, choice)).contains("which of the two Goals"));
    }
    let done = answer("a1", true, Some(small.to_string())).unwrap();
    assert_eq!(done.cancelled, [inline]);
    assert_eq!(answer("a1", true, Some(small.to_string())).unwrap(), done);
    let late = answer("a2", true, Some("both".into())).unwrap_err();
    assert_eq!(late.code, ErrorCode::CardClosed);
    s.run(shrink, "r3").unwrap();
    assert!(why(s.run(inline, "r4")).contains("is closed"));

    // Once somebody said that they fit together, the same thing is not asked again.
    let fit = [
        side(fast, &[cache], "keep a cache"),
        side(small, &[docs], "keep nothing"),
    ];
    let ask = |key: &str| block_on((s.pool).report_conflict(next.physical_session_id, key, &fit));
    let gate = ask("c3").unwrap();
    let both = GateAnswer {
        idempotency_key: "b1".into(),
        gate_id: gate,
        approve: true,
        note: None,
        choice: Some("both".into()),
    };
    let kept = block_on(s.pool.resolve_gate(&StoreCaller::Host, &both)).unwrap();
    assert_eq!(kept.cancelled, []);
    assert!(why(ask("c4")).contains("decided about exactly this"));
    s.run(cache, "r5").unwrap();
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

#[test]
fn nothing_starts_by_itself_past_what_somebody_allowed() {
    let s = space();
    let bot = s.create(&draft("tester", &[s.a, s.b])).unwrap().id;
    let allow = |key: &str, bot, project_id, max_open, days| {
        let to = BotChange::AllowDispatch {
            project_id,
            max_open,
            days,
        };
        s.change(key, bot, to)
    };
    let elsewhere = project(&s.pool, "gamma");
    assert!(why(allow("where", bot, elsewhere, 1, 1)).contains("does not work in this project"));
    for (open, days) in [(0, 1), (1, 0), (1, 91)] {
        let key = format!("{open} {days}");
        assert!(why(allow(&key, bot, s.a, open, days)).contains("at least 1"));
    }
    let vague = BotDraft {
        choice: None,
        ..draft("vague", &[s.a])
    };
    let vague = s.create(&vague).unwrap().id;
    assert!(why(allow("what", vague, s.a, 1, 1)).contains("choose what"));

    let alone = |title: &str| s.suggests(bot, title, false, None, &[(s.a, title)]).ready;
    allow("first", bot, s.a, 9, 1).unwrap();
    assert!(alone("One").is_some());
    let ask = BotChange::ProposeFirst { project_id: s.a };
    s.change("withdraw", bot, ask).unwrap();
    assert_eq!(alone("Two"), None);
    allow("second", bot, s.a, 9, 1).unwrap();
    assert!(alone("Three").is_some());
    let db = rusqlite::Connection::open(s._dir.path().join("space/sei.db")).unwrap();
    db.execute_batch(
        "DROP TRIGGER trg_standing_grants_row_immutable;
         UPDATE standing_grants SET expires_at='2020-01-01T00:00:00.000Z' WHERE revoked_at IS NULL;",
    )
    .unwrap();
    assert_eq!(alone("Four"), None);

    // What a person did not say themselves is part of what the turn was told.
    let guided = |key: &str, attended| {
        let turn = s.turn(bot, key, true);
        let guidance = QueueInput {
            idempotency_key: format!("guide {key}"),
            session_id: bot,
            content: "and this".into(),
            pass_env: Vec::new(),
            origin: InputOrigin::LocalUser(nix::unistd::geteuid().as_raw()),
            steer: true,
            turn: Some(turn.physical_session_id),
            attended,
        };
        block_on(s.pool.enqueue(&guidance)).unwrap();
        assert!(block_on(s.pool.take_steer(&turn)).unwrap().is_some());
        s.propose(&turn, "1", s.a, key).unwrap();
        s.end(&turn, Outcome::Succeeded);
        block_on((s.pool).settle_proposals(turn.physical_session_id, vec![s.a])).unwrap()
    };
    assert!(guided("Five", true).ready.is_some());
    let waits = guided("Six", false);
    assert_eq!(waits.ready, None);

    // Approved, it still needs a Bot that works there.
    s.approve(waits.waiting[0]).unwrap();
    let unbind = BotChange::Projects {
        bind: vec![],
        unbind: vec![s.a],
    };
    s.change("unbind", bot, unbind).unwrap();
    assert!(why(s.run(waits.waiting[0], "late")).contains("no longer works"));

    // And nobody has to read more suggestions than a page holds.
    s.change("chosen", vague, BotChange::Choose(codex()))
        .unwrap();
    let turn = s.turn(vague, "many", true);
    for n in 0..20 {
        let n = n.to_string();
        s.propose(&turn, &n, s.a, &n).unwrap();
    }
    assert!(why(s.propose(&turn, "20", s.a, "20")).contains("too many"));
}

#[test]
fn a_stop_keeps_everything_from_starting_until_it_is_released() {
    let s = space();
    let bot = s.create(&draft("tester", &[s.a])).unwrap().id;
    let allow = |key: &str| {
        s.change(
            key,
            bot,
            BotChange::AllowDispatch {
                project_id: s.a,
                max_open: 3,
                days: 1,
            },
        )
    };
    let grant = allow("allow").unwrap().dispatch[0].id.clone();
    let sei = block_on(s.pool.bots(Some("sei"))).unwrap()[0].id;
    s.change("runs on", sei, BotChange::Choose(codex()))
        .unwrap();
    let stop = |key: &str| block_on(s.pool.stop(&StoreCaller::Host, key, StopScope::Space));
    let release = |key: &str, at: &str, ids: &[String]| {
        block_on((s.pool).release(&StoreCaller::Host, key, StopScope::Space, at, ids))
    };
    let state = || block_on(s.pool.stops()).unwrap()[0].turns.clone();
    let of = |turns: &[StoppedTurn]| -> Vec<_> {
        (turns.iter())
            .map(|t| (t.session_id, t.state.clone()))
            .collect()
    };

    let done = s.turn(bot, "done", true);
    s.end(&done, Outcome::Succeeded);
    std::thread::sleep(std::time::Duration::from_millis(5));
    let turn = s.turn(bot, "one", true);
    let stopped = stop("stop").unwrap();
    // Only what was at work, and nobody claims yet that it ended.
    assert_eq!(of(&stopped.turns), [(bot, "stopping".to_string())]);
    assert_eq!(stopped.turns[0].turn, turn.physical_session_id);
    assert_eq!(stopped.suspended[0].id, grant);
    // A second stop is the same one.
    assert_eq!(stop("again").unwrap().at, stopped.at);
    assert!(why(s.propose(&turn, "1", s.a, "More")).contains("emergency stop"));
    s.end(&turn, Outcome::Cancelled);
    assert_eq!(of(&state()), [(bot, "stopped".to_string())]);

    // Whatever would start is refused or waits, and nobody may start anything by itself.
    s.change("on", bot, BotChange::Resume).unwrap();
    let waits = s.say(bot, "waits", true).unwrap();
    block_on(s.pool.resume_queue(bot)).unwrap();
    assert!(block_on(s.pool.dispatch(waits)).unwrap().is_none());
    assert!(why(allow("more")).contains("emergency stop"));
    let restore = |key: &str| {
        let grant_id = grant.clone();
        s.change(key, bot, BotChange::Restore { grant_id })
    };
    assert!(why(restore("early")).contains("nothing is stopped"));
    let place = s.place();
    let exec = |key: &str| {
        block_on(s.pool.delegate_session(
            &StoreCaller::Host,
            &SessionDelegation {
                idempotency_key: key.into(),
                workspace_id: place,
                title: "t".into(),
                provider: "codex".into(),
                model: None,
                prompt: "go".into(),
                verify: None,
            },
        ))
    };
    assert!(why(exec("exec")).contains("emergency stop"));
    // Somebody still has to say how things stand.
    let answer = s.turn(sei, "what happened", true);
    assert!(why(s.propose(&answer, "1", s.a, "Repair")).contains("emergency stop"));
    s.end(&answer, Outcome::Unknown);
    assert_eq!(state().len(), 1);

    // A page that shows another stop releases nothing.
    assert!(why(release("r0", "2020-01-01T00:00:00.000Z", &[])).contains("not the stop"));
    release("r1", &stopped.at, &[]).unwrap();
    release("r1", &stopped.at, &[]).unwrap();
    assert_eq!(block_on(s.pool.stops()).unwrap(), []);
    assert!(why(stop("stop")).contains("released since"));
    // What waited goes, and a permission only once somebody says so.
    assert!(block_on(s.pool.dispatch(waits)).unwrap().is_some());
    let held = |s: &Space| s.view(bot).dispatch[0].revoked_reason.clone();
    assert_eq!(held(&s).as_deref(), Some("suspended"));
    restore("late").unwrap();
    assert_eq!(held(&s), None);

    // Named in the release it holds at once. One that was withdrawn meanwhile never does.
    let second = stop("second").unwrap();
    assert_ne!(second.at, stopped.at);
    release("r2", &second.at, std::slice::from_ref(&grant)).unwrap();
    assert_eq!(held(&s), None);
    let third = stop("third").unwrap();
    s.change("ask", bot, BotChange::ProposeFirst { project_id: s.a })
        .unwrap();
    assert!(why(release("r3", &third.at, std::slice::from_ref(&grant))).contains("withdrawn"));
    // Refused, it released nothing.
    assert_eq!(block_on(s.pool.stops()).unwrap()[0].at, third.at);
}

#[test]
fn a_stopped_goal_holds_its_own_work_only() {
    let s = space();
    let item = |key: &str, kind, goal_id| {
        block_on(s.pool.create_work_item(
            &StoreCaller::Host,
            &WorkItemDraft {
                idempotency_key: key.into(),
                kind,
                project_id: s.a,
                parent_id: None,
                goal_id,
                title: key.into(),
                objective: None,
                done_when: None,
                verify: None,
                depends_on: vec![],
                draft: false,
                from_task: None,
                budget: None,
                no_review: false,
                notify: false,
            },
        ))
        .unwrap()
    };
    let goal = item("goal", WorkItemKind::Goal, None);
    let (mine, next, other) = (
        item("mine", WorkItemKind::Task, Some(goal)),
        item("next", WorkItemKind::Task, Some(goal)),
        item("other", WorkItemKind::Task, None),
    );
    let action = "git:origin:push:refs/heads/x";
    let list = vec![action.to_string().try_into().unwrap()];
    block_on(s.pool.set_outbound(&StoreCaller::Host, s.a, list)).unwrap();
    let run = s.run(mine, "r1").unwrap();
    let effect = |id: &str, run: &RunStarted, task| EffectIntent {
        operation_id: id.into(),
        agent_id: run.session.session_id,
        task_id: Some(task),
        run_id: Some(run.run_id.clone()),
        action: action.into(),
        destination: "https://host/x".into(),
        payload: json!({}),
        grant_ref: "project".into(),
    };
    for id in ["held", "gone", "sent"] {
        block_on(s.pool.intend(&effect(id, &run, mine))).unwrap();
    }
    let claim = |id: &str| block_on(s.pool.claim_effect(id)).unwrap();
    assert!(matches!(claim("sent"), EffectClaim::Send(_)));

    let scope = StopScope::Goal(goal);
    let stopped = block_on(s.pool.stop(&StoreCaller::Host, "stop", scope)).unwrap();
    assert_eq!(stopped.turns[0].session_id, run.session.session_id);
    assert_eq!(stopped.suspended, []);
    assert!(matches!(claim("held"), EffectClaim::Taken(state) if state == "pending"));
    assert!(why(block_on(s.pool.intend(&effect("new", &run, mine)))).contains("emergency stop"));
    let gone = block_on(s.pool.withdraw_effect("gone", "lost")).unwrap();
    assert_eq!(gone.state, "withdrawn");
    // It was on its way already. Only the other side can say what became of it.
    let sent = block_on(s.pool.withdraw_effect("sent", "lost")).unwrap();
    assert_eq!(sent.state, "sending");
    assert!(why(s.run(next, "r2")).contains("emergency stop"));

    let free = s.run(other, "r3").unwrap();
    block_on(s.pool.intend(&effect("free", &free, other))).unwrap();
    assert!(matches!(claim("free"), EffectClaim::Send(_)));
    let now = block_on(s.pool.stops()).unwrap().remove(0);
    let states: Vec<_> = (now.outside.iter())
        .map(|e| (e.operation_id.as_str(), e.state.as_str()))
        .collect();
    let known = [
        ("held", "pending"),
        ("gone", "withdrawn"),
        ("sent", "sending"),
    ];
    assert_eq!(states, known);

    let end = |key, ids: &[String]| {
        block_on((s.pool).release(&StoreCaller::Host, key, scope, &stopped.at, ids))
    };
    assert!(why(end("r0", &["grt_x".into()])).contains("suspends no permission"));
    end("r1", &[]).unwrap();
    assert!(matches!(claim("held"), EffectClaim::Send(_)));
}

/// A Task that a Bot had run in a sandbox until somebody stopped it, and its Session.
fn led(s: &Space) -> (AgentId, WorkItemId, AgentId) {
    let bot = s.create(&draft("lead", &[s.a])).unwrap().id;
    let done = s.suggests(bot, "k", true, Some(s.a), &[(s.a, "Task")]);
    let task = done.ready.unwrap();
    let run = s.run_in(task, "first", s.sandbox()).unwrap();
    let session = run.session.session_id;
    s.ran(run, Outcome::Cancelled);
    (bot, task, session)
}

impl Space {
    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self._dir.path().join("space/sei.db")).unwrap()
    }

    fn take_over(&self, target: &str) -> Takeover {
        block_on(self.pool.hold_task(target)).unwrap()
    }

    fn give_back(&self, held: &Takeover) -> Answer<Takeover> {
        let target = held.session_id.to_string();
        block_on(self.pool.hand_back(&target, &held.held_ref))
    }

    /// The Bot is woken, and this is the turn it takes.
    fn woken(&self, bot: AgentId) -> DelegatedSession {
        assert_eq!(block_on(self.pool.wake_leads()).unwrap().len(), 1);
        let waits = block_on(self.pool.queue(bot)).unwrap();
        let turn = block_on(self.pool.dispatch(waits[0].queue_item_id));
        turn.unwrap().unwrap().0
    }

    fn says(&self, turn: &DelegatedSession, text: &str) {
        let id: EventId = format!("evt_{}", ulid::Ulid::generate()).parse().unwrap();
        let fact = NewEvent {
            id,
            channel: DiaryChannel::Cli,
            subagent_key: None,
            acts_for_role: TrustRole::Owner,
            turn_id: Some("v1".into()),
            causation_event_id: None,
            trace_id: None,
            physical_session_id: Some(turn.physical_session_id),
            raw_event_id: Some(format!("{id}#message")),
            actor_kind: ActorKind::Agent,
            is_state_block: false,
            content: serde_json::from_value(json!({
                "kind": "message.assistant",
                "payload_json": { "text": text, "content_blocks": [{ "type": "text", "text": text }],
                                  "producer": { "provider": null, "api": null, "model": null } },
            }))
            .unwrap(),
            occurred_at: jiff::Timestamp::now().to_string(),
        };
        let head = block_on(self.pool.stream_head(turn.session_id)).unwrap();
        block_on(
            self.pool
                .append_turn(turn.physical_session_id, head, vec![fact]),
        )
        .unwrap();
    }

    /// The person writes in the Task's Session, and it answers.
    fn talks(&self, session: AgentId, key: &str, answer: &str) {
        let turn = self.turn(session, key, true);
        self.says(&turn, answer);
        self.end(&turn, Outcome::Succeeded);
    }
}

#[test]
fn taking_over_is_not_looking_and_giving_back_makes_the_lead_read_first() {
    let s = space();
    let (bot, task, session) = led(&s);
    let of = session.to_string();
    // To write to the Session changes nobody's hold on the Task.
    s.talks(session, "just a word", "an aside");
    assert!(block_on(s.pool.takeover(&of)).unwrap().is_none());

    let held = s.take_over(&of);
    assert!(held.held);
    assert_eq!((held.work_item_id, held.lead), (task, Some(bot)));
    // Said by another screen, or by the Task's own ID: the same hold.
    assert_eq!(s.take_over(&task.to_string()).held_ref, held.held_ref);
    assert!(why(s.run(task, "while held")).contains("took"));
    // Other work goes on.
    let other = s.suggests(bot, "k2", true, Some(s.a), &[(s.a, "Other")]);
    s.runs(other.ready.unwrap(), "other", Outcome::Succeeded);
    // It outlives a restart.
    let pool = StorePool::open(&s._dir.path().join("space"));
    drop(pool);
    s.talks(session, "mine", "the person had me fix the parser");

    // Not while a turn runs, and not by a stale name.
    let turn = s.turn(session, "running", true);
    assert!(why(s.give_back(&held)).contains("still running"));
    s.says(&turn, "and the tests");
    s.end(&turn, Outcome::Succeeded);
    let stale = Takeover {
        held_ref: "hld_old".into(),
        ..held.clone()
    };
    assert_eq!(s.give_back(&stale).unwrap_err().code, ErrorCode::Conflict);
    assert!(!s.give_back(&held).unwrap().held);
    // Twice is once.
    assert!(!s.give_back(&held).unwrap().held);

    let turn = s.woken(bot);
    let id = turn.physical_session_id;
    assert!(block_on(s.pool.wake_leads()).unwrap().is_empty());
    assert!(why(block_on(s.pool.goes_on(id, task))).contains("sei_board"));
    let read = block_on(s.pool.woken_for(id)).unwrap();
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].work_item_id, task.to_string());
    let texts: Vec<_> = read[0].since.iter().map(|h| h.text.as_str()).collect();
    assert_eq!(
        texts,
        [
            "tidy up",
            "the person had me fix the parser",
            "tidy up",
            "and the tests"
        ]
    );
    block_on(s.pool.goes_on(id, task)).unwrap();
    assert!(why(block_on(s.pool.goes_on(id, other.ready.unwrap()))).contains("nobody just gave"));
    // It starts after the turn, once.
    assert!(block_on(s.pool.to_go_on()).unwrap().is_empty());
    s.says(&turn, "It goes on.");
    s.end(&turn, Outcome::Succeeded);
    let go = block_on(s.pool.to_go_on()).unwrap();
    assert_eq!(go.len(), 1);
    let run = s.run_in(task, "goes on", s.sandbox()).unwrap();
    block_on(s.pool.went_on(&go[0].duty_id, Some(&run.run_id))).unwrap();
    assert!(block_on(s.pool.to_go_on()).unwrap().is_empty());
    s.ran(run, Outcome::Succeeded);

    // An old name never ends a new hold.
    let again = s.take_over(&of);
    assert_ne!(again.held_ref, held.held_ref);
    assert_eq!(s.give_back(&held).unwrap_err().code, ErrorCode::Conflict);
    assert!(block_on(s.pool.takeover(&of)).unwrap().unwrap().held);
}

#[test]
fn a_task_given_back_waits_for_a_lead_that_may_work() {
    let s = space();
    let (bot, task, session) = led(&s);
    let of = session.to_string();
    let held = s.take_over(&of);
    s.talks(session, "one", "first change");
    s.change("pause", bot, BotChange::Pause).unwrap();
    s.give_back(&held).unwrap();
    assert!(block_on(s.pool.wake_leads()).unwrap().is_empty(), "paused");
    s.change("resume", bot, BotChange::Resume).unwrap();
    let stop = block_on(s.pool.wake_leads()).unwrap();
    assert_eq!(stop.len(), 1);

    // Taken over again before the lead looked: it reads of both, and once.
    let held = s.take_over(&of);
    let waits = block_on(s.pool.queue(bot)).unwrap();
    assert!(
        block_on(s.pool.dispatch(waits[0].queue_item_id))
            .unwrap()
            .is_none()
    );
    s.talks(session, "two", "second change");
    s.give_back(&held).unwrap();
    let turn = s.woken(bot);
    let id = turn.physical_session_id;
    let read = block_on(s.pool.woken_for(id)).unwrap();
    let texts: Vec<_> = read[0].since.iter().map(|h| h.text.as_str()).collect();
    assert_eq!(
        texts,
        ["tidy up", "first change", "tidy up", "second change"]
    );
    // A turn that failed starts nothing, whatever it said.
    block_on(s.pool.goes_on(id, task)).unwrap();
    s.end(&turn, Outcome::Failed);
    assert!(block_on(s.pool.to_go_on()).unwrap().is_empty());
}

#[test]
fn a_task_nobody_looks_after_is_only_mentioned() {
    let s = space();
    let (_, _, session) = led(&s);
    let held = s.take_over(&session.to_string());
    let mentioned = || s.cards().into_iter().find(|c| c.kind == "held");
    assert!(mentioned().is_none());
    let ago = |minutes: u32| {
        let sql = format!(
            "UPDATE work_items SET held_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','-{minutes} minutes') WHERE held_ref=?"
        );
        s.db().execute(&sql, [&held.held_ref]).unwrap();
    };
    ago(29);
    assert!(mentioned().is_none());
    ago(31);
    assert!(!mentioned().unwrap().needs_you);
    assert!(
        block_on(s.pool.takeover(&session.to_string()))
            .unwrap()
            .unwrap()
            .held
    );
    s.talks(session, "back", "here");
    assert!(mentioned().is_none());
}
