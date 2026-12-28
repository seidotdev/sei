//! This Worker's way to the credentials the daemon keeps. Its harness talks to an address on
//! this machine, and everything said there is passed on to the daemon as it is. Neither this
//! process nor anything it starts ever has a credential, only permissions that Sei made up.
use sei_os::net::UnixStream;
use sei_types::policy::ModelApi;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpListener,
};

/// The variable that carries [`Given`]. A harness never sees it.
pub const VARIABLE: &str = "SEI_PROXY";

/// The name of the credential when Sei itself plays the model, to try a harness out.
pub const TRIAL: &str = "_trial";

/// How long a new daemon may take to listen where the last one did.
const CHANGE: Duration = Duration::from_secs(15);

/// Longest first line of a request that is looked at.
const MAX_LINE: usize = 1024;

/// How often a model was asked through this process.
static ASKED: AtomicU32 = AtomicU32::new(0);

/// How often a model was asked through this process so far.
pub fn asked() -> u32 {
    ASKED.load(Ordering::Relaxed)
}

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
    /// An agent somewhere else that a Bot stands for.
    Agent,
}

/// What stands for one credential.
#[derive(Clone, Serialize, Deserialize)]
pub struct Lease {
    pub class: Class,
    pub token: String,
    /// The name of a Git host, which its addresses are recognized by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// What a model provider's address speaks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<ModelApi>,
}

/// Where a harness asks its model.
pub struct Model<'a> {
    pub url: String,
    pub token: &'a str,
    pub api: ModelApi,
    /// Sei plays it. What the user has done at every turn, such as hooks, is not for that.
    pub trial: bool,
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
    pub(crate) port: u16,
    pub(crate) leases: BTreeMap<String, Lease>,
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
            let inside = sei_os::net::UnixListener::bind(beside(&std::env::temp_dir()))?;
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
    pub fn model(&self) -> Option<Model<'_>> {
        let mut leases = self.leases.iter();
        let (name, lease) = leases.find(|(_, lease)| lease.class == Class::Llm)?;
        Some(Model {
            url: self.url("llm", name),
            token: &lease.token,
            api: lease.api?,
            trial: name == TRIAL,
        })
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
    let Ok(mut far) = connected.await else { return };
    // The daemon takes one request on each connection, so its first line is all there is to count.
    let mut start = Vec::new();
    while start.len() < MAX_LINE && !start.contains(&b'\n') {
        match near.read_buf(&mut start).await {
            Ok(1..) => {}
            _ => break,
        }
    }
    if asks_model(&start) {
        ASKED.fetch_add(1, Ordering::Relaxed);
    }
    if far.write_all(&start).await.is_ok() {
        let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
    }
}

/// Whether a request that starts like this has a model work.
fn asks_model(start: &[u8]) -> bool {
    let line = start.split(|b| *b == b'\n').next().unwrap_or_default();
    let line = String::from_utf8_lossy(line);
    let path = line.strip_prefix("POST /llm/");
    let path = path.and_then(|rest| rest.split([' ', '?']).next());
    path.is_some_and(|path| !path.ends_with("/count_tokens"))
}

#[cfg(test)]
mod tests {
    use super::asks_model;

    #[test]
    fn only_a_request_that_has_a_model_work_is_counted() {
        for (line, counts) in [
            (
                "POST /llm/main/v1/messages?beta=true HTTP/1.1\r\nhost: x",
                true,
            ),
            ("POST /llm/main/responses HTTP/1.1\r\n", true),
            (
                "POST /llm/main/v1/messages/count_tokens?beta=true HTTP/1.1\r\n",
                false,
            ),
            ("GET /llm/main/v1/models HTTP/1.1\r\n", false),
            ("POST /git/host/a/git-upload-pack HTTP/1.1\r\n", false),
            ("", false),
        ] {
            assert_eq!(asks_model(line.as_bytes()), counts, "{line}");
        }
    }
}
