//! A public address for what services tell, by Tailscale Funnel. The `tailscale` command runs in
//! the foreground: Tailscale takes the address back as soon as that ends, however it does.
use super::*;
use sei_worker::process::{self, Guard};
use std::{net::SocketAddr, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Child,
    sync::watch,
    task::JoinHandle,
};

const ANSWER: Duration = Duration::from_secs(10);
/// How long it may take to open before what it says is passed on. It may ask for something.
const OPENS: Duration = Duration::from_secs(15);
const AGAIN: Duration = Duration::from_secs(30);
/// The end of what it says, in bytes.
const SAID: usize = 500;

#[derive(Clone, Copy, Default, PartialEq)]
enum Want {
    #[default]
    Closed,
    Open,
    Ended,
}

#[derive(Default)]
pub(super) struct Tunnel {
    want: watch::Sender<Want>,
    /// The public address, or why there is none. Nothing while none is wanted.
    pub(super) public: watch::Sender<Option<Result<String, String>>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Tunnel {
    pub(super) fn set(&self, open: bool) {
        let to = if open { Want::Open } else { Want::Closed };
        self.want.send_if_modified(|now| {
            let other = *now != Want::Ended && *now != to;
            if other {
                *now = to;
            }
            other
        });
    }

    pub(super) fn is_open(&self) -> bool {
        matches!(&*self.public.borrow(), Some(Ok(_)))
    }

    pub(super) async fn end(&self) {
        self.want.send_replace(Want::Ended);
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

pub(super) fn start(shared: &Arc<Shared>, port: u16) {
    let task = tokio::spawn(keep(shared.clone(), port));
    *shared.channels.tunnel.task.lock().unwrap() = Some(task);
}

async fn keep(shared: Arc<Shared>, port: u16) {
    let tunnel = &shared.channels.tunnel;
    let program = shared.ambient.get("SEI_TAILSCALE_BIN");
    let program = program.map_or("tailscale", String::as_str);
    let mut want = tunnel.want.subscribe();
    let mut bound = shared.channels.bound.subscribe();
    loop {
        match want.wait_for(|want| *want != Want::Closed).await.as_deref() {
            Ok(Want::Open) => {}
            _ => return,
        }
        let ready = async {
            let at = bound.wait_for(|at| matches!(at, Some(Ok(_)))).await;
            let at = at.ok().and_then(|at| at.clone()?.ok());
            let at = at.ok_or_else(|| String::from("nothing listens"))?;
            Ok((at, machine(program, port).await?))
        };
        let ready: Result<(SocketAddr, String), String> = tokio::select! {
            ready = ready => ready,
            _ = want.wait_for(|want| *want != Want::Open) => continue,
        };
        let ended = match ready {
            Ok((at, name)) => serve(tunnel, program, port, at, &name, &mut want).await,
            Err(why) => Err(why),
        };
        tunnel.public.send_replace(ended.err().map(Err));
        // At once if it is not wanted any more, so that nobody is told an old reason.
        let other = want.wait_for(|want| *want != Want::Open);
        if tokio::time::timeout(AGAIN, other).await.is_ok() {
            tunnel.public.send_replace(None);
        }
    }
}

async fn ask(program: &str, args: &[&str]) -> Result<Value, String> {
    let asked = tokio::process::Command::new(program)
        .args(args)
        .env_clear()
        .envs(process::base_env())
        .current_dir("/")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let said = match tokio::time::timeout(ANSWER, asked).await {
        Ok(Ok(said)) => said,
        Ok(Err(e)) => return Err(format!("cannot run {program}: {e}")),
        Err(_) => return Err("Tailscale does not answer".into()),
    };
    if !said.status.success() {
        let why = String::from_utf8_lossy(&said.stderr);
        return Err(format!("Tailscale says: {}", tail(why.trim())));
    }
    match said.stdout.trim_ascii() {
        b"" => Ok(Value::Null),
        text => serde_json::from_slice(text).map_err(|_| "Tailscale gave no usable answer".into()),
    }
}

fn tail(text: &str) -> &str {
    &text[text.ceil_char_boundary(text.len().saturating_sub(SAID))..]
}

/// The name this machine has for everybody, if nothing else uses the port.
async fn machine(program: &str, port: u16) -> Result<String, String> {
    let is = ask(program, &["status", "--json"]).await?;
    if is["BackendState"] != "Running" {
        return Err("Tailscale is not connected; run `tailscale up`".into());
    }
    let name = is["Self"]["DNSName"].as_str().unwrap_or_default();
    let name = name.trim_end_matches('.');
    if name.is_empty() {
        return Err("this machine has no name in Tailscale; turn on MagicDNS there".into());
    }
    // What the user made themselves stays as it is.
    if uses(&ask(program, &["funnel", "status", "--json"]).await?, port) {
        return Err(format!(
            "something else uses port {port} of Tailscale; end that, or set funnel to 443, 8443 or 10000"
        ));
    }
    Ok(name.into())
}

/// Whether an entry of any kind is for this port: `"443"` or `"name:443"`, also of a command that
/// runs in the foreground, which are listed one level deeper.
fn uses(config: &Value, port: u16) -> bool {
    let is = |key: &str| key.rsplit(':').next() == Some(&port.to_string());
    match config {
        Value::Object(all) => all.iter().any(|(key, value)| is(key) || uses(value, port)),
        _ => false,
    }
}

/// Keep it open until it is not wanted any more, or say why it ended.
async fn serve(
    tunnel: &Tunnel,
    program: &str,
    port: u16,
    at: SocketAddr,
    name: &str,
    want: &mut watch::Receiver<Want>,
) -> Result<(), String> {
    let (https, to) = (format!("--https={port}"), format!("http://{at}"));
    let args = [
        "-c",
        "exec \"$0\" \"$@\" 2>&1",
        program,
        "funnel",
        &https,
        &to,
    ];
    let env = process::base_env();
    let failed = |e: io::Error| format!("cannot run {program}: {e}");
    let started = process::command(Path::new("/bin/sh"), &args, Path::new("/"), &env);
    let mut child = started.and_then(|mut c| c.spawn()).map_err(failed)?;
    let guard = Guard::new(&child).map_err(failed)?;
    let address = match port {
        443 => format!("https://{name}"),
        port => format!("https://{name}:{port}"),
    };
    let ended = tokio::select! {
        why = follow(tunnel, &mut child, &address) => Err(why),
        _ = want.wait_for(|want| *want != Want::Open) => Ok(()),
    };
    guard.stop(Duration::ZERO, Duration::from_secs(2)).await;
    let _ = child.wait().await;
    ended
}

async fn follow(tunnel: &Tunnel, child: &mut Child, address: &str) -> String {
    drop(child.stdin.take());
    let mut lines = BufReader::new(child.stdout.take().expect("piped")).lines();
    let slow = tokio::time::sleep(OPENS);
    tokio::pin!(slow);
    let (mut said, mut open) = (String::new(), false);
    loop {
        let line = tokio::select! {
            line = lines.next_line() => line,
            () = &mut slow, if !open && !slow.is_elapsed() => {
                let why = format!("Tailscale did not open it yet: {}", tail(said.trim()));
                tunnel.public.send_replace(Some(Err(why)));
                continue;
            }
        };
        let Ok(Some(line)) = line else {
            return format!("Tailscale ended it: {}", tail(said.trim()));
        };
        said = format!("{} {}", tail(&said), line.trim());
        if !open && line.to_lowercase().contains("available on the internet") {
            open = true;
            tunnel.public.send_replace(Some(Ok(address.into())));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_port_of_the_user_is_seen_wherever_tailscale_lists_it() {
        let mine = json!({ "TCP": { "8443": { "HTTPS": true } },
            "Web": { "m.example.ts.net:8443": { "Handlers": { "/": { "Proxy": "http://127.0.0.1:443" } } } },
            "Foreground": { "abc": { "TCP": { "10000": { "HTTPS": true } } } } });
        assert!(uses(&mine, 8443) && uses(&mine, 10000) && !uses(&mine, 443));
        assert!(!uses(&Value::Null, 443));
    }
}
