//! The Worker's side of its link to the daemon: claim one activity, run it, report the outcome.
//! The link is the Worker's own stdin and stdout, which the daemon serves as `WorkerOnly`.
//!
//! A daemon may go without ending the work, because it crashed or a new version takes over. The
//! turn then goes on, and for a limited time the next daemon can connect to the Worker's socket.
//! A request nobody answered is sent again, unchanged; nothing the harness did is.
use crate::{
    harness::{self, Engine, NotSent, Out, Pending, Runtime, TurnEnd, TurnOutcome},
    policy::Policy,
    process::clean_env,
    stream::Redactor,
    verify::{Status, Verification},
};
use sei_link::frame;
use sei_os::net::{UnixListener, UnixStream};
use sei_types::{
    envelope::{Envelope, Reply},
    error::{ErrorCode, SeiError},
    store::Handover,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{Notify, mpsc, watch},
};

/// Where this Session's stream ends now; each committed batch moves `expected_end_seq`.
#[derive(Debug, Clone, Copy, serde::Deserialize, serde::Serialize)]
struct Head {
    segment_id: i64,
    path_version: i64,
    expected_end_seq: i64,
}

/// One activity: a turn in `cwd`.
#[derive(Debug, serde::Deserialize)]
struct Activity {
    #[serde(default)]
    engine: Engine,
    #[serde(default)]
    launch: Option<harness::Launch>,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    last_turn_id: Option<String>,
    #[serde(default)]
    returning_to: Option<String>,
    #[serde(default)]
    rollover: Option<bool>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    cwd: PathBuf,
    /// See [`harness::TurnSpec::also`].
    #[serde(default)]
    also: Vec<PathBuf>,
    /// See [`harness::TurnSpec::delegates`].
    #[serde(default)]
    delegates: bool,
    /// See [`harness::TurnSpec::reads`].
    #[serde(default)]
    reads: bool,
    /// See [`harness::TurnSpec::aside`].
    #[serde(default)]
    aside: bool,
    /// What the user's editor lends for this turn.
    #[serde(default)]
    lent: Vec<crate::lent::Server>,
    prompt: String,
    #[serde(default)]
    attached: Vec<harness::Attached>,
    #[serde(default)]
    resume_native_session_id: Option<String>,
    /// Extra variables the Owner allowed this harness to see, by name.
    #[serde(default)]
    pass_env: Vec<String>,
    run_marker: String,
    #[serde(default)]
    limits: harness::TurnLimits,
    /// See [`harness::TurnSpec::allow`].
    #[serde(default)]
    allow: Vec<String>,
    /// The vendor's CLI, which the daemon checked when it accepted the turn.
    program: PathBuf,
    head: Head,
    #[serde(default)]
    capture: sei_types::event::CapturePolicy,
    /// The acceptance check frozen before the first turn, run after this one completes.
    #[serde(default)]
    verify: Option<crate::verify::Check>,
}

/// The daemon's event that asks a Worker to end now. A link that ends without it may be joined
/// by the next daemon.
pub const LEAVE: &str = "worker.leave";
/// Its event that asks for the running turn to be cancelled, and reported.
pub const CANCEL: &str = "turn.cancel";
/// Its event with what a tool of the project answered.
pub const TOOL_ANSWER: &str = "tool.answer";
/// Its event that the tools lent for a turn, which it names, are taken back.
pub const TOOLS_END: &str = "tools.end";
/// How long a turn goes on without a daemon.
pub const WINDOW: Duration = Duration::from_secs(60);

/// Largest blob chunk per frame, well inside the link's frame limit.
const BLOB_CHUNK: usize = 1024 * 1024;

/// How the next daemon reaches this Worker, and for how long it may.
pub struct Rejoin {
    listener: UnixListener,
    window: Duration,
}

impl Rejoin {
    pub fn bind(path: &Path, window: Duration) -> io::Result<Self> {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        Ok(Self {
            listener: UnixListener::bind(path)?,
            window,
        })
    }

    async fn next(&self) -> Option<UnixStream> {
        tokio::time::timeout(self.window, async {
            loop {
                match sei_link::uds::accept(&self.listener).await {
                    Ok(Some(stream)) => break stream,
                    Ok(None) => {}
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        })
        .await
        .ok()
    }
}

/// Who waits for the answer of a project's tool. All of them are told when the daemon goes: nobody
/// else knows what became of it, and asking again could do it twice.
type Asked = Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<Result<String, String>>>>>;

const LOST: &str = "Sei was restarted meanwhile, so nobody knows whether the tool did this. Find \
    out before you ask for it again";

fn lose(asked: &Asked) {
    for (_, answer) in asked.lock().unwrap().drain() {
        let _ = answer.send(Err(LOST.into()));
    }
}

type Reader = Box<dyn AsyncRead + Unpin + Send>;
type Writer = Box<dyn AsyncWrite + Unpin + Send>;

enum Up {
    Frame(Envelope),
    /// The daemon is gone. The next one may still come.
    Down,
    Joined(Writer),
}

/// What a daemon that joins must know at once.
#[derive(Default)]
struct Known {
    /// The last turn this Worker was given.
    turn: String,
    /// What goes on without a turn, and facts about it that a daemon may not have stored yet.
    pending: Vec<Pending>,
    late: Vec<Value>,
    /// The last of each report that a later one replaces.
    last: serde_json::Map<String, Value>,
}

impl Known {
    fn tell(&self, facts: &[Value]) -> Envelope {
        Envelope::Event {
            sub_id: String::new(),
            topic: "worker.background".into(),
            position: sei_types::envelope::Position::Live {
                ephemeral: sei_types::envelope::Flag,
            },
            data: json!({ "turn": self.turn, "pending": self.pending, "facts": facts,
                "last": self.last }),
        }
    }
}

/// Requests to the daemon, one at a time, in order; replies come from the reader task.
struct Link {
    writer: Writer,
    replies: mpsc::UnboundedReceiver<Up>,
    next: u64,
    /// How often another daemon took the link over.
    joins: u64,
    known: Arc<Mutex<Known>>,
    asked: Asked,
}

impl Link {
    async fn send(&mut self, method: &str, params: Value) -> io::Result<String> {
        self.next += 1;
        let id = self.next.to_string();
        let request = Envelope::Request {
            id: id.clone(),
            method: method.into(),
            idempotency_key: None,
            traceparent: None,
            params,
        };
        frame::write(&mut self.writer, &request).await?;
        Ok(id)
    }

    /// Say what work goes on without a turn, with facts about work that ended. An event,
    /// so it can cross with the reply to a waiting claim.
    async fn background(&mut self, pending: Vec<Pending>, facts: Vec<Value>) {
        let event = {
            let mut known = self.known.lock().unwrap();
            known.pending = pending;
            known.late.extend(facts.iter().cloned());
            known.tell(&facts)
        };
        // If the daemon is gone, the next one is told when it joins.
        let _ = frame::write(&mut self.writer, &event).await;
    }

    async fn join(&mut self, writer: Writer) {
        self.writer = writer;
        self.joins += 1;
        // Some of it may have been said to the last daemon after this one was greeted. A fact
        // that was stored before is recognized by its ID.
        let event = {
            let known = self.known.lock().unwrap();
            known.tell(&known.late)
        };
        let _ = frame::write(&mut self.writer, &event).await;
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, Option<SeiError>> {
        self.ask(method, params, true).await
    }

    /// `again` for what the next daemon can be asked as well if this one goes before it answers.
    async fn ask(
        &mut self,
        method: &str,
        params: Value,
        again: bool,
    ) -> Result<Value, Option<SeiError>> {
        if matches!(method, "worker.process" | "worker.check" | "worker.running") {
            let mut known = self.known.lock().unwrap();
            known.last.insert(method.into(), params.clone());
        }
        let mut id = self.send(method, params.clone()).await.ok();
        loop {
            match self.replies.recv().await {
                Some(Up::Frame(Envelope::Response { id: got, reply }))
                    if Some(&got) == id.as_ref() =>
                {
                    return match reply {
                        Reply::Success { result, .. } => Ok(result),
                        Reply::Failure { error, .. } => Err(Some(error)),
                    };
                }
                Some(Up::Down) => {}
                Some(Up::Joined(writer)) => {
                    self.join(writer).await;
                    if !again {
                        return Err(Some(SeiError {
                            code: ErrorCode::Conflict,
                            message: LOST.into(),
                            retryable: false,
                            details: None,
                        }));
                    }
                    id = self.send(method, params.clone()).await.ok();
                }
                // No daemon came in time, or a frame the daemon never sends unasked.
                _ => return Err(None),
            }
        }
    }
}

/// Each path `git status` lists, with a hash of its content (`None` when it is not a file).
fn snapshot(cwd: &std::path::Path) -> io::Result<BTreeMap<String, Option<[u8; 32]>>> {
    crate::loss::uncommitted(cwd)?
        .into_iter()
        .map(|path| {
            // What a link leads to is not in the workspace, and could be endless.
            let file = cwd.join(&path);
            let read = std::fs::symlink_metadata(&file).and_then(|meta| {
                let mut hash = Sha256::new();
                if meta.is_symlink() {
                    hash.update(std::fs::read_link(&file)?.as_os_str().as_encoded_bytes());
                } else if meta.is_file() {
                    io::copy(&mut std::fs::File::open(&file)?, &mut hash)?;
                }
                Ok(hash.finalize().into())
            });
            let hash = match read {
                Ok(hash) => Some(hash),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::IsADirectory
                    ) =>
                {
                    None
                }
                Err(e) => return Err(e),
            };
            Ok((path, hash))
        })
        .collect()
}

/// Paths that appeared, disappeared, or changed content between two snapshots.
fn changed(
    before: &BTreeMap<String, Option<[u8; 32]>>,
    after: &BTreeMap<String, Option<[u8; 32]>>,
) -> Vec<String> {
    let mut paths: Vec<String> = before
        .keys()
        .chain(after.keys())
        .filter(|p| before.get(*p) != after.get(*p))
        .cloned()
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// Serve activities until the daemon ends the link and no other one joins, `stop` resolves, a
/// turn does not complete, or the daemon refuses a batch because this Worker no longer holds the
/// write. Between turns the vendor process stays loaded. A running turn is cancelled first.
pub async fn serve<R, W>(
    reader: R,
    writer: W,
    rejoin: Option<Rejoin>,
    stop: impl Future<Output = ()>,
) -> io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (up, replies) = mpsc::unbounded_channel();
    let (cancel, _) = watch::channel(false);
    let link_closed = cancel.clone();
    let steer = Arc::<Notify>::default();
    let kick = steer.clone();
    let known = Arc::<Mutex<Known>>::default();
    let greeting = known.clone();
    // The last turn whose lent tools are over.
    let (over, _) = watch::channel(String::new());
    let ending = over.clone();
    let asked = Asked::default();
    let answered = asked.clone();
    let reading = tokio::spawn(async move {
        let mut reader: Reader = Box::new(reader);
        let mut given = String::new();
        'linked: loop {
            while let Ok(Some(frame)) = frame::read(&mut reader).await {
                let sent = match frame {
                    // It wants this Worker to end, so there is nothing to wait for.
                    Envelope::Event { topic, .. } if topic == LEAVE => break 'linked,
                    Envelope::Event { topic, .. } if topic == CANCEL => {
                        link_closed.send_replace(true);
                        Ok(())
                    }
                    Envelope::Event { topic, data, .. } if topic == TOOLS_END => {
                        ending.send_replace(data.as_str().unwrap_or_default().to_owned());
                        Ok(())
                    }
                    Envelope::Event { topic, data, .. } if topic == TOOL_ANSWER => {
                        let call = data["call"].as_str().unwrap_or_default();
                        if let Some(answer) = answered.lock().unwrap().remove(call) {
                            let said = |key: &str| data[key].as_str().map(str::to_owned);
                            let failed = said("err").unwrap_or_default();
                            let _ = answer.send(said("ok").ok_or(failed));
                        }
                        Ok(())
                    }
                    // The only other event: guidance may be waiting for the running turn.
                    Envelope::Event { .. } => {
                        kick.notify_one();
                        Ok(())
                    }
                    frame => {
                        if let Envelope::Response {
                            reply: Reply::Success { result, .. },
                            ..
                        } = &frame
                            && let Some(turn) = result["run_marker"].as_str()
                        {
                            given = turn.to_owned();
                        }
                        up.send(Up::Frame(frame))
                    }
                };
                if sent.is_err() {
                    break 'linked;
                }
            }
            // Nobody can say any more that the editor still lends them.
            ending.send_replace(given.clone());
            lose(&answered);
            let Some(rejoin) = &rejoin else { break };
            if up.send(Up::Down).is_err() {
                break;
            }
            let Some(stream) = rejoin.next().await else {
                break;
            };
            let (read, mut write) = stream.into_split();
            reader = Box::new(read);
            // From here, because the turn may have nothing to say for a long time.
            let greeting = {
                let known = greeting.lock().unwrap();
                known.tell(&known.late)
            };
            let _ = frame::write(&mut write, &greeting).await;
            if up.send(Up::Joined(Box::new(write))).is_err() {
                break;
            }
            // The last daemon may have gone before it passed this on.
            kick.notify_one();
        }
        // Nobody is left to work for: cancel the turn even when no request waits for a reply.
        link_closed.send_replace(true);
    });
    let mut link = Link {
        writer: Box::new(writer),
        replies,
        next: 0,
        joins: 0,
        known,
        asked,
    };
    let proxy = crate::proxy::Local::open().await?;
    let working = async {
        let mut runtime = None;
        let mut served = false;
        let end = loop {
            match claim(&mut link, &mut runtime, &cancel).await {
                Ok(Some(activity)) => {
                    served = true;
                    if let Err(e) = work(
                        &mut link,
                        &mut runtime,
                        &cancel,
                        &steer,
                        &over,
                        &proxy,
                        activity,
                    )
                    .await
                    {
                        break Err(e);
                    }
                    if runtime.is_none() {
                        break Ok(());
                    }
                }
                Ok(None) if served => break Ok(()),
                Ok(None) => break Err(io::Error::other("the daemon closed the link")),
                Err(e) => break Err(e),
            }
        };
        if let Some(runtime) = runtime {
            let lost = runtime.stop().await;
            link.background(Vec::new(), lost).await;
        }
        end
    };
    tokio::pin!(working);
    let end = tokio::select! {
        end = &mut working => end,
        () = stop => {
            cancel.send_replace(true);
            working.await
        }
    };
    reading.abort();
    end
}

/// Wait for the next activity, reporting meanwhile how the runtime's background work goes on.
/// `None` when there will be none.
async fn claim(
    link: &mut Link,
    runtime: &mut Option<Runtime>,
    cancel: &watch::Sender<bool>,
) -> io::Result<Option<Activity>> {
    let mut cancelled = cancel.subscribe();
    let mut id = link.send("worker.claim", json!({})).await.ok();
    loop {
        let changed = async {
            match runtime.as_mut() {
                Some(loaded) => (loaded.idle().await, loaded.pending()),
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            // A turn that came together with its cancel is taken, and reported as cancelled.
            biased;
            reply = link.replies.recv() => return match reply {
                Some(Up::Frame(Envelope::Response { id: got, reply: Reply::Success { result, .. } }))
                    if Some(&got) == id.as_ref() =>
                {
                    serde_json::from_value(result).map(Some).map_err(io::Error::other)
                }
                Some(Up::Frame(Envelope::Response { reply: Reply::Failure { error, .. }, .. })) => {
                    Err(io::Error::other(error.message))
                }
                // Only work that still runs is worth waiting for another daemon.
                Some(Up::Down) if !link.known.lock().unwrap().pending.is_empty() => continue,
                Some(Up::Joined(writer)) => {
                    link.join(writer).await;
                    id = link.send("worker.claim", json!({})).await.ok();
                    continue;
                }
                _ => Ok(None),
            },
            _ = cancelled.wait_for(|c| *c) => return Ok(None),
            (facts, pending) = changed => {
                // The vendor left by itself: nothing to keep, and the next turn needs a new one.
                let Some(facts) = facts else { return Ok(None) };
                link.background(pending, facts).await;
            }
        }
    }
}

/// Run one activity and report it.
async fn work(
    link: &mut Link,
    runtime: &mut Option<Runtime>,
    cancel: &watch::Sender<bool>,
    steer: &Arc<Notify>,
    over: &watch::Sender<String>,
    proxy: &Option<Arc<crate::proxy::Local>>,
    activity: Activity,
) -> io::Result<()> {
    let cancelled = async || {
        let _ = cancel.subscribe().wait_for(|c| *c).await;
    };
    {
        let mut known = link.known.lock().unwrap();
        known.turn.clone_from(&activity.run_marker);
        known.last.retain(|method, _| method == "worker.process");
    }
    let delegates = activity.delegates;
    let before = (!delegates).then(|| snapshot(&activity.cwd));
    let cwd = activity.cwd.clone();
    // The values of the approved variables are the secrets this turn must never show.
    let redactor = Redactor::new(
        activity
            .pass_env
            .iter()
            .filter_map(|n| std::env::var(n).ok())
            .chain(activity.lent.iter().flat_map(|s| s.env.values().cloned())),
    );
    let lent = crate::lent::Lent::new(activity.lent, activity.run_marker.clone(), redactor.clone());
    let (out, mut outs) = mpsc::channel(64);
    let spec = harness::TurnSpec {
        engine: activity.engine,
        launch: activity.launch,
        instructions: activity.instructions,
        last_turn_id: activity.last_turn_id,
        returning_to: activity.returning_to,
        rollover: activity.rollover,
        model: activity.model,
        effort: activity.effort,
        program: activity.program.clone(),
        env: clean_env(
            std::env::vars_os(),
            &activity.pass_env,
            &activity.run_marker,
        ),
        cwd: activity.cwd,
        also: activity.also,
        delegates,
        reads: activity.reads,
        aside: activity.aside,
        prompt: activity.prompt,
        attached: activity.attached,
        resume_native_session_id: activity.resume_native_session_id,
        // Nobody answers approvals over this link yet: anything not granted fails closed.
        policy: Policy::default(),
        limits: activity.limits,
        allow: activity.allow,
        capture: activity.capture,
        redactor: redactor.clone(),
        proxy: proxy.clone(),
        out,
        steer: steer.clone(),
    };
    let turn = harness::run_turn(runtime, spec, cancelled());
    // Send everything the turn reports, in order, until the turn drops its sender.
    let report_link = async {
        let mut head = activity.head;
        let mut fenced = None;
        // Uploads that no stored fact cites yet; a daemon that joins knows nothing of them.
        let mut uploads: Vec<(String, String)> = Vec::new();
        while let Some(item) = outs.recv().await {
            // The host writes a handover, and what became of it, on the same stream.
            let mut handover = |given: Value, answer: tokio::sync::oneshot::Sender<Handover>| {
                if let Ok(given) = serde_json::from_value::<Handover>(given) {
                    head.expected_end_seq = given.expected_end_seq;
                    let _ = answer.send(given);
                }
            };
            let sent = match item {
                Out::Opened(opened, answer) => link
                    .call("worker.opened", json!(opened))
                    .await
                    .map(|given| handover(given, answer)),
                Out::HandedOver { state, native_session, answer } => link
                    .call("worker.handed_over", json!({ "state": state, "native_session_id": native_session }))
                    .await
                    .map(|given| handover(given, answer)),
                // It can take long, and nothing else waits for it.
                Out::Diary { tool, params, answer } if tool == crate::lent::TOOL => {
                    let lent = lent.clone();
                    tokio::spawn(async move {
                        let _ = answer.send(lent.call(params).await);
                    });
                    Ok(())
                }
                Out::Diary { tool, params, answer } if tool == harness::SHARED => {
                    let call = uuid::Uuid::new_v4().to_string();
                    {
                        let mut asked = link.asked.lock().unwrap();
                        asked.retain(|_, answer| !answer.is_closed());
                        asked.insert(call.clone(), answer);
                    }
                    let sent = link
                        .ask("worker.tool", json!({ "call": call, "params": params }), false)
                        .await;
                    let refused = match &sent {
                        Ok(_) => None,
                        Err(Some(e)) => Some(e.message.clone()),
                        Err(None) => Some("the daemon is gone".into()),
                    };
                    if let Some(why) = refused
                        && let Some(answer) = link.asked.lock().unwrap().remove(&call)
                    {
                        let _ = answer.send(Err(why));
                    }
                    match sent {
                        Err(None) => Err(None),
                        _ => Ok(()),
                    }
                }
                // Refused or not, the turn goes on.
                Out::Diary { tool, params, answer } => {
                    let read = link
                        .call("worker.diary", json!({ "tool": tool, "params": params }))
                        .await;
                    let (told, sent) = match read {
                        Ok(found) => (Ok(found.to_string()), Ok(())),
                        Err(Some(e)) => (Err(format!("{}: {}", json!(e.code).as_str().unwrap_or_default(), e.message)), Ok(())),
                        Err(None) => (Err("the daemon is gone".into()), Err(None)),
                    };
                    let _ = answer.send(told);
                    sent
                }
                Out::Process(pid) => link.call("worker.process", json!({ "pid": pid })).await.map(drop),
                _ if fenced.is_some() => continue,
                Out::Delta(d) => link
                    .call("worker.delta", json!({ "block": d.block, "revision": d.revision, "offset": d.offset, "text": d.text }))
                    .await
                    .map(drop),
                Out::Blob { sha256, text } => {
                    let sent = upload(link, &sha256, &text).await;
                    uploads.push((sha256, text));
                    sent
                }
                Out::Facts(facts) => {
                    let batch = json!({ "head": head, "facts": facts });
                    let sent = loop {
                        let joins = link.joins;
                        let mut sent = link.call("worker.events", batch.clone()).await;
                        if !matches!(sent, Err(Some(_))) || link.joins == joins || uploads.is_empty() {
                            break sent;
                        }
                        for (sha256, text) in &uploads {
                            if let Err(e) = upload(link, sha256, text).await {
                                sent = Err(e);
                            }
                        }
                        if matches!(sent, Err(None)) {
                            break sent;
                        }
                    };
                    if let Ok(kept) = &sent {
                        let end = head.expected_end_seq + facts.len() as i64;
                        head.expected_end_seq = kept["expected_end_seq"].as_i64().unwrap_or(end);
                        uploads.clear();
                    }
                    sent.map(drop)
                }
                Out::Running(tools) => link
                    .call("worker.running", json!({ "tools": tools }))
                    .await
                    .map(drop),
                // The host puts the guidance, and later what became of it, on the same stream.
                Out::Claim(give) => link.call("worker.steer", json!({})).await.map(|taken| {
                    if let Some(end) = taken["expected_end_seq"].as_i64() {
                        head.expected_end_seq = end;
                    }
                    let _ = give.send(serde_json::from_value(taken).ok());
                }),
                Out::Steered { item, state, reason } => link
                    .call("worker.steered", json!({ "queue_item_id": item, "state": state, "reason": reason }))
                    .await
                    .map(|noted| {
                        if let Some(end) = noted["expected_end_seq"].as_i64() {
                            head.expected_end_seq = end;
                        }
                    }),
            };
            if let Err(refused) = sent {
                // Fail-stop: a closed link or a refused batch ends the turn; nothing more is sent.
                fenced = Some(refused.map_or("the daemon closed the link".into(), |e| e.message));
                cancel.send_replace(true);
            }
        }
        fenced
    };
    let taken_back = async {
        let mut over = over.subscribe();
        let _ = over.wait_for(|turn| *turn == activity.run_marker).await;
        lent.close().await;
        std::future::pending().await
    };
    let (outcome, fenced) = tokio::select! {
        done = async { tokio::join!(turn, report_link) } => done,
        never = taken_back => never,
    };
    lent.close().await;
    let mut outcome = outcome.unwrap_or_else(|e| TurnOutcome {
        not_sent: Some(NotSent::NotStarted),
        ..TurnOutcome::failed(e.to_string())
    });
    if let Some(reason) = fenced {
        outcome.end = TurnEnd::Failed { reason };
        if let Some(runtime) = runtime.take() {
            runtime.stop().await;
        }
    }
    match before.map(|before| (before, snapshot(&cwd))) {
        None => {}
        Some((Ok(before), Ok(after))) => {
            outcome.workspace_changes = Some(changed(&before, &after));
        }
        Some((Err(e), _) | (_, Err(e))) => outcome.workspace_check_error = Some(e.to_string()),
    }
    let verification = match &activity.verify {
        None => None,
        Some(check) => Some(match &outcome.end {
            // It could still change what the check would judge.
            TurnEnd::Completed if !outcome.pending.is_empty() => Verification::not_run(
                Status::Unverified,
                "work the turn started is still running, so the check was not run",
            ),
            TurnEnd::Completed => {
                // The approved variables are for the harness; the check gets none of them.
                let env = clean_env(std::env::vars_os(), &[], &activity.run_marker);
                verify(link, check, &cwd, &env, &redactor, &outcome, cancelled()).await
            }
            TurnEnd::Cancelled => Verification::not_run(
                Status::Cancelled,
                "the turn was cancelled before the check ran",
            ),
            _ => Verification::not_run(
                Status::Unverified,
                "the turn did not complete, so the check was not run",
            ),
        }),
    };
    if let Some(runtime) = runtime.as_ref() {
        // Before the report: the daemon must know what is still running when the turn ends.
        link.background(runtime.pending(), Vec::new()).await;
    }
    let report = json!({ "outcome": outcome, "verification": verification,
        "stays": runtime.is_some() });
    // The link may already be gone after a cancel; the daemon then settles the turn itself.
    if link.call("worker.report", report).await.is_ok() {
        // It answers once the turn's end is stored, and these with it.
        link.known.lock().unwrap().late.clear();
    }
    Ok(())
}

async fn verify(
    link: &mut Link,
    check: &crate::verify::Check,
    cwd: &std::path::Path,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
    redactor: &std::sync::Arc<Redactor>,
    outcome: &TurnOutcome,
    cancel: impl Future<Output = ()>,
) -> Verification {
    // The daemon captures the code as it is now; that revision is what is judged.
    let captured = link
        .call("worker.candidate", json!({ "turn_id": outcome.turn_id }))
        .await;
    if let Err(e) = captured {
        return Verification::not_run(
            Status::Unverified,
            e.map_or("the daemon closed the link".into(), |e| {
                format!("the candidate was not captured: {}", e.message)
            }),
        );
    }
    let started = async |pid: u32| {
        let _ = link.call("worker.check", json!({ "pid": pid })).await;
    };
    crate::verify::run(check, cwd, env, redactor, started, cancel).await
}

/// Send a blob. A daemon that joined halfway has only some of its chunks and refuses it, so it
/// then gets the whole one.
async fn upload(link: &mut Link, sha256: &str, text: &str) -> Result<(), Option<SeiError>> {
    loop {
        let joins = link.joins;
        let sent = chunks(link, sha256, text).await;
        if !matches!(sent, Err(Some(_))) || link.joins == joins {
            return sent;
        }
    }
}

/// Send a blob in chunks that fit a frame, cut at character boundaries.
async fn chunks(link: &mut Link, sha256: &str, text: &str) -> Result<(), Option<SeiError>> {
    let mut rest = text;
    loop {
        let mut cut = rest.len().min(BLOB_CHUNK);
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        let (chunk, tail) = rest.split_at(cut);
        link.call(
            "worker.blob",
            json!({ "sha256": sha256, "text": chunk, "done": tail.is_empty() }),
        )
        .await?;
        if tail.is_empty() {
            return Ok(());
        }
        rest = tail;
    }
}
