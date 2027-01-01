//! The terminals open in this Space's workspaces. Each has a host process of its own, which goes
//! on through a change of daemon and ends by itself when no daemon comes for it.
use crate::daemon::error;
use sei_link::{
    frame,
    terminal::{MARK, Said},
};
use sei_os::net::UnixStream;
use sei_store::{WorkspaceStore, sqlite::StorePool};
use sei_types::{
    error::{ErrorCode, SeiError},
    id::{WorkspaceId, WorkspaceSurfaceId},
    schema::{WorkspaceSurface, WorkspaceSurfaceKind},
    store::WorkspaceView,
};
use sei_worker::terminal::{self, Spec};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    task::AbortHandle,
};

/// How long a host may take to be there, on a busy computer as well. One that ends is not waited for.
const START: Duration = Duration::from_secs(30);
/// How long one may take to end what runs in it.
const STOP: Duration = Duration::from_secs(8);

pub struct Terminals {
    home: PathBuf,
    /// Not restricted to what some caller may do.
    store: StorePool,
    /// How long a host goes on without a daemon.
    pub window: Duration,
    open: Arc<Mutex<HashMap<WorkspaceSurfaceId, Open>>>,
    /// How many are open, which keeps the daemon up.
    pub count: Arc<watch::Sender<usize>>,
}

struct Open {
    surface: WorkspaceSurface,
    to: mpsc::Sender<Vec<u8>>,
    ended: watch::Receiver<bool>,
    task: AbortHandle,
}

/// What a new terminal is.
pub struct Wanted {
    pub name: String,
    pub cols: u16,
    pub rows: u16,
    pub stop_on_settle: bool,
    /// What runs in it instead of the login shell, and the variables only that gets.
    pub program: Vec<String>,
    pub env: Vec<(OsString, OsString)>,
    /// What is known about it, to show in lists.
    pub meta: Option<Value>,
}

fn internal(e: impl std::fmt::Display) -> SeiError {
    error(ErrorCode::Internal, &e.to_string())
}

/// What a host says besides what its terminal shows: how that ended.
pub(crate) fn ending(body: &[u8]) -> Option<Value> {
    (body.first() != Some(&MARK)).then(|| serde_json::from_slice(body).unwrap_or(Value::Null))
}

impl Terminals {
    pub fn new(home: PathBuf, store: StorePool) -> Self {
        Self {
            home,
            store,
            window: sei_worker::link::WINDOW,
            open: Arc::default(),
            count: Arc::new(watch::Sender::new(0)),
        }
    }

    fn socket(&self, id: WorkspaceSurfaceId) -> PathBuf {
        let id = id.to_string();
        self.home.join("run/pty").join(&id[id.len() - 10..])
    }

    /// Open one. `store` is the store as the caller may use it.
    pub async fn open(
        &self,
        store: &StorePool,
        workspace: &WorkspaceView,
        wanted: Wanted,
    ) -> Result<WorkspaceSurface, SeiError> {
        let id = format!("srf_{}", ulid::Ulid::generate());
        let id = id.parse().map_err(internal)?;
        let socket = self.socket(id);
        if socket.as_os_str().len() > crate::worker::MAX_SOCKET_PATH {
            return Err(error(
                ErrorCode::InvalidParams,
                "the path of this Space's directory is too long for a terminal",
            ));
        }
        if !Path::new(&workspace.root_path).is_dir() {
            return Err(error(
                ErrorCode::Conflict,
                "the workspace's directory is gone",
            ));
        }
        sei_os::fs::below(&self.home, "run/pty").map_err(internal)?;
        let mut surface = WorkspaceSurface {
            id,
            workspace_id: workspace.workspace_id,
            kind: WorkspaceSurfaceKind::Terminal,
            name: wanted.name,
            cwd: Some(workspace.root_path.clone()),
            port: None,
            preview_url: None,
            stop_on_settle: wanted.stop_on_settle,
            meta_json: wanted.meta,
            created_at: String::new(),
        };
        surface.created_at = store.add_surface(&surface).await?;
        let spec = Spec {
            surface: id,
            socket: socket.clone(),
            window: self.window,
            cols: wanted.cols,
            rows: wanted.rows,
            program: wanted.program,
        };
        let started = async {
            let mut host = terminal::start(&spec, Path::new(&workspace.root_path), wanted.env)?;
            loop {
                match UnixStream::connect(&socket).await {
                    Ok(stream) => return Ok(stream),
                    Err(e) if host.try_wait()?.is_some() => return Err(e),
                    Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        };
        let joined = match tokio::time::timeout(START, started).await {
            Ok(Ok(stream)) => self.join(surface.clone(), stream).await,
            Ok(Err(e)) => Err(e),
            Err(_) => Err(io::ErrorKind::TimedOut.into()),
        };
        if let Err(e) = joined {
            // Without a daemon of its own, a host that is there after all ends by itself.
            self.store.remove_surface(id).await?;
            return Err(internal(format!("the terminal did not start: {e}")));
        }
        Ok(surface)
    }

    /// Hold a host, and with it the daemon, until it ends.
    async fn join(&self, surface: WorkspaceSurface, mut stream: UnixStream) -> io::Result<()> {
        let id = surface.id;
        frame::write_body(&mut stream, json!({ "owner": true }).to_string().as_bytes()).await?;
        let (to, mut said) = mpsc::channel::<Vec<u8>>(8);
        let (over, ended) = watch::channel(false);
        self.count.send_modify(|n| *n += 1);
        let (store, open, count) = (self.store.clone(), self.open.clone(), self.count.clone());
        let mut all = self.open.lock().unwrap();
        let task = tokio::spawn(async move {
            let (mut read, mut write) = stream.into_split();
            let telling = async {
                while let Some(body) = said.recv().await {
                    if frame::write_body(&mut write, &body).await.is_err() {
                        break;
                    }
                }
                std::future::pending::<()>().await
            };
            let reply = tokio::select! {
                said = frame::read_body(&mut read) => said.ok().flatten(),
                () = telling => None,
            };
            // A disconnect closes the sender without a receipt. Keep the surface counted:
            // otherwise an on-demand daemon would exit and the next call could clean up.
            let how = reply.as_deref().and_then(ending);
            if let Some(code) = how.as_ref().and_then(|v| v.get("exit_code"))
                && (code.is_null() || code.as_u64().is_some_and(|n| u32::try_from(n).is_ok()))
            {
                if let Err(e) = store.remove_surface(id).await {
                    crate::log!("sei: a closed terminal is still listed: {}", e.message);
                }
                open.lock().unwrap().remove(&id);
                count.send_modify(|n| *n -= 1);
                over.send_replace(true);
            }
        });
        let task = task.abort_handle();
        all.insert(
            id,
            Open {
                surface,
                to,
                ended,
                task,
            },
        );
        Ok(())
    }

    /// Go on with the terminals that an earlier daemon had, and forget the ones that are gone.
    pub async fn adopt(&self) -> Result<(), SeiError> {
        for surface in self.store.surfaces().await? {
            if surface.kind != WorkspaceSurfaceKind::Terminal {
                continue;
            }
            let (id, socket) = (surface.id, self.socket(surface.id));
            let joined = match UnixStream::connect(&socket).await {
                Ok(stream) => self.join(surface, stream).await,
                Err(e) => Err(e),
            };
            if joined.is_err() {
                let _ = fs::remove_file(&socket);
                self.store.remove_surface(id).await?;
            }
        }
        Ok(())
    }

    pub fn get(&self, id: WorkspaceSurfaceId) -> Option<WorkspaceSurface> {
        self.open
            .lock()
            .unwrap()
            .get(&id)
            .map(|o| o.surface.clone())
    }

    pub fn list(&self) -> Vec<WorkspaceSurface> {
        let open = self.open.lock().unwrap();
        let mut list: Vec<_> = open.values().map(|o| o.surface.clone()).collect();
        list.sort_by_key(|s| s.id);
        list
    }

    /// A viewer's own connection to its host.
    pub async fn view(&self, id: WorkspaceSurfaceId) -> io::Result<UnixStream> {
        let mut stream = UnixStream::connect(self.socket(id)).await?;
        frame::write_body(
            &mut stream,
            json!({ "owner": false }).to_string().as_bytes(),
        )
        .await?;
        Ok(stream)
    }

    pub async fn resize(&self, id: WorkspaceSurfaceId, cols: u16, rows: u16) {
        let to = self.open.lock().unwrap().get(&id).map(|o| o.to.clone());
        if let Some(to) = to {
            let _ = to.send(Said::Resize(cols, rows).frame(id)).await;
        }
    }

    /// Never release a workspace without a receipt from every selected terminal.
    pub async fn stop(
        &self,
        which: impl Fn(&WorkspaceSurface) -> bool,
    ) -> Result<Vec<String>, SeiError> {
        let stopping: Vec<_> = {
            let open = self.open.lock().unwrap();
            open.values()
                .filter(|o| which(&o.surface))
                .map(|o| (o.surface.clone(), o.to.clone(), o.ended.clone()))
                .collect()
        };
        let deadline = tokio::time::Instant::now() + STOP;
        for (surface, to, _) in &stopping {
            // A concurrent natural exit can still give us a receipt if this fails.
            let request = to.send(Said::Data(b"").frame(surface.id));
            let _ = tokio::time::timeout_at(deadline, request).await;
        }
        let mut names = Vec::new();
        for (surface, _, mut ended) in stopping {
            let receipt = tokio::time::timeout_at(deadline, ended.wait_for(|over| *over)).await;
            if !matches!(receipt, Ok(Ok(_))) {
                return Err(error(
                    ErrorCode::Conflict,
                    &format!("could not confirm that terminal '{}' stopped", surface.name),
                ));
            }
            names.push(format!("terminal: {}", surface.name));
        }
        Ok(names)
    }

    pub async fn stop_in(
        &self,
        workspace: WorkspaceId,
        settle_only: bool,
    ) -> Result<Vec<String>, SeiError> {
        self.stop(|s| s.workspace_id == workspace && (!settle_only || s.stop_on_settle))
            .await
    }

    /// Let go of all of them, for the next daemon to take.
    pub fn leave(&self) {
        for (_, open) in self.open.lock().unwrap().drain() {
            open.task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sei_os::net::UnixListener;

    /// A terminal whose host reads that it is to end, and then answers with `last` or goes away. It
    /// stays without a word if `goes` is not set.
    async fn told(
        all: &Terminals,
        listener: &UnixListener,
        at: &Path,
        last: Option<&'static str>,
        goes: bool,
    ) -> WorkspaceSurfaceId {
        let ulid = |prefix: &str| format!("{prefix}{}", ulid::Ulid::generate());
        let surface = WorkspaceSurface {
            id: ulid("srf_").parse().unwrap(),
            workspace_id: ulid("wks_").parse().unwrap(),
            kind: WorkspaceSurfaceKind::Terminal,
            name: "build".into(),
            cwd: None,
            port: None,
            preview_url: None,
            stop_on_settle: true,
            meta_json: None,
            created_at: String::new(),
        };
        let id = surface.id;
        let near = UnixStream::connect(at).await.unwrap();
        let (mut far, _) = listener.accept().await.unwrap();
        all.join(surface, near).await.unwrap();
        tokio::spawn(async move {
            for _ in 0..2 {
                frame::read_body(&mut far).await.unwrap().unwrap();
            }
            if let Some(last) = last {
                frame::write_body(&mut far, last.as_bytes()).await.unwrap();
            }
            if !goes {
                std::future::pending::<()>().await;
            }
        });
        id
    }

    #[tokio::test]
    async fn a_terminal_has_ended_only_when_its_host_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let space = dir.path().join("space");
        sei_os::fs::home(&space).unwrap();
        let all = Terminals::new(space.clone(), StorePool::open(&space).unwrap());
        let at = space.join("s");
        let listener = UnixListener::bind(&at).unwrap();

        told(&all, &listener, &at, Some(r#"{"exit_code":null}"#), true).await;
        assert_eq!(all.stop(|_| true).await.unwrap(), ["terminal: build"]);
        assert_eq!(*all.count.borrow(), 0);
        for last in [None, Some("{}"), Some(r#"{"exit_code":"bad"}"#)] {
            let id = told(&all, &listener, &at, last, true).await;
            let workspace = all.get(id).unwrap().workspace_id;
            assert!(all.stop_in(workspace, true).await.is_err());
            assert!(all.get(id).is_some(), "lost without an end receipt");
            assert_ne!(*all.count.borrow(), 0, "the daemon must not exit as idle");
            assert!(all.stop_in(workspace, false).await.is_err());
        }
        let silent = told(&all, &listener, &at, None, false).await;
        tokio::time::pause();
        assert!(all.stop(|s| s.id == silent).await.is_err());
        assert!(all.get(silent).is_some(), "it can be tried again");
    }
}
