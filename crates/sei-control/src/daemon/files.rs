//! Files that a client gets or gives over plain HTTP, piece by piece and from where it stopped.
//! What names one also lets only its caller at it, only for one thing and only for a while. Each
//! use of it checks again what that caller may do.
use super::*;
use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header};
use sei_store::AttachmentStore;
use sei_types::store::WorkspaceView;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::Instant,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

/// How long one can be used without asking for it again.
const LIFE: Duration = Duration::from_secs(600);
/// How many there are at once: ones to read of each caller, which cost nothing, so the oldest makes
/// room, and ones that come in of all of them, which are held in memory.
const READING: usize = 256;
const COMING: usize = 8;
/// One request of a file that comes in.
const PIECE: usize = 4 << 20;
/// How much is sent before it is asked again whether that is still allowed.
const TRUST: usize = 256 << 10;

type Answer = Response<interaction::Body>;

struct File {
    caller: Caller,
    until: Instant,
    byte_length: u64,
    sha256: String,
    what: What,
}

enum What {
    /// The request that it was opened with.
    Out(&'static str, Value),
    In {
        name: String,
        data: Vec<u8>,
    },
}

#[derive(Default)]
pub(super) struct Files(std::sync::Mutex<HashMap<String, File>>);

impl Files {
    fn add(&self, file: File) -> Result<String, SeiError> {
        let mut all = self.0.lock().unwrap();
        all.retain(|_, file| file.until > Instant::now());
        let coming = |file: &File| matches!(file.what, What::In { .. });
        if coming(&file) {
            if all.values().filter(|other| coming(other)).count() >= COMING {
                return Err(error(
                    ErrorCode::RateLimited,
                    "too many files are being sent at once; try again soon",
                ));
            }
        } else {
            let mine = all
                .iter()
                .filter(|(_, other)| other.caller == file.caller && !coming(other));
            let mut mine: Vec<_> = mine.map(|(id, other)| (other.until, id.clone())).collect();
            if mine.len() >= READING {
                mine.sort();
                all.remove(&mine[0].1);
            }
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        all.insert(id.clone(), file);
        Ok(id)
    }

    /// Use one that `caller` has.
    fn with<T>(
        &self,
        caller: Caller,
        id: &str,
        use_: impl FnOnce(&mut File) -> Result<T, SeiError>,
    ) -> Result<T, SeiError> {
        let mut all = self.0.lock().unwrap();
        let file = (all.get_mut(id))
            .filter(|file| file.caller == caller && file.until > Instant::now())
            .ok_or_else(gone)?;
        use_(file)
    }

    fn take(&self, caller: Caller, id: &str) -> Result<File, SeiError> {
        self.with(caller, id, |file| match file.what {
            What::In { .. } => Ok(()),
            What::Out(..) => Err(invalid("that file is one to read")),
        })?;
        self.0.lock().unwrap().remove(id).ok_or_else(gone)
    }
}

fn invalid(message: &str) -> SeiError {
    error(ErrorCode::InvalidParams, message)
}

fn gone() -> SeiError {
    error(
        ErrorCode::Conflict,
        "that file is not open any more; open or start it again",
    )
}

fn named(params: &Value) -> Result<&str, SeiError> {
    (params["resource_id"].as_str()).ok_or_else(|| invalid("resource_id is required"))
}

/// What is in the file that `params` name.
async fn source(
    view: &View,
    method: &str,
    params: &Value,
) -> Result<crate::diary::Whole, SeiError> {
    if method == IN_WORKSPACE {
        return in_workspace(view, params).await;
    }
    if params["attachment"].is_null() {
        return crate::diary::whole(&view.store, params).await;
    }
    crate::diary::still_there(&view.store, params).await?;
    let event = crate::diary::event_id(params)?;
    let n = params["attachment"]
        .as_u64()
        .and_then(|n| n.try_into().ok());
    let files = view.shared.store.attached(event).await?;
    let file = n.and_then(|n: usize| files.get(n));
    let file = file.ok_or_else(|| invalid("no such file went with that message"))?;
    let gone = || invalid("that file is gone");
    let sha256 = file.blob_sha256.clone().ok_or_else(gone)?;
    let digest = crate::checkpoint::unhex(&sha256).map_err(|_| gone())?;
    let (from, byte_length) = (view.store.open_blob(&digest).await?).ok_or_else(gone)?;
    Ok(crate::diary::Whole {
        from: Box::new(tokio::fs::File::from_std(from)),
        byte_length,
        sha256,
    })
}

/// Opens a file of a workspace instead of one that is stored.
pub(super) const IN_WORKSPACE: &str = "workspace.open_file";

/// Most entries of one folder that are told.
const ENTRIES: usize = 2000;

/// The folder of the workspace that `params` name, and what they ask for in it.
async fn place(view: &View, params: &Value) -> Result<(WorkspaceView, String), SeiError> {
    let workspace = view.store.workspace(workspace_id(params)?).await?;
    match &params["path"] {
        Value::Null => Ok((workspace, ".".to_owned())),
        Value::String(path) if Path::new(path).is_relative() => Ok((workspace, path.clone())),
        _ => Err(invalid("path is one below the workspace's folder")),
    }
}

/// Look into a workspace. What Git ignores there is not shown, just as no snapshot and no diff has
/// it: that is where people keep keys, and what tools leave behind.
async fn look<T: Send + 'static>(
    workspace: &WorkspaceView,
    look: impl FnOnce(&Path, &sei_worker::files::Workspace) -> Result<T, SeiError> + Send + 'static,
) -> Result<T, SeiError> {
    let root = PathBuf::from(&workspace.root_path);
    let looking = tokio::task::spawn_blocking(move || {
        let open = sei_worker::files::Workspace::open(&root);
        let open =
            open.map_err(|_| error(ErrorCode::Conflict, "the workspace's folder is gone"))?;
        look(&root, &open)
    });
    looking.await.map_err(internal)?
}

fn refused(why: sei_worker::files::Refused) -> SeiError {
    use sei_worker::files::Refused;
    match why {
        Refused::Outside => invalid("path is one below the workspace's folder"),
        Refused::Denied(why) => invalid(&why),
    }
}

/// Which of `paths` Git leaves out. A plain folder has no such rule.
fn left_out(root: &Path, paths: &[String]) -> Result<Vec<String>, SeiError> {
    if sei_worker::checkpoint::toplevel(root).is_err() {
        return Ok(Vec::new());
    }
    sei_worker::checkpoint::ignored(root, paths).map_err(internal)
}

/// The files and folders in one folder of a workspace.
pub(super) async fn list(view: &View, params: &Value) -> Result<Value, SeiError> {
    let (workspace, path) = place(view, params).await?;
    let mut entries = look(&workspace, move |root, open| {
        let mut entries = open.entries(&path).map_err(refused)?;
        let whole = |name: &str| Path::new(&path).join(name).to_string_lossy().into_owned();
        let paths: Vec<_> = entries.iter().map(|entry| whole(&entry.name)).collect();
        let hidden: HashSet<_> = left_out(root, &paths)?.into_iter().collect();
        entries.retain(|entry| !hidden.contains(&whole(&entry.name)));
        Ok(entries)
    })
    .await?;
    let more = entries.len().saturating_sub(ENTRIES);
    entries.truncate(ENTRIES);
    Ok(json!({ "entries": entries, "more": more }))
}

async fn in_workspace(view: &View, params: &Value) -> Result<crate::diary::Whole, SeiError> {
    let (workspace, path) = place(view, params).await?;
    let project = workspace.project_id;
    let bytes = look(&workspace, move |root, open| {
        let bytes = open.bytes(&path).map_err(refused)?;
        if !left_out(root, &[path])?.is_empty() {
            return Err(invalid("Git ignores that file, so it is not shown"));
        }
        Ok(bytes)
    })
    .await?;
    let (_, redactor) = approved_env(&view.shared, project, &Value::Null).await?;
    let bytes = (redactor.file(bytes))
        .ok_or_else(|| invalid("a secret of this project is in that file, so it is not shown"))?;
    Ok(crate::diary::Whole {
        byte_length: bytes.len() as u64,
        sha256: data_encoding::HEXLOWER.encode(&Sha256::digest(&bytes)),
        from: Box::new(io::Cursor::new(bytes)),
    })
}

/// Open what `method`, a request to open a file, names.
pub(super) async fn open(
    view: &View,
    method: &'static str,
    params: &Value,
) -> Result<Value, SeiError> {
    let whole = source(view, method, params).await?;
    let file = File {
        caller: view.caller,
        until: Instant::now() + LIFE,
        byte_length: whole.byte_length,
        sha256: whole.sha256.clone(),
        what: What::Out(method, params.clone()),
    };
    let id = view.files.add(file)?;
    Ok(
        json!({ "resource_id": id, "byte_length": whole.byte_length, "sha256": whole.sha256,
        "expires_in": LIFE.as_secs() }),
    )
}

pub(super) fn start(view: &View, params: &Value) -> Result<Value, SeiError> {
    let name = attachments::name(params)?;
    let byte_length = (params["byte_length"].as_u64())
        .filter(|length| (1..=attachments::WHOLE as u64).contains(length))
        .ok_or_else(|| invalid("byte_length is between 1 byte and 20 MB"))?;
    let sha256 = params["sha256"].as_str().unwrap_or_default();
    if crate::checkpoint::unhex(sha256).is_err() {
        return Err(invalid("sha256 is that of the whole file, in hex"));
    }
    let file = File {
        caller: view.caller,
        until: Instant::now() + LIFE,
        byte_length,
        sha256: sha256.to_ascii_lowercase(),
        what: What::In {
            name,
            data: Vec::new(),
        },
    };
    let id = view.files.add(file)?;
    Ok(json!({ "resource_id": id, "expires_in": LIFE.as_secs(), "piece": PIECE }))
}

/// How much of a file has come in, for whoever goes on with it.
pub(super) fn status(view: &View, params: &Value) -> Result<Value, SeiError> {
    (view.files).with(view.caller, named(params)?, |file| match &file.what {
        What::In { data, .. } => Ok(json!({ "received": data.len(),
            "byte_length": file.byte_length })),
        What::Out(..) => Err(invalid("that file is one to read")),
    })
}

/// Take a file in, once all of it is there and it is the one that was announced.
pub(super) async fn commit(view: &View, params: &Value) -> Result<Value, SeiError> {
    let id = named(params)?;
    (view.files).with(view.caller, id, |file| match &file.what {
        What::In { data, .. } if data.len() as u64 != file.byte_length => Err(error(
            ErrorCode::Conflict,
            &format!("only {} of {} bytes are here", data.len(), file.byte_length),
        )),
        _ => Ok(()),
    })?;
    let file = view.files.take(view.caller, id)?;
    let What::In { name, data } = file.what else {
        return Err(gone());
    };
    if data_encoding::HEXLOWER.encode(&Sha256::digest(&data)) != file.sha256 {
        return Err(invalid(
            "what arrived is not the file that was announced; start it again",
        ));
    }
    attachments::keep(view, &name, data).await
}

pub(super) fn cancel(view: &View, params: &Value) -> Result<Value, SeiError> {
    view.files.take(view.caller, named(params)?)?;
    Ok(json!({}))
}

fn numbers(text: &str) -> Option<(u64, u64)> {
    let (first, last) = text.split_once('-')?;
    Some((first.parse().ok()?, last.parse().ok()?))
}

/// The part that a `Range` asks for, as its start and its end behind the last byte. `None` is
/// the whole of it, also for a range of a kind that may be ignored.
fn part(range: Option<&str>, length: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(range) = range.and_then(|range| range.trim().strip_prefix("bytes=")) else {
        return Ok(None);
    };
    let (first, last) = match range.split_once('-') {
        Some(_) if range.contains(',') => return Ok(None),
        Some(ends) => ends,
        None => return Ok(None),
    };
    let (from, to) = match (first.trim().parse::<u64>(), last.trim().parse::<u64>()) {
        (Ok(from), Ok(last)) if from <= last => (from, last.saturating_add(1).min(length)),
        (Ok(from), Err(_)) if last.trim().is_empty() => (from, length),
        (Err(_), Ok(last)) if first.trim().is_empty() => (length.saturating_sub(last), length),
        _ => return Ok(None),
    };
    if from < to {
        Ok(Some((from, to)))
    } else {
        Err(())
    }
}

/// `GET` or `PUT /resources/{id}`.
pub(super) async fn serve(
    shared: &Arc<Shared>,
    caller: Caller,
    id: &str,
    request: Request<Incoming>,
) -> Answer {
    let done = match *request.method() {
        Method::GET => get(shared, caller, id, &request).await,
        Method::PUT => put(shared, caller, id, request).await,
        _ => Ok(interaction::json_body(
            StatusCode::METHOD_NOT_ALLOWED,
            &json!({ "error": invalid("use GET or PUT for a file") }),
        )),
    };
    done.unwrap_or_else(|e| interaction::refused(&e))
}

async fn get(
    shared: &Arc<Shared>,
    caller: Caller,
    id: &str,
    request: &Request<Incoming>,
) -> Result<Answer, SeiError> {
    let long = Long::new(shared, caller)?;
    let (method, mut params, known) = (shared.files).with(caller, id, |file| match &file.what {
        What::Out(method, params) => Ok((*method, params.clone(), file.sha256.clone())),
        What::In { .. } => Err(invalid("that file is one to write")),
    })?;
    let view = view(shared, caller, method, &mut params).await?;
    let mut whole = source(&view, method, &params).await?;
    if whole.sha256 != known {
        return Err(gone());
    }
    let length = whole.byte_length;
    let range = request.headers().get(header::RANGE);
    let range = part(range.and_then(|range| range.to_str().ok()), length);
    let Ok(range) = range else {
        let mut answer = interaction::json_body(
            StatusCode::RANGE_NOT_SATISFIABLE,
            &json!({ "error": invalid("the file ends before that") }),
        );
        let all = format!("bytes */{length}").parse().expect("a header");
        answer.headers_mut().insert(header::CONTENT_RANGE, all);
        return Ok(answer);
    };
    let (from, to) = range.unwrap_or((0, length));
    whole
        .from
        .seek(io::SeekFrom::Start(from))
        .await
        .map_err(internal)?;
    let state = (whole.from, to - from, 0, view, params, long);
    let body = futures_util::stream::unfold(Some(state), |state| async {
        let (mut from, left, trusted, view, params, long) = state?;
        if left == 0 {
            return None;
        }
        let mut piece = vec![0; usize::try_from(left).map_or(64 << 10, |left| left.min(64 << 10))];
        let read = async {
            let mut trusted = trusted;
            if trusted >= TRUST {
                // It may have been erased since, or the device revoked.
                let still = async {
                    view.still_allowed().await?;
                    if params["workspace_id"].is_null() {
                        crate::diary::still_there(&view.store, &params).await?;
                    }
                    Ok::<_, SeiError>(())
                };
                still.await.map_err(|e| io::Error::other(e.message))?;
                trusted = 0;
            }
            let read = from.read(&mut piece).await?;
            if read == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            Ok((read, trusted + read))
        };
        // After an error the client sees that this was cut off, not that it came to its end.
        Some(match read.await {
            Ok((read, trusted)) => {
                piece.truncate(read);
                let piece = hyper::body::Frame::data(Bytes::from(piece));
                let left = left - read as u64;
                (Ok(piece), Some((from, left, trusted, view, params, long)))
            }
            Err(e) => (Err(e), None),
        })
    });
    let mut answer = Response::new(http_body_util::StreamBody::new(body).boxed_unsync());
    if range.is_some() {
        *answer.status_mut() = StatusCode::PARTIAL_CONTENT;
        let part = format!("bytes {from}-{}/{length}", to - 1);
        let part = part.parse().expect("a header");
        answer.headers_mut().insert(header::CONTENT_RANGE, part);
    }
    for (name, value) in [
        (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
        (header::CONTENT_LENGTH, (to - from).to_string()),
        (header::ACCEPT_RANGES, "bytes".to_owned()),
        (header::CACHE_CONTROL, "no-store".to_owned()),
        (header::ETAG, format!("\"{}\"", whole.sha256)),
    ] {
        let value = value.parse().expect("a header");
        answer.headers_mut().insert(name, value);
    }
    Ok(answer)
}

async fn put(
    shared: &Arc<Shared>,
    caller: Caller,
    id: &str,
    request: Request<Incoming>,
) -> Result<Answer, SeiError> {
    let _long = Long::new(shared, caller)?;
    let may = async || view(shared, caller, "file.start", &mut json!({})).await;
    may().await?;
    let said = (request.headers().get(header::CONTENT_RANGE)).and_then(|said| said.to_str().ok());
    let said = said.and_then(|said| {
        let (part, whole) = said.trim().strip_prefix("bytes ")?.split_once('/')?;
        Some((numbers(part)?, whole.parse::<u64>().ok()?))
    });
    let Some(((first, last), whole)) = said else {
        return Err(invalid(
            "a piece says `Content-Range: bytes first-last/whole`",
        ));
    };
    let piece = (interaction::whole(request.into_body(), PIECE).await)
        .ok_or_else(|| invalid("a piece has 4 MiB at most, and comes in full"))?;
    if last.checked_sub(first).map(|n| n + 1) != Some(piece.len() as u64) {
        return Err(invalid("a piece is as long as its Content-Range says"));
    }
    // It took a while to come in.
    may().await?;
    let received = (shared.files).with(caller, id, |file| {
        let What::In { data, .. } = &mut file.what else {
            return Err(invalid("that file is one to read"));
        };
        if whole != file.byte_length || last >= whole {
            return Err(invalid("that is not the size that was announced"));
        }
        // A piece that is sent twice does not go in twice.
        match usize::try_from(first).unwrap_or(usize::MAX) {
            at if at == data.len() => data.extend_from_slice(&piece),
            at if (data.get(at..)).is_some_and(|there| there.starts_with(&piece)) => {}
            _ => {
                return Err(error(
                    ErrorCode::Conflict,
                    &format!("go on at byte {}; what is there is not changed", data.len()),
                ));
            }
        }
        Ok(data.len())
    })?;
    Ok(interaction::json_body(
        StatusCode::OK,
        &json!({ "received": received }),
    ))
}

/// How much one device may have going on at once that lasts: what it observes, and its files.
/// Commands do not count, so there is always room to stop something.
const LASTING: usize = 8;

/// One of them, for as long as it lasts.
pub(super) struct Long(Arc<Shared>, Option<DeviceId>);

impl Long {
    pub(super) fn new(shared: &Arc<Shared>, caller: Caller) -> Result<Self, SeiError> {
        let Caller::Device(device) = caller else {
            return Ok(Self(shared.clone(), None));
        };
        let mut all = shared.lasting.lock().unwrap();
        let count = all.entry(device).or_default();
        if *count >= LASTING {
            return Err(error(
                ErrorCode::RateLimited,
                "this device observes or transfers 8 things already; end one of them, or watch \
                 many things in one run",
            ));
        }
        *count += 1;
        Ok(Self(shared.clone(), Some(device)))
    }
}

impl Drop for Long {
    fn drop(&mut self) {
        let Some(device) = self.1 else { return };
        let mut all = self.0.lasting.lock().unwrap();
        if let Some(count) = all.get_mut(&device) {
            *count -= 1;
            if *count == 0 {
                all.remove(&device);
            }
        }
    }
}

#[cfg(test)]
#[test]
fn files_to_read_make_room_and_ones_that_come_in_do_not() {
    let files = Files::default();
    let add = |caller, what| {
        files.add(File {
            caller,
            until: Instant::now() + LIFE,
            byte_length: 1,
            sha256: String::new(),
            what,
        })
    };
    let [one, other] = [1, 2].map(Caller::Local);
    let theirs = add(other, What::Out("", Value::Null)).unwrap();
    let ids: Vec<_> = (0..=READING)
        .map(|_| add(one, What::Out("", Value::Null)).unwrap())
        .collect();
    let there = |caller, id: &str| files.with(caller, id, |_| Ok(())).is_ok();
    assert!(!there(one, &ids[0]) && there(one, &ids[1]) && there(one, &ids[READING]));
    assert!(there(other, &theirs), "that is not theirs to take");
    let new = || What::In {
        name: String::new(),
        data: Vec::new(),
    };
    let first = add(one, new()).unwrap();
    assert!((1..COMING).all(|_| add(one, new()).is_ok()));
    assert!(add(other, new()).is_err() && there(one, &first));
}

#[cfg(test)]
#[test]
fn a_range_is_what_it_says_or_nothing() {
    assert_eq!(part(Some("bytes=2-4"), 10), Ok(Some((2, 5))));
    assert_eq!(part(Some("bytes=2-"), 10), Ok(Some((2, 10))));
    assert_eq!(part(Some("bytes=-3"), 10), Ok(Some((7, 10))));
    assert_eq!(part(Some("bytes=-30"), 10), Ok(Some((0, 10))));
    assert_eq!(part(Some("bytes=9-99"), 10), Ok(Some((9, 10))));
    let huge = format!("bytes=0-{}", u64::MAX);
    assert_eq!(part(Some(&huge), 10), Ok(Some((0, 10))));
    for none in ["bytes=10-", "bytes=10-12", "bytes=-0"] {
        assert_eq!(part(Some(none), 10), Err(()), "{none}");
    }
    for whole in [
        "lines=1-2",
        "bytes=1-2,4-5",
        "bytes=4-2",
        "bytes=a-b",
        "bytes=-",
    ] {
        assert_eq!(part(Some(whole), 10), Ok(None), "{whole}");
    }
    assert_eq!(part(None, 0), Ok(None));
    assert_eq!(part(Some("bytes=0-"), 0), Err(()));
}
