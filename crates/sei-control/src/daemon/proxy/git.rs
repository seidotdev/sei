//! Git over HTTPS, for the project's own repository only. A push is an action towards the outside
//! like any other: it is stored first and sent once, and whatever becomes unclear is looked up.
use super::{Current, Denied, PUSH, Shared, allowed, whole};
use crate::{
    daemon::guards,
    effects::{self, Remote},
};
use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, Limited};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Frame, Incoming},
    header,
};
use sei_plugin::hook::Act;
use sei_proxy::{Credential, Kind, Refused, git, through};
use sei_store::{EffectStore, ProjectStore};
use sei_types::{
    error::SeiError,
    store::{EffectFact, EffectView, Permit, Wish},
};
use serde_json::{Value, json};
use std::{
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tokio::sync::watch;

/// What the client says that it wants, and what the host says of a push.
const SMALL: usize = 4 * 1024 * 1024;
/// A list of branches and tags can be long.
const LIST: usize = 64 * 1024 * 1024;
/// How long a host may work on a push it has.
const WORKING: Duration = Duration::from_secs(10 * 60);
const LOOKING: Duration = Duration::from_secs(30);
/// When to look again for a push whose answer was lost.
const AGAIN: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(20),
];

pub(super) fn answer(said: impl Into<Bytes>) -> Response<through::Body> {
    let mut answer = Response::new(whole(said));
    let kind = header::HeaderValue::from_static("application/x-git-receive-pack-result");
    answer.headers_mut().insert(header::CONTENT_TYPE, kind);
    answer
}

pub(super) async fn pass(
    shared: &Arc<Shared>,
    current: &Current,
    credential: &Credential,
    lease: &str,
    rest: &str,
    request: Request<Incoming>,
) -> Result<Response<through::Body>, Denied> {
    let name = &credential.name;
    let (get, post) = (
        request.method() == Method::GET,
        request.method() == Method::POST,
    );
    let any = format!("git:{name}:");
    let fetch = format!("git:{name}:fetch");
    let asks = [
        (get, "/info/refs?service=git-upload-pack", &fetch),
        (post, "/git-upload-pack", &fetch),
        (get, "/info/refs?service=git-receive-pack", &any),
        (post, PUSH, &any),
    ];
    let found = asks.into_iter().find_map(|(method, end, what)| {
        Some((rest.strip_suffix(end).filter(|_| method)?, end, what))
    });
    let (repo, end, what) =
        found.ok_or_else(|| Denied::scope("only a fetch or a push can be made here"))?;
    let held = allowed(shared, lease, what).await?;
    let of = held
        .project
        .ok_or_else(|| Denied::scope("no project may do this"))?;
    let project = shared.store.project(of).await;
    let project = project.map_err(|_| Denied::scope("the project is not there any more"))?;
    let base = credential.url.as_str().trim_end_matches('/');
    let at = format!("{base}{repo}");
    let own = (project.canonical_key.strip_prefix("git:")).map(|key| key.split('#').next());
    if !super::plain_path(repo) || own != Some(Some(&*crate::project::normalize_remote(&at))) {
        return Err(Denied::scope(
            "a project can only use its own repository here",
        ));
    }
    *current.lock().unwrap() = Some((lease.to_owned(), what.clone()));
    if end == PUSH {
        return push(shared, credential, held, of, at, request.into_body()).await;
    }
    let url = format!("{at}{end}").parse();
    let url = url.map_err(|_| Denied::scope("the address is not valid"))?;
    let (mut head, body) = request.into_parts();
    let body = Limited::new(body, SMALL).collect().await;
    let body = body.map_err(|_| Denied::scope("the request is too large or broke off"))?;
    head.headers.remove(header::CONTENT_LENGTH);
    let secret = shared.proxy.secret(credential, &shared.ambient).await;
    let secret = secret.map_err(|e| Denied(StatusCode::BAD_GATEWAY, "UNAVAILABLE", e))?;
    // Asking for the credential can take a person's time.
    allowed(shared, lease, what).await?;
    let request = Request::from_parts(head, whole(body.to_bytes()));
    (shared.proxy)
        .send(credential, &url, &secret, request)
        .await
}

async fn push(
    shared: &Arc<Shared>,
    credential: &Credential,
    held: super::Held,
    project: sei_types::id::ProjectId,
    at: String,
    mut body: Incoming,
) -> Result<Response<through::Body>, Denied> {
    let mut start = BytesMut::new();
    let push = loop {
        // Git asks this way whether it may send a large one.
        if start[..] == *b"0000" {
            return Ok(answer(Bytes::new()));
        }
        if let Some(push) = git::push(&start).map_err(Denied::scope)? {
            break push;
        }
        match body.frame().await {
            Some(Ok(frame)) => start.extend(frame.into_data().unwrap_or_default()),
            _ => return Err(Denied::scope("the push broke off")),
        }
    };
    let failed = |e: SeiError| Denied(StatusCode::FORBIDDEN, "SCOPE_FORBIDDEN", e.message);
    let code = shared.store.code_of(held.session).await.map_err(failed)?;
    if !push.creates() && !goes_on(&code, &push.old, &push.new).await {
        return Err(Denied::scope(
            "the push would drop commits that the branch has now, or this checkout does not \
             know them; fetch and merge first",
        ));
    }
    let wish = Wish {
        project_id: project,
        agent_id: held.session,
        // The commit is how it is found again at the host.
        operation_id: format!("push:{}:{}", push.new, ulid::Ulid::generate()),
        action: format!("git:{}:push:{}", credential.name, push.name),
        destination: at,
        payload: json!({ "old": push.old, "new": push.new }),
        what: format!("Push commit {} to {}", &push.new[..12], push.name),
    };
    let what = json!({ "session_id": sei_types::id::SessionId::from(held.session), "to": wish.destination, "branch": push.name,
        "from": push.old, "commit": push.new });
    // First, so that nobody is asked to approve what comes to nothing. It holds for this push
    // only: the next one is asked about again.
    let id = wish.operation_id.clone();
    let agreed = guards::cleared(shared, project, Act::Push, &id, &what).await;
    let agreed = agreed.map_err(Denied::scope)?;
    let intent = match shared.store.permit(&wish).await.map_err(failed)? {
        Permit::Go(intent) => intent,
        Permit::No(why) => return Err(Denied::scope(why)),
        Permit::Ask(gate) => {
            let message = format!(
                "a person has to allow this push. Once `sei gate approve {gate}` was run, push \
                 the same commit again"
            );
            return Err(Denied(StatusCode::FORBIDDEN, "GATE_REQUIRED", message));
        }
    };
    drop(agreed);
    let (_cut, cut) = watch::channel(());
    let host = Host {
        shared: shared.clone(),
        push: Mutex::new(Some((push, start.freeze(), body))),
        answer: Mutex::default(),
        cut,
    };
    let outward = super::super::outward(shared).await;
    let outward = outward.ok_or_else(|| Denied::scope("Sei is leaving; push again"))?;
    // What becomes of it is stored even if whoever pushes is gone.
    let sending = tokio::spawn(async move {
        let _outward = outward;
        let mut done = effects::carry_out(&host.shared.store, &host, &intent).await?;
        if done.state == "pending" {
            // An emergency stop came in between, and what was to be pushed is kept nowhere.
            let why = "an emergency stop came before it was sent; push again after the release";
            let store = &host.shared.store;
            done = store.withdraw_effect(&done.operation_id, why).await?;
        }
        for wait in AGAIN {
            if done.state != "unknown" {
                break;
            }
            tokio::time::sleep(wait).await;
            let left = vec![done.clone()];
            let settled = effects::settle(&host.shared.store, &host, left).await?;
            done = settled.into_iter().next().unwrap_or(done);
        }
        guards::observed(&host.shared, project, Act::Push, &id, &what, &done.state).await;
        Ok((done, host.answer.lock().unwrap().take()))
    });
    let sent = sending.await;
    let (done, said) = sent
        .map_err(|_| Denied::scope("the push was not carried out"))?
        .map_err(failed)?;
    if let Some(said) = said {
        return Ok(answer(said));
    }
    let why = done.reason.unwrap_or_default();
    Err(Denied(
        StatusCode::BAD_GATEWAY,
        "UNAVAILABLE",
        match done.state.as_str() {
            "sent" => "the push arrived, but its answer was lost; fetch to see it".into(),
            "unknown" => format!("it is not known whether the push arrived: {why}"),
            _ => format!("the push was not made: {why}"),
        },
    ))
}

/// Whether `new` has everything that `old` has, by the commits in this checkout.
async fn goes_on(code: &Path, old: &str, new: &str) -> bool {
    let Ok(git) = sei_worker::process::git(code) else {
        return false;
    };
    let mut git = tokio::process::Command::from(git);
    // Whoever pushes could write files there that make one commit look like another.
    git.env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_GRAFT_FILE", "/dev/null");
    git.args([
        "-c",
        "core.commitGraph=false",
        "merge-base",
        "--is-ancestor",
    ]);
    git.args([old, new])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let done = tokio::time::timeout(LOOKING, git.output()).await;
    matches!(done, Ok(Ok(out)) if out.status.success())
}

/// A Git host, for one push or for looking up earlier ones.
struct Host {
    shared: Arc<Shared>,
    push: Mutex<Option<(git::Push, Bytes, Incoming)>>,
    answer: Mutex<Option<Bytes>>,
    /// Closed once whoever pushes is gone, or may not any more.
    cut: watch::Receiver<()>,
}

impl Host {
    fn credential(&self, effect: &EffectView) -> Option<(&Credential, String)> {
        let (name, to) = (effect.action.strip_prefix("git:")?).split_once(":push:")?;
        let credentials = &self.shared.proxy.credentials;
        let kept = credentials.iter().find(|c| {
            // Someone may have changed what the name stands for.
            c.kind == Kind::Git && c.name == name && effect.destination.starts_with(c.url.as_str())
        });
        Some((kept?, to.to_owned()))
    }

    async fn ask(
        &self,
        credential: &Credential,
        url: &str,
        request: Request<through::Body>,
        limit: usize,
    ) -> Result<(StatusCode, Bytes), Refused> {
        let url = url
            .parse()
            .map_err(|_| Refused::Address("it is not valid"))?;
        let proxy = &self.shared.proxy;
        let secret = proxy.secret(credential, &self.shared.ambient).await;
        let secret = secret.map_err(Refused::Unreached)?;
        let answer = through::send(&proxy.egress, &url, &secret, request).await?;
        let status = answer.status();
        if status == StatusCode::UNAUTHORIZED {
            proxy.secrets.lock().await.remove(&credential.name);
        }
        let (mut body, mut said) = (answer.into_body(), BytesMut::new());
        while let Some(part) = body.frame().await {
            let part = part.map_err(|e| Refused::Lost(e.to_string()))?;
            said.extend(part.into_data().unwrap_or_default());
            if said.len() > limit {
                return Err(Refused::Lost("the answer is too long".into()));
            }
        }
        Ok((status, said.freeze()))
    }
}

/// What the ledger calls a request of a plugin.
const REQUEST: &str = "request";
/// Some hosts answer only what calls itself Git.
const AGENT: &str = "git/2 (sei)";
const GONE: &str = "Sei ended before it was sent; push again";

impl Remote for Host {
    async fn send(&self, effect: &EffectView, _: &Value) -> EffectFact {
        let taken = self.push.lock().unwrap().take();
        let (Some((push, start, body)), Some((credential, _))) = (taken, self.credential(effect))
        else {
            return EffectFact::NeverArrived(GONE.into());
        };
        let body = Pushed {
            start: Some(start),
            rest: body,
        };
        let kind = "application/x-git-receive-pack-";
        let request = Request::post("/")
            .header(header::CONTENT_TYPE, format!("{kind}request"))
            .header(header::ACCEPT, format!("{kind}result"))
            .header(header::USER_AGENT, AGENT)
            .body(BodyExt::boxed(body));
        let Ok(request) = request else {
            return EffectFact::NeverArrived(GONE.into());
        };
        let to = format!("{}{PUSH}", effect.destination);
        let mut cut = self.cut.clone();
        let asking = tokio::time::timeout(WORKING, self.ask(credential, &to, request, SMALL));
        let asked = tokio::select! {
            asked = asking => asked,
            _ = cut.changed() => {
                return EffectFact::Unknown("it was cut off".into());
            }
        };
        match asked {
            Err(_) => EffectFact::Unknown("the host did not answer in time".into()),
            Ok(Err(Refused::Lost(why))) => EffectFact::Unknown(why),
            Ok(Err(Refused::Unreached(why))) => EffectFact::NeverArrived(why),
            Ok(Err(Refused::Address(why))) => EffectFact::NeverArrived(why.into()),
            Ok(Err(Refused::Elsewhere)) => EffectFact::NeverArrived(super::ELSEWHERE.into()),
            Ok(Ok((status, _))) if status.is_client_error() => {
                EffectFact::NeverArrived(format!("the host answered {status}"))
            }
            Ok(Ok((status, said))) => match push.report(&said).filter(|_| status.is_success()) {
                Some(result) => {
                    *self.answer.lock().unwrap() = Some(said);
                    match result {
                        Ok(()) => EffectFact::Arrived(push.new),
                        Err(why) => EffectFact::NeverArrived(why),
                    }
                }
                None => EffectFact::Unknown(format!("the host answered {status} without a result")),
            },
        }
    }

    /// Only that the branch is at this commit proves anything. Anywhere else, the push may have
    /// been overtaken, or be on its way still.
    async fn look_up(&self, effect: &EffectView) -> EffectFact {
        let commit = effect.operation_id.split(':').nth(1).unwrap_or_default();
        let Some((credential, name)) = self.credential(effect) else {
            return EffectFact::Unknown("config.toml has no credential to look it up with".into());
        };
        let url = format!("{}/info/refs?service=git-receive-pack", effect.destination);
        let mut request = Request::new(whole(""));
        let agent = header::HeaderValue::from_static(AGENT);
        request.headers_mut().insert(header::USER_AGENT, agent);
        let asking = self.ask(credential, &url, request, LIST);
        let why = match tokio::time::timeout(LOOKING, asking).await {
            Ok(Ok((StatusCode::OK, list))) => match git::at(&list, &name) {
                Ok(Some(at)) if at == commit => return EffectFact::Arrived(at),
                Ok(Some(at)) => format!("{name} is at {at} now"),
                Ok(None) => format!("{name} is not there"),
                Err(why) => why.into(),
            },
            Ok(Ok((status, _))) => format!("the host answered {status}"),
            Ok(Err(Refused::Address(why))) => why.into(),
            Ok(Err(Refused::Elsewhere)) => super::ELSEWHERE.into(),
            Ok(Err(Refused::Unreached(why) | Refused::Lost(why))) => why,
            Err(_) => "the host did not answer in time".into(),
        };
        EffectFact::Unknown(why)
    }
}

/// A push as it came: what was read of it to see what it is, then the rest.
struct Pushed {
    start: Option<Bytes>,
    rest: Incoming,
}

impl hyper::body::Body for Pushed {
    type Data = Bytes;
    type Error = through::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, through::Error>>> {
        if let Some(start) = self.start.take() {
            return Poll::Ready(Some(Ok(Frame::data(start))));
        }
        (Pin::new(&mut self.rest).poll_frame(cx)).map_err(through::Error::from)
    }
}

fn looking(shared: &Arc<Shared>) -> Host {
    Host {
        shared: shared.clone(),
        push: Mutex::default(),
        answer: Mutex::default(),
        cut: watch::channel(()).1,
    }
}

pub(super) async fn look_up_left(shared: &Arc<Shared>) {
    let left = match shared.store.unsettled_effects().await {
        Ok(left) if left.is_empty() => return,
        Ok(left) => left,
        Err(e) => return crate::log!("sei: earlier pushes were not looked up: {}", e.message),
    };
    let (requests, left): (Vec<_>, Vec<_>) =
        (left.into_iter()).partition(|effect| effect.action == REQUEST);
    let requests = requests.into_iter().map(|effect| effect.operation_id);
    super::super::requests::look_up_left(shared, requests.collect());
    let host = looking(shared);
    let shared = shared.clone();
    tokio::spawn(async move {
        let Some(_outward) = super::super::outward(&shared).await else {
            return;
        };
        if let Err(e) = effects::settle(&host.shared.store, &host, left).await {
            crate::log!("sei: earlier pushes were not looked up: {}", e.message);
        }
    });
}

/// What a person knows of a push that the host cannot tell. What the host can tell goes first.
pub(crate) async fn settle(
    shared: &Arc<Shared>,
    id: &str,
    arrived: bool,
) -> Result<EffectView, SeiError> {
    let refused = |why: &str| super::error(sei_types::error::ErrorCode::Conflict, why);
    let open = shared.store.open_effects().await?;
    let effect = (open.into_iter().find(|e| e.operation_id == id))
        .ok_or_else(|| refused("no such action is unsettled"))?;
    if effect.state != "unknown" {
        return Err(refused("it is still under way"));
    }
    if effect.action == REQUEST {
        let became = super::super::requests::settle(shared, id, arrived).await?;
        let state = match became.state {
            sei_plugin::request::State::Done => "sent",
            _ => "failed",
        };
        return Ok(EffectView {
            state: state.into(),
            reason: became.why,
            ..effect
        });
    }
    let done = effects::settle(&shared.store, &looking(shared), vec![effect]).await?;
    match done.into_iter().next() {
        Some(done) if done.state != "unknown" => Ok(done),
        _ => {
            let said = "a person said so".to_owned();
            let fact = match arrived {
                true => EffectFact::Arrived(said),
                false => EffectFact::NeverArrived(said),
            };
            shared.store.settle_effect(id, fact).await
        }
    }
}
