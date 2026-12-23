//! Tool servers that an editor on this machine lends a Bot for one message. The editor's gateway
//! says again and again that it is still there; when it stops, they are taken back. Nothing about
//! them is written down.
use super::*;
use crate::live::Lent;
use sei_types::id::QueueItemId;
use sei_worker::lent::Server;
use std::collections::{HashMap, HashSet};
use tokio::{sync::watch, time::Instant};

/// How long a loan lasts without a word from the editor.
const LEASE: Duration = Duration::from_secs(30);
const MOST_SERVERS: usize = 16;

struct Loan {
    lent: Lent,
    until: Instant,
    /// Dropped with the loan, which is what everybody sees.
    _open: watch::Sender<()>,
}

#[derive(Default)]
pub(super) struct Loans {
    loans: Mutex<HashMap<String, Loan>>,
    /// What each loan is for, until that input's turn starts.
    pub items: tokio::sync::Mutex<HashMap<QueueItemId, String>>,
}

fn over() -> SeiError {
    error(
        ErrorCode::Conflict,
        "these tools were taken back, because the editor was silent for too long",
    )
}

impl Loans {
    /// Keep what `servers` need until nobody asks for it any more.
    fn lend(self: &Arc<Self>, servers: Vec<Server>) -> String {
        let (open, over) = watch::channel(());
        let loan = Loan {
            lent: Lent { servers, over },
            until: Instant::now() + LEASE,
            _open: open,
        };
        let lease = uuid::Uuid::new_v4().to_string();
        self.loans.lock().unwrap().insert(lease.clone(), loan);
        tokio::spawn(self.clone().watch_over(lease.clone()));
        lease
    }

    async fn watch_over(self: Arc<Self>, lease: String) {
        loop {
            let until = match self.loans.lock().unwrap().get(&lease) {
                Some(loan) => loan.until,
                None => break,
            };
            if until <= Instant::now() {
                self.end(&lease);
                break;
            }
            tokio::time::sleep_until(until).await;
        }
        self.items.lock().await.retain(|_, of| *of != lease);
    }

    fn renew(&self, lease: &str) -> Result<(), SeiError> {
        let mut loans = self.loans.lock().unwrap();
        loans.get_mut(lease).ok_or_else(over)?.until = Instant::now() + LEASE;
        Ok(())
    }

    /// The loan that a request names, if it is a request that may use one.
    pub fn known(&self, caller: Caller, lease: &str) -> Result<String, SeiError> {
        if !matches!(caller, Caller::Local(_)) {
            return Err(error(
                ErrorCode::ScopeForbidden,
                "tools can only be lent on the Space's own machine",
            ));
        }
        let known = self.loans.lock().unwrap().contains_key(lease);
        known.then(|| lease.to_owned()).ok_or_else(over)
    }

    pub async fn of(&self, item: QueueItemId) -> Option<Lent> {
        let lease = self.items.lock().await.remove(&item)?;
        Some(self.loans.lock().unwrap().get(&lease)?.lent.clone())
    }

    fn end(&self, lease: &str) -> bool {
        self.loans.lock().unwrap().remove(lease).is_some()
    }
}

fn lease(params: &Value) -> &str {
    params["lease"].as_str().unwrap_or_default()
}

pub(super) fn attach(shared: &View, params: &Value) -> Result<Value, SeiError> {
    let invalid = |message: &str| error(ErrorCode::InvalidParams, message);
    let servers: Vec<Server> = serde_json::from_value(params["servers"].clone()).map_err(|_| {
        invalid("only tool servers that run as a program on this machine can be lent")
    })?;
    let plain = |name: &str| {
        let fits = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
        (1..=64).contains(&name.len()) && name.chars().all(fits)
    };
    let names: HashSet<_> = servers.iter().map(|s| s.name.as_str()).collect();
    if !(1..=MOST_SERVERS).contains(&servers.len()) || names.len() != servers.len() {
        return Err(invalid(
            "lend 1 to 16 tool servers, each with a name of its own",
        ));
    }
    if !names.into_iter().all(plain) {
        return Err(invalid(
            "a tool server's name has up to 64 letters, digits, dots, dashes and underscores",
        ));
    }
    if servers
        .iter()
        .any(|s| s.command.is_empty() || !s.cwd.is_dir())
    {
        return Err(invalid(
            "a tool server needs a command, and a folder that exists",
        ));
    }
    let lease = shared.loans.lend(servers);
    Ok(json!({ "lease": lease, "seconds": LEASE.as_secs() }))
}

pub(super) fn renew(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    shared.loans.renew(lease(params))?;
    Ok(json!({ "seconds": LEASE.as_secs() }))
}

pub(super) fn detach(shared: &Shared, params: &Value) -> Value {
    json!({ "detached": shared.loans.end(lease(params)) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_loan_lasts_only_while_the_editor_says_so() {
        let loans = Arc::<Loans>::default();
        let (kept, left) = (loans.lend(Vec::new()), loans.lend(Vec::new()));
        let item = "que_01KD0000000000000000000001".parse().unwrap();
        loans.items.lock().await.insert(item, left.clone());
        let over = |lease: &str| loans.known(Caller::Local(0), lease).is_err();
        for _ in 0..4 {
            tokio::time::sleep(LEASE / 2 + Duration::from_secs(1)).await;
            loans.renew(&kept).unwrap();
        }
        assert!(!over(&kept) && over(&left));
        assert!(
            loans.renew(&left).is_err(),
            "what is over does not come back"
        );
        assert!(loans.of(item).await.is_none());
        assert!(loans.items.lock().await.is_empty(), "nothing piles up");
        let device = "dev_01KD0000000000000000000001".parse().unwrap();
        assert!(loans.known(Caller::Device(device), &kept).is_err());
        tokio::time::sleep(LEASE + Duration::from_secs(1)).await;
        assert!(over(&kept));
    }
}
