//! Which way leads to a Space: at one of its addresses, or through one of its relays.
use crate::{
    local::LinkError,
    peer::{self, Afar, Connection, Peer, Protocol, Relay, RelayState},
};
use futures_util::{
    StreamExt,
    future::{Either, select},
    stream::FuturesUnordered,
};
use iroh::{Watcher, endpoint::RelayStatus};
use sei_client_core::wire::{HEAD_START, LISTEN, SILENT, may_go_elsewhere};
use sei_crypto::PublicKey;
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    pin::pin,
    sync::{Arc, LazyLock, Mutex, Weak},
    time::Duration,
};
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep, timeout};

/// How long the way that was just tried stays open for whoever is to use it now.
const HANDOVER: Duration = Duration::from_secs(30);

/// Through which relay each Space was reached last.
// shortcut: only as long as the process runs. A command that starts while the first relay is gone
// looks there first, for a few seconds.
static LAST: LazyLock<Mutex<HashMap<PublicKey, String>>> = LazyLock::new(Mutex::default);

/// Another way than the one that is silent.
enum Found {
    Nothing,
    Directly,
    /// The relay, and the peer that is there.
    Through(String, Arc<Peer>),
}

/// Who looks for whom, and where.
pub(crate) struct Route {
    pub key: [u8; 32],
    pub host: PublicKey,
    pub direct: Vec<SocketAddr>,
    pub folder: Option<PathBuf>,
    pub relays: Vec<Relay>,
}

impl Route {
    /// The connection that there is, or a new one through the first relay that leads to the Space.
    /// They are tried one after the other: of two that arrive, the later one would count there. The
    /// direct addresses are tried with each, and alone if there is no relay.
    pub(crate) async fn take(self, protocol: Protocol) -> Result<Connection, LinkError> {
        let standing = Peer::standing(&self.key, &self.relays, &self.host, protocol);
        if let Some(over) = standing.await {
            return Ok(over);
        }
        let mut order: Vec<_> = self.relays.iter().map(Some).collect();
        let last = LAST.lock().unwrap().get(&self.host).cloned();
        order.sort_by_key(|relay| relay.map(|relay| &relay.url) != last.as_ref());
        if order.is_empty() {
            order.push(None);
        }
        let mut failed: Vec<(&str, String)> = Vec::new();
        for (n, relay) in order.iter().enumerate() {
            let peer = self.peer(*relay).await?;
            let at = relay.map_or("", |relay| &relay.url);
            let more = n + 1 < order.len();
            match self.dial(&peer, &self.direct, protocol, more).await {
                Ok(over) => {
                    if relay.is_some() {
                        LAST.lock().unwrap().insert(self.host, at.into());
                    }
                    if protocol != Protocol::Pair {
                        let (at, told) = (at.to_owned(), peer.endpoint().home_relay_status());
                        let (peer, over) = (Arc::downgrade(&peer), over.seen_from_afar());
                        tokio::spawn(self.stand_by(at, peer, told, over));
                    }
                    return Ok(over);
                }
                Err(LinkError::Unreachable(why)) if more && may_leave(&peer) => {
                    failed.push((at, why));
                }
                Err(LinkError::Unreachable(why)) => {
                    failed.push((at, why));
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        failed.dedup_by(|a, b| a.1 == b.1);
        Err(LinkError::Unreachable(match &*failed {
            [(_, why)] => why.clone(),
            all => {
                let all: Vec<_> = all.iter().map(|(at, why)| format!("{at}: {why}")).collect();
                all.join(". ")
            }
        }))
    }

    async fn peer(&self, relay: Option<&Relay>) -> Result<Arc<Peer>, LinkError> {
        let folder = self.folder.as_deref();
        Peer::shared_among(&self.key, folder, relay.cloned(), &self.relays).await
    }

    /// Reach the Space through the relay of `peer`, or directly. With `more` relays to try, one that
    /// fails or knows nothing of the Space is left at once, and one that is silent after a while.
    async fn dial(
        &self,
        peer: &Arc<Peer>,
        direct: &[SocketAddr],
        protocol: Protocol,
        more: bool,
    ) -> Result<Connection, LinkError> {
        let dial = peer.connection(&self.host, direct, protocol);
        if !more {
            return dial.await;
        }
        let late = tokio::select! {
            made = timeout(HEAD_START, dial) => match made {
                Ok(made) => return made,
                Err(_) => "it did not answer in time".to_owned(),
            },
            why = peer.relay_of_no_use(may_go_elsewhere) => why,
        };
        // Whatever the relay said tells more.
        Err(match peer.relay() {
            RelayState::Refused(why) => peer::turned_away(&why),
            _ => LinkError::Unreachable(late),
        })
    }

    /// The library takes half a minute to give a connection up, and nothing is lost if it recovers.
    /// So this one ends only after the Space has answered at one of its addresses or another relay.
    /// Whoever used it then comes again, and gets there.
    ///
    /// What a relay decides about this device ends it at once, unless it goes on directly or can do so
    /// at another address. Whoever used it hears that.
    async fn stand_by(
        self,
        at: String,
        peer: Weak<Peer>,
        mut told: impl Watcher<Value = Vec<RelayStatus>>,
        over: Afar,
    ) {
        let decided = || peer.upgrade().and_then(|peer| decision(&peer));
        let mut listen = interval_at(Instant::now() + LISTEN, LISTEN);
        listen.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let (mut before, mut silent) = (0, 0);
        loop {
            let look = tokio::select! {
                _ = listen.tick() => true,
                Ok(_) = told.updated() => false,
            };
            // It is asked for a sign of life all the time, also while nobody says anything.
            let Some(answers) = over.answers() else {
                return;
            };
            if look {
                silent = if answers == before { silent + 1 } else { 0 };
                before = answers;
            }
            if let Some(why) = decided()
                && over.is_at_relay()
            {
                return over.end(why);
            }
            if silent < SILENT {
                continue;
            }
            silent = 0;
            // A relay can take long to fail, and none of them has a say about the other ways.
            let elsewhere = async {
                match decided() {
                    Some(why) => Err(why),
                    None => self.elsewhere(&at).await,
                }
            };
            let (directly, elsewhere) = (pin!(self.answers_directly()), pin!(elsewhere));
            let found = match select(directly, elsewhere).await {
                Either::Left((true, _)) => Ok(Found::Directly),
                Either::Left((false, elsewhere)) => elsewhere.await,
                Either::Right((through @ Ok(Found::Through(..)), _)) => through,
                Either::Right((other, directly)) => match directly.await {
                    true => Ok(Found::Directly),
                    false => other,
                },
            };
            if over.answers() != Some(before) {
                continue;
            }
            match found {
                Ok(Found::Directly) => return over.close(),
                Ok(Found::Through(url, _peer)) if decided().is_none() => {
                    LAST.lock().unwrap().insert(self.host, url);
                    over.close();
                    sleep(HANDOVER).await;
                    return;
                }
                Ok(_) => {}
                Err(why) => return over.end(why),
            }
        }
    }

    /// Whether the Space answers at one of its addresses now.
    async fn answers_directly(&self) -> bool {
        let looks = self.direct.iter().map(|at| peer::answers(&self.host, *at));
        let mut looks: FuturesUnordered<_> = looks.collect();
        while let Some(answers) = looks.next().await {
            if answers {
                return true;
            }
        }
        false
    }

    /// The first relay but the one `at` that leads to the Space, or what one decided about this device.
    async fn elsewhere(&self, at: &str) -> Result<Found, String> {
        for relay in self.relays.iter().filter(|relay| relay.url != at) {
            let Ok(other) = self.peer(Some(relay)).await else {
                continue;
            };
            match self.leads(&other, &relay.url).await {
                Ok(true) => return Ok(Found::Through(relay.url.clone(), other)),
                Err(LinkError::TurnedAway(why)) => return Err(why),
                _ => {}
            }
        }
        Ok(Found::Nothing)
    }

    /// Whether the Space answers through the relay of `peer`, which is at `url`.
    async fn leads(&self, peer: &Arc<Peer>, url: &str) -> Result<bool, LinkError> {
        // This protocol does nothing there by itself. A machine that runs Sessions would take the
        // place of the one that is there.
        let probe = self.dial(peer, &[], Protocol::Pair, true).await?;
        let leads = probe.comes_through(url).await;
        probe.close();
        Ok(leads)
    }
}

/// Whether another relay may be tried after the one of `peer` did not lead to the Space.
fn may_leave(peer: &Peer) -> bool {
    decision(peer).is_none() && !peer.relay_taken()
}

/// What the relay of `peer` decided about this device, if it did.
pub(crate) fn decision(peer: &Peer) -> Option<String> {
    match peer.relay() {
        RelayState::Refused(why) if !may_go_elsewhere(&why) => Some(why),
        _ => None,
    }
}
