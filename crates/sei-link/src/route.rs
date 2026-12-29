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

/// How long before the others the relay is asked that led to the Space last.
const AHEAD: Duration = Duration::from_secs(1);

/// How often a relay is asked for a Space that is silent.
const AGAIN: Duration = Duration::from_secs(1);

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
    /// The connection that there is, or a new one through the first relay that leads to the Space. The
    /// direct addresses are tried with each, and alone if there is no relay.
    pub(crate) async fn take(self, protocol: Protocol) -> Result<Connection, LinkError> {
        if let Some(over) = self.standing(protocol).await {
            return Ok(over);
        }
        let (peer, asked) = match &*self.relays {
            [] => (self.peer(None).await?, Vec::new()),
            [relay] => (self.peer(Some(relay)).await?, Vec::new()),
            _ => self.first_to_lead().await?,
        };
        // Of two that arrive, the later one would count there. Others can have found another relay.
        let to = data_encoding::HEXLOWER.encode(&self.host);
        let _turn = peer::turn(&self.key, format!("connect {to}")).await;
        if self.relays.len() > 1
            && let Some(over) = self.standing(protocol).await
        {
            return Ok(over);
        }
        if let Some(why) = refused_by_another(&asked, &peer) {
            return Err(LinkError::TurnedAway(why));
        }
        drop(asked);
        let over = peer.connection(&self.host, &self.direct, protocol).await?;
        if let Some(at) = peer.wanted() {
            LAST.lock().unwrap().insert(self.host, at.url.clone());
        }
        if protocol != Protocol::Pair {
            let told = peer.endpoint().home_relay_status();
            let (peer, over) = (Arc::downgrade(&peer), over.seen_from_afar());
            tokio::spawn(self.stand_by(peer, told, over));
        }
        Ok(over)
    }

    async fn standing(&self, protocol: Protocol) -> Option<Connection> {
        Peer::standing(&self.key, &self.relays, &self.host, protocol).await
    }

    /// See at all relays at once which one leads to the Space, or whether an address does. The one that
    /// did so last is asked a little earlier: mostly it does, and then nobody asks the others.
    ///
    /// Once a relay has decided something about this device, only what is found with that one counts.
    /// It leads nowhere any more, so that is a direct way. Gives all that were asked as well.
    async fn first_to_lead(&self) -> Result<(Arc<Peer>, Vec<Arc<Peer>>), LinkError> {
        let asked = Mutex::new(Vec::new());
        let last = LAST.lock().unwrap().get(&self.host).cloned();
        let mut order: Vec<_> = self.relays.iter().collect();
        order.sort_by_key(|relay| Some(&relay.url) != last.as_ref());
        let look = |relay| {
            let asked = &asked;
            let begun = move |peer: &Arc<Peer>| asked.lock().unwrap().push(peer.clone());
            async move { (relay, self.look(relay, &self.direct, begun).await) }
        };
        let mut others = order.split_off(1);
        let mut looks: FuturesUnordered<_> = order.into_iter().map(look).collect();
        let mut ahead = pin!(sleep(AHEAD));
        let mut failed: Vec<(&str, String)> = Vec::new();
        loop {
            tokio::select! {
                Some((relay, peer)) = looks.next() => match peer {
                    Err(LinkError::Unreachable(why)) => failed.push((&relay.url, why)),
                    // What a relay decided is not got around elsewhere.
                    Err(e) => return Err(e),
                    Ok((peer, probe)) => {
                        probe.close();
                        let asked = asked.lock().unwrap().clone();
                        if refused_by_another(&asked, &peer).is_none() {
                            return Ok((peer, asked));
                        }
                    }
                },
                () = &mut ahead, if !others.is_empty() => {
                    if asked.lock().unwrap().iter().any(|peer| decision(peer).is_some()) {
                        others.clear();
                    }
                }
                else => break,
            }
            looks.extend(others.drain(..).map(look));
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

    /// The library takes half a minute to give a connection up, and nothing is lost if it recovers.
    /// So this one ends only after the Space has answered anew, at one of its addresses or a relay.
    /// Whoever used it then comes again, and gets there.
    ///
    /// What a relay decides about this device ends it at once, unless it goes on directly or can do so
    /// at another address. Whoever used it hears that.
    async fn stand_by(
        self,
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
            // A relay can take long to fail, and none of them has a say about the other ways.
            let at_a_relay = async {
                match decided() {
                    Some(why) => Err(why),
                    None => self.at_a_relay().await,
                }
            };
            let (directly, at_a_relay) = (pin!(self.answers_directly()), pin!(at_a_relay));
            let found = match select(directly, at_a_relay).await {
                Either::Left((true, _)) => Ok(Found::Directly),
                Either::Left((false, at_a_relay)) => at_a_relay.await,
                Either::Right((through @ Ok(Found::Through(..)), _)) => through,
                Either::Right((other, directly)) => match directly.await {
                    true => Ok(Found::Directly),
                    false => other,
                },
            };
            // Its own relay may only have been silent. Then it hears from the Space with the next beat.
            if let Ok(Found::Through(url, _)) = &found
                && peer
                    .upgrade()
                    .and_then(|peer| peer.wanted().map(|at| at.url == *url))
                    == Some(true)
            {
                sleep(LISTEN).await;
            }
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

    /// The first relay that leads to the Space, or what one decided about this device. That can be the
    /// relay in use as well: a Space that was opened anew there knows nothing of an old connection.
    async fn at_a_relay(&self) -> Result<Found, String> {
        // A Space that opens its relays anew comes there while it is looked for. What was sent before
        // that is lost, and the library sends it again after 1, 3 and 7 s.
        let mut looks = Vec::new();
        for wait in (0..)
            .map(|n| AGAIN * n)
            .take_while(|wait| *wait < HEAD_START)
        {
            looks.extend(self.relays.iter().map(|relay| (wait, relay)));
        }
        let looks = looks.into_iter().map(|(wait, relay)| async move {
            let leads = async {
                sleep(wait).await;
                let (peer, probe) = self.look(relay, &[], |_| ()).await?;
                let leads = probe.comes_through(&relay.url).await;
                probe.close();
                Ok(leads.then(|| Found::Through(relay.url.clone(), peer)))
            };
            timeout(HEAD_START, leads).await
        });
        let mut looks: FuturesUnordered<_> = looks.collect();
        while let Some(found) = looks.next().await {
            match found {
                Ok(Ok(Some(found))) => return Ok(found),
                Ok(Err(LinkError::TurnedAway(why))) => return Err(why),
                _ => {}
            }
        }
        Ok(Found::Nothing)
    }

    /// The peer at `relay`, and what it reached the Space with, there or at one of the addresses `direct`.
    /// `begun` hears of the peer before it looks.
    async fn look(
        &self,
        relay: &Relay,
        direct: &[SocketAddr],
        begun: impl Fn(&Arc<Peer>),
    ) -> Result<(Arc<Peer>, Connection), LinkError> {
        let peer = self.peer(Some(relay)).await?;
        begun(&peer);
        // This protocol does nothing there by itself. A machine that runs Sessions would take the
        // place of the one that is there.
        match peer.probe(&self.host, direct).await {
            Ok(probe) => Ok((peer, probe)),
            Err(LinkError::Unreachable(why)) => {
                let decided = decision(&peer).map(LinkError::TurnedAway);
                Err(decided.unwrap_or(LinkError::Unreachable(why)))
            }
            Err(e) => Err(e),
        }
    }
}

/// What a relay decided about this device, other than the one of `peer`.
fn refused_by_another(asked: &[Arc<Peer>], peer: &Arc<Peer>) -> Option<String> {
    let mut others = asked.iter().filter(|one| !Arc::ptr_eq(one, peer));
    others.find_map(|one| decision(one))
}

/// What the relay of `peer` decided about this device, if it did.
pub(crate) fn decision(peer: &Peer) -> Option<String> {
    match peer.relay() {
        RelayState::Refused(why) if !may_go_elsewhere(&why) => Some(why),
        _ => None,
    }
}
