//! This Worker's way to the credentials the daemon keeps. Its harness talks to an address on
//! this machine, and everything said there is passed on to the daemon as it is. Neither this
//! process nor anything it starts ever has a credential, only permissions that Sei made up.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, UnixStream},
};

/// The variable that carries [`Given`]. A harness never sees it.
pub const VARIABLE: &str = "SEI_PROXY";

/// How long a new daemon may take to listen where the last one did.
const CHANGE: Duration = Duration::from_secs(15);

const NO_SSH: &str =
    "sh -c 'echo \"Sei: Git cannot use SSH here; use the https:// address\" >&2; exit 1'";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    /// The model provider of the harness.
    Llm,
    /// Another service, for reading.
    Svc,
    /// The host of the project's own repository.
    Git,
}

/// What stands for one credential.
#[derive(Clone, Serialize, Deserialize)]
pub struct Lease {
    pub class: Class,
    pub token: String,
    /// The name of a Git host, which its addresses are recognized by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Given {
    /// Where the daemon takes requests.
    pub socket: PathBuf,
    /// By the credential's name.
    pub leases: BTreeMap<String, Lease>,
}

/// The address in front of the daemon, open for as long as this process runs.
pub struct Local {
    port: u16,
    leases: BTreeMap<String, Lease>,
}

impl Local {
    /// `None` when this Worker was given nothing.
    pub async fn open() -> io::Result<Option<Arc<Self>>> {
        let Ok(given) = std::env::var(VARIABLE) else {
            return Ok(None);
        };
        let given: Given = serde_json::from_str(&given)?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        // The way out of a sandbox that has no network at all.
        #[cfg(target_os = "linux")]
        {
            let inside = tokio::net::UnixListener::bind(beside(&std::env::temp_dir()))?;
            let socket = Arc::new(given.socket.clone());
            tokio::spawn(async move {
                loop {
                    take(inside.accept().await.map(|(stream, _)| stream), &socket).await;
                }
            });
        }
        crate::sandbox::reach(port, std::env::temp_dir())?;
        tokio::spawn(accept(listener, given.socket));
        Ok(Some(Arc::new(Self {
            port,
            leases: given.leases,
        })))
    }

    /// The address and permission for the model, if Sei keeps that credential.
    pub fn model(&self) -> Option<(String, &str)> {
        let mut leases = self.leases.iter();
        let (name, lease) = leases.find(|(_, lease)| lease.class == Class::Llm)?;
        Some((self.url("llm", name), &lease.token))
    }

    /// What tells commands about the other services.
    pub fn services(&self) -> impl Iterator<Item = (String, String)> {
        let services = (self.leases.iter()).filter(|(_, lease)| lease.class == Class::Svc);
        services.flat_map(|(name, lease)| {
            let prefix = format!("SEI_SVC_{}", name.to_uppercase().replace('-', "_"));
            [
                (format!("{prefix}_URL"), self.url("svc", name)),
                (format!("{prefix}_LEASE"), lease.token.clone()),
            ]
        })
    }

    /// Have Git, in whatever the harness runs, use the address here for those hosts. Neither the
    /// user's nor the repository's settings are changed.
    pub fn git(&self) -> Vec<(String, String)> {
        let mut settings = Vec::new();
        for (name, lease) in &self.leases {
            let Some(host) = &lease.host else { continue };
            let here = format!("{}/", self.url("git", name));
            for there in [
                format!("https://{host}/"),
                format!("ssh://git@{host}/"),
                format!("git@{host}:"),
            ] {
                settings.push((format!("url.{here}.insteadOf"), there.clone()));
                settings.push((format!("url.{here}.pushInsteadOf"), there));
            }
            let permission = format!("Authorization: Bearer {}", lease.token);
            settings.push((format!("http.{here}.extraHeader"), permission));
            settings.push((format!("http.{here}.proxy"), String::new()));
        }
        if settings.is_empty() {
            return Vec::new();
        }
        // Nothing else may offer a login instead.
        settings.push(("credential.helper".into(), String::new()));
        let mut env = vec![
            ("GIT_CONFIG_COUNT".into(), settings.len().to_string()),
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            ("GIT_SSH_VARIANT".into(), "ssh".into()),
            ("GIT_SSH_COMMAND".into(), NO_SSH.into()),
        ];
        for (n, (key, value)) in settings.into_iter().enumerate() {
            env.push((format!("GIT_CONFIG_KEY_{n}"), key));
            env.push((format!("GIT_CONFIG_VALUE_{n}"), value));
        }
        env
    }

    fn url(&self, class: &str, name: &str) -> String {
        format!("http://127.0.0.1:{}/{class}/{name}", self.port)
    }
}

/// Where a Worker with `files` as its directory takes what comes out of its sandboxes.
#[cfg(target_os = "linux")]
pub(crate) fn beside(files: &std::path::Path) -> PathBuf {
    files.join("out.sock")
}

/// Pass every connection on to `socket`, for ever.
pub(crate) async fn accept(listener: TcpListener, socket: PathBuf) {
    let socket = Arc::new(socket);
    loop {
        let next = listener.accept().await.map(|(stream, _)| {
            let _ = stream.set_nodelay(true);
            stream
        });
        take(next, &socket).await;
    }
}

async fn take<S>(next: io::Result<S>, socket: &Arc<PathBuf>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    match next {
        Ok(stream) => drop(tokio::spawn(pass(stream, socket.clone()))),
        // Too many open files, for one, passes.
        Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
    }
}

async fn pass(mut near: impl AsyncRead + AsyncWrite + Unpin, socket: Arc<PathBuf>) {
    let connected = tokio::time::timeout(CHANGE, async {
        loop {
            match UnixStream::connect(&*socket).await {
                Ok(far) => return far,
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    });
    if let Ok(mut far) = connected.await {
        let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
    }
}
