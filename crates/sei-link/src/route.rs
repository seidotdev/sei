//! Which way leads to a Space: at one of its addresses, or through one of its relays.
use crate::{
    local::LinkError,
    peer::{self, Afar, Connection, Peer, Protocol, Relay, RelayState},
};
use futures_util::{
    StreamExt,
    future::{BoxFuture, Either, select},
    stream::FuturesUnordered,
};
use iroh::Watcher;
use sei_client_core::wire::{HEAD_START, LISTEN, SILENT, may_go_elsewhere};
use sei_crypto::PublicKey;
use std::{
    collections::{HashMap, HashSet},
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

/// The Spaces that a direct way led to. Where there never was one, no other relay is asked for it.
static NEAR: LazyLock<Mutex<HashSet<PublicKey>>> = LazyLock::new(Mutex::default);

/// Why a relay turned a device away from a Space, by the public keys of both and the address of the
/// relay, if it did not say until when. A connection that goes on directly outlives the peer that heard it, and what comes after it
/// must not get around that. Another grant makes it another relay.
type Said = HashMap<(PublicKey, PublicKey, String), (Relay, String)>;
static SAID: LazyLock<Mutex<Said>> = LazyLock::new(Mutex::default);

/// After how many times [`LISTEN`] without a direct way it is looked for one at the other relays. From
/// then on it waits twice as long each time.
const RELAYED: u32 = 2;

/// Another way than the one that is silent.
enum Found {
    Nothing,
    Directly,
    /// The relay, and the peer that is there.
    Through(String, Arc<Peer>),
}

/// A direct connection through another relay, or what such a relay decided about this device.
type Elsewhere = Result<Option<(Arc<Peer>, Connection)>, String>;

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
        loop {
            if let Some(over) = self.standing(protocol).await {
                return Ok(over);
            }
            let asked = Mutex::new(Vec::new());
            let peer = match &*self.relays {
                [] => self.peer(None).await?,
                [relay] => self.peer(Some(relay)).await?,
                _ => self.first_to_lead(&asked).await?,
            };
            // Of two that arrive, the later one would count there. Others can have found another relay.
            let to = data_encoding::HEXLOWER.encode(&self.host);
            let _turn = peer::turn(&self.key, format!("connect {to}")).await;
            // Dropping a probe does not stop its endpoint from hearing the answer.
            // Check all of them after waiting for the lock and again after the handshake.
            let asked = asked.into_inner().unwrap();
            let remember = || {
                for one in &asked {
                    self.decided(one);
                }
            };
            remember();
            if let Some(over) = self.standing(protocol).await {
                return Ok(over);
            }
            if self.decided(&peer).is_some() && !self.refuses(&peer) {
                continue;
            }
            // Keep the new connection private until a concurrent caller may safely reuse it.
            let made = peer.find(&self.host, &self.direct, protocol, true).await;
            remember();
            if let Err(LinkError::TurnedAway(why)) = &made
                && let Some(at) = peer.wanted()
            {
                self.note(at, why);
            }
            let over = made?;
            if self.ends(&peer, &over).await {
                continue;
            }
            peer.keep(&over);
            if let Some(at) = peer.wanted() {
                LAST.lock().unwrap().insert(self.host, at.url.clone());
            }
            if protocol != Protocol::Pair {
                let afar = over.seen_from_afar();
                tokio::spawn(self.stand_by(Arc::downgrade(&peer), afar, protocol));
            }
            return Ok(over);
        }
    }

    async fn standing(&self, protocol: Protocol) -> Option<Connection> {
        let over = Peer::standing(&self.key, &self.relays, &self.host, protocol).await?;
        let peer = over.through()?.clone();
        (!self.ends(&peer, &over).await).then_some(over)
    }

    /// End a connection that is not known to be direct if one of the relays refused this device. Nobody
    /// is to use it.
    async fn ends(&self, peer: &Peer, over: &Connection) -> bool {
        if self.decided(peer).is_none() {
            return false;
        }
        let why = self.stops(peer, over.selected_path().await.map(|at| at.is_ip()));
        why.map(|why| over.seen_from_afar().end(why)).is_some()
    }

    /// What a relay decided that stops a connection of `peer`. `None` for `directly` if nobody knows.
    fn stops(&self, peer: &Peer, directly: Option<bool>) -> Option<String> {
        if directly == Some(true) {
            return None;
        }
        // It got through there. The library can take long to say so.
        if let (Some(false), None, Some(relay)) = (directly, decision(peer), peer.wanted()) {
            self.forget(relay);
        }
        self.decided(peer)
    }

    /// Whether the relay of `peer` itself refused this device, so that it only goes directly.
    fn refuses(&self, peer: &Peer) -> bool {
        let refused = |relay| self.refused_at(relay).is_some();
        decision(peer).is_some() || peer.wanted().is_some_and(refused)
    }

    /// See at all relays at once which one leads to the Space, or whether an address does. The one that
    /// did so last is asked a little earlier: mostly it does, and then nobody asks the others.
    ///
    /// Keep the peers until the business connection starts. A peer can hear a refusal long before
    /// its probe returns, while it is still trying direct addresses.
    async fn first_to_lead(&self, asked: &Mutex<Vec<Arc<Peer>>>) -> Result<Arc<Peer>, LinkError> {
        let last = LAST.lock().unwrap().get(&self.host).cloned();
        let mut order: Vec<_> = self.relays.iter().collect();
        // What one of them decided still counts, and with that one only the direct way is left.
        let refused = |relay: &&Relay| self.refused_at(relay).is_some();
        let refused: Vec<_> = order.iter().copied().filter(refused).collect();
        if !refused.is_empty() {
            order = refused;
        }
        order.sort_by_key(|relay| Some(&relay.url) != last.as_ref());
        let remember = |peer: &Arc<Peer>| asked.lock().unwrap().push(peer.clone());
        let look = |relay| async move { (relay, self.look(relay, &self.direct, remember).await) };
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
                        if refused_by_another(&asked.lock().unwrap(), &peer).is_none() {
                            return Ok(peer);
                        }
                    }
                },
                () = &mut ahead, if !others.is_empty() => {}
                else => break,
            }
            if !others.is_empty()
                && asked
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|peer| decision(peer).is_some())
            {
                others.clear();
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

    /// What `relay` decided about this device, if that still counts.
    fn refused_at(&self, relay: &Relay) -> Option<String> {
        let to = (peer::public(&self.key), self.host, relay.url.clone());
        let said = SAID.lock().unwrap().get(&to).cloned();
        let said = said.filter(|(at, _)| at == relay).map(|(_, why)| why);
        peer::decided_before(&self.key, relay).or(said)
    }

    /// Remember that `relay` refused this device, unless it said until when: that is known already.
    fn note(&self, relay: &Relay, why: &str) {
        if peer::decided_before(&self.key, relay).is_none() {
            let to = (peer::public(&self.key), self.host, relay.url.clone());
            let said = (relay.clone(), why.to_owned());
            SAID.lock().unwrap().insert(to, said);
        }
    }

    /// `relay` lets this device in now.
    fn forget(&self, relay: &Relay) {
        let to = (peer::public(&self.key), self.host, relay.url.clone());
        let mut said = SAID.lock().unwrap();
        if said.get(&to).is_some_and(|(at, _)| at == relay) {
            said.remove(&to);
        }
    }

    /// What the relay of `peer` decided about this device, or else another one. It is remembered for
    /// those who come later, until that relay lets this device in.
    fn decided(&self, peer: &Peer) -> Option<String> {
        let why = decision(peer);
        if let Some(relay) = peer.wanted() {
            if let Some(why) = &why {
                self.note(relay, why);
            } else if peer.relay() == RelayState::Connected {
                self.forget(relay);
            }
        }
        why.or_else(|| self.relays.iter().find_map(|relay| self.refused_at(relay)))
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
    ///
    /// One that lost its direct way ends when there is a direct one at another relay, which is then
    /// there for whoever used it.
    async fn stand_by(self, mut peer: Weak<Peer>, mut over: Afar, protocol: Protocol) {
        let decided = |peer: &Weak<Peer>| peer.upgrade().and_then(|peer| self.decided(&peer));
        let watch = |peer: &Weak<Peer>| Some(peer.upgrade()?.endpoint().home_relay_status());
        let Some(mut told) = watch(&peer) else { return };
        let mut listen = interval_at(Instant::now() + LISTEN, LISTEN);
        listen.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let (mut before, mut silent) = (0, 0);
        let (mut relayed, mut next) = (0, RELAYED);
        let mut elsewhere: Option<BoxFuture<Elsewhere>> = None;
        loop {
            let mut found: Option<Elsewhere> = None;
            let look = tokio::select! {
                _ = listen.tick() => true,
                Ok(_) = told.updated() => false,
                Some(way) = async { Some(elsewhere.as_mut()?.await) } => {
                    elsewhere = None;
                    found = Some(way);
                    false
                }
            };
            // It is asked for a sign of life all the time, also while nobody says anything.
            let Some(answers) = over.answers() else {
                return;
            };
            if look {
                silent = if answers == before { silent + 1 } else { 0 };
                before = answers;
            }
            let path = over.selected_path();
            let direct = path.as_ref().is_some_and(|at| at.is_ip());
            if let Some(why) = decided(&peer).filter(|_| !direct) {
                return over.end(why);
            }
            if look && direct {
                NEAR.lock().unwrap().insert(self.host);
                (relayed, next) = (0, RELAYED);
            } else if look
                && path.is_some_and(|at| at.is_relay())
                && silent == 0
                && NEAR.lock().unwrap().contains(&self.host)
            {
                relayed += 1;
                if relayed >= next && elsewhere.is_none() {
                    next = relayed * 2;
                    let used = peer.upgrade().and_then(|peer| peer.wanted().cloned());
                    let way = self.directly_elsewhere(used, protocol);
                    elsewhere = Some(Box::pin(way));
                }
            }
            if let Some(Ok(Some((there, new)))) = found {
                // Whoever comes anew at the same time makes no second one.
                let to = data_encoding::HEXLOWER.encode(&self.host);
                let _turn = peer::turn(&self.key, format!("connect {to}")).await;
                // Also if it is not used: nobody else would know.
                let refused = self.decided(&there);
                if !over.selected_path().is_some_and(|at| at.is_relay()) || over.answers().is_none()
                {
                    continue;
                }
                if let Some(why) = decided(&peer).or(refused) {
                    return over.end(why);
                }
                if new.is_closed() || !new.is_direct() {
                    continue;
                }
                let Some(used) = there.wanted() else { continue };
                LAST.lock().unwrap().insert(self.host, used.url.clone());
                there.keep(&new);
                over.close();
                (peer, over) = (Arc::downgrade(&there), new.seen_from_afar());
                told = there.endpoint().home_relay_status();
                (before, silent, relayed, next) = (0, 0, 0, RELAYED);
                tokio::spawn(async move {
                    sleep(HANDOVER).await;
                    drop((there, new));
                });
                continue;
            }
            if silent < SILENT {
                continue;
            }
            elsewhere = None;
            // A relay can take long to fail, and none of them has a say about the other ways.
            let at_a_relay = async {
                match decided(&peer) {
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
                Ok(Found::Through(url, _peer)) if decided(&peer).is_none() => {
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

    /// A connection for `protocol` that is direct, made through another relay than the one that is
    /// `used`, or what such a relay decided about this device. A Space does not open itself anew under
    /// those it serves, so one of its endpoints can have a wrong public address for long while the
    /// other one has the right one. It does once they have left.
    async fn directly_elsewhere(&self, used: Option<Relay>, protocol: Protocol) -> Elsewhere {
        let Some(used) = used else { return Ok(None) };
        let looks = self.relays.iter().filter(|relay| relay.url != used.url);
        let looks = looks.map(|relay| async {
            let direct = async {
                let peer = self.peer(Some(relay)).await?;
                let mut told = peer.endpoint().home_relay_status();
                let connect = async {
                    let probe = peer.probe(&self.host, &[]).await?;
                    probe.becomes_direct().await;
                    // Keep the probe until the business connection is admitted.
                    let new = peer.candidate(&self.host, protocol).await?;
                    probe.close();
                    Ok((peer.clone(), new))
                };
                tokio::pin!(connect);
                // A relay can refuse while the Space is still checking access.
                loop {
                    if let Some(why) = self.decided(&peer) {
                        return Err(LinkError::TurnedAway(why));
                    }
                    tokio::select! {
                        biased;
                        Ok(_) = told.updated() => {}
                        made = &mut connect => {
                            if let Err(LinkError::TurnedAway(why)) = &made {
                                self.note(relay, why);
                            }
                            return made;
                        }
                    }
                }
            };
            match timeout(HEAD_START + LISTEN, direct).await {
                Ok(Err(LinkError::TurnedAway(why))) => Err(why),
                Ok(Ok(new)) => Ok(Some(new)),
                _ => Ok(None),
            }
        });
        let mut looks: FuturesUnordered<_> = looks.collect();
        while let Some(found) = looks.next().await {
            if !matches!(found, Ok(None)) {
                return found;
            }
        }
        Ok(None)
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
        let probe = peer.probe(&self.host, direct).await;
        self.decided(&peer);
        if let Err(LinkError::TurnedAway(why)) = &probe {
            self.note(relay, why);
        }
        match probe {
            Ok(probe) => Ok((peer, probe)),
            Err(LinkError::Unreachable(why)) => {
                let decided = decision(&peer).map(LinkError::TurnedAway);
                Err(decided.unwrap_or(LinkError::Unreachable(why)))
            }
            Err(e) => Err(e),
        }
    }
}

/// A peer whose own relay refused can still reach the Space directly, even if both refused.
fn refused_by_another(asked: &[Arc<Peer>], peer: &Arc<Peer>) -> Option<String> {
    let mut others = asked.iter().filter(|one| !Arc::ptr_eq(one, peer));
    others
        .find_map(|one| decision(one))
        .filter(|_| decision(peer).is_none())
}

/// What the relay of `peer` decided about this device, if it did.
pub(crate) fn decision(peer: &Peer) -> Option<String> {
    match peer.relay() {
        RelayState::Refused(why) if !may_go_elsewhere(&why) => Some(why),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        host::{self, Answer, Host, Limits},
        peer::{Class, Stream},
    };
    use iroh_relay::server::{
        Access, AccessControl, ClientRequest, RelayConfig, RelayUrls, Server, ServerConfig,
    };
    use tokio::sync::watch;

    /// Lets everybody in, and notes what for.
    #[derive(Default)]
    struct Open(Mutex<Vec<Protocol>>);

    impl Host for Open {
        type Access = ();

        async fn access(&self, who: &Connection) -> Answer<()> {
            self.0.lock().unwrap().push(who.protocol());
            Answer::Paired(())
        }

        async fn pair(&self, _: &Connection) {}

        async fn stream(&self, _: &Connection, _: Class, _: Stream) {}
    }

    /// Lets nobody use a relay.
    #[derive(Debug)]
    struct Shut;

    impl AccessControl for Shut {
        async fn on_connect(&self, _: &ClientRequest) -> Access {
            Access::Deny {
                reason: Some("bad-grant".into()),
            }
        }
    }

    /// A Space at the first of two relays, and at the second one nobody.
    struct Split {
        key: [u8; 32],
        host: PublicKey,
        direct: Vec<SocketAddr>,
        relays: Vec<Relay>,
        space: Arc<Open>,
        _running: (Server, watch::Sender<()>, watch::Sender<bool>),
    }

    impl Split {
        async fn new(listen: &[SocketAddr]) -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let mut relay = RelayConfig::from_http_listener(listener).unwrap();
            relay.relay_urls = Some(RelayUrls::new([url.parse().unwrap()]).unwrap());
            let mut config = ServerConfig::default();
            config.relay = Some(relay);
            let server = Server::spawn(config).await.unwrap();
            let relays = vec![
                Relay::new(url, None),
                Relay::new("http://127.0.0.1:9".into(), None),
            ];
            let [key, own] = [(); 2].map(|()| iroh::SecretKey::generate().to_bytes());
            let peer = Peer::bind(&own, Some(listen), Some(&relays[0]), true)
                .await
                .unwrap();
            assert_eq!(peer.relay_answer().await, RelayState::Connected);
            let direct = match listen {
                [] => Vec::new(),
                _ => peer.addresses().await,
            };
            let (host, space) = (peer.key(), Arc::new(Open::default()));
            let (told, closing) = (watch::Sender::new(()), watch::Sender::new(false));
            let (serves, changed, closes) = (space.clone(), told.subscribe(), closing.subscribe());
            tokio::spawn(async move {
                host::serve(&peer, serves, changed, closes, Limits::default()).await;
            });
            let _running = (server, told, closing);
            Self {
                key,
                host,
                direct,
                relays,
                space,
                _running,
            }
        }

        fn route(&self) -> Route {
            Route {
                key: self.key,
                host: self.host,
                direct: self.direct.clone(),
                folder: None,
                relays: self.relays.clone(),
            }
        }

        fn came(&self, what: Protocol) -> usize {
            self.space
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|one| **one == what)
                .count()
        }

        /// Nobody answers at the relay that refused, so that takes long.
        async fn gets_in(&self, protocol: Protocol) -> bool {
            let took = timeout(Duration::from_secs(3), self.route().take(protocol)).await;
            matches!(took, Ok(Ok(_)))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_refusal_heard_by_another_dial_counts_for_one_that_waits_for_its_turn() {
        let split = Split::new(&[]).await;
        let to = data_encoding::HEXLOWER.encode(&split.host);
        let turn = peer::turn(&split.key, format!("connect {to}")).await;
        let refused = async {
            while split.came(Protocol::Pair) == 0 {
                sleep(Duration::from_millis(5)).await;
            }
            // It has heard that the first relay leads there.
            sleep(Duration::from_millis(300)).await;
            split.route().note(&split.relays[1], "bad-grant");
            drop(turn);
        };
        let (got_in, ()) = timeout(HEAD_START, async {
            tokio::join!(split.gets_in(Protocol::Client), refused)
        })
        .await
        .expect("the Pair probe did not arrive in time");
        assert!(!got_in);
        assert_eq!(split.came(Protocol::Client), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_connection_at_a_relay_is_not_used_again_once_another_relay_refused() {
        let split = Split::new(&[]).await;
        let over = split.route().take(Protocol::Client).await.unwrap();
        split.route().note(&split.relays[1], "bad-grant");
        assert!(!split.gets_in(Protocol::Client).await);
        assert_eq!(split.came(Protocol::Client), 1);
        // The first one refused too, and lets this device in again. The other one has not.
        split.route().note(&split.relays[0], "bad-grant");
        assert!(!split.gets_in(Protocol::Client).await);
        assert_eq!(split.came(Protocol::Client), 1);
        assert!(matches!(over.closed().await, LinkError::TurnedAway(why) if why == "bad-grant"));
    }

    /// The relay that was asked first refuses only after the other one led there. Somebody else has made
    /// a connection there by then.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_refusal_that_came_late_counts_for_a_connection_that_somebody_else_made() {
        let mut split = Split::new(&[]).await;
        let slow = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", slow.local_addr().unwrap());
        split.relays.insert(0, Relay::new(url, None));
        split.relays.truncate(2);
        let to = data_encoding::HEXLOWER.encode(&split.host);
        let turn = peer::turn(&split.key, format!("connect {to}")).await;
        let refused = async {
            while split.came(Protocol::Pair) == 0 {
                sleep(Duration::from_millis(5)).await;
            }
            sleep(Duration::from_millis(300)).await;
            let [slowly, there] = &split.relays[..] else {
                unreachable!()
            };
            let made = split.route().peer(Some(there)).await.unwrap();
            let made = made.connection(&split.host, &[], Protocol::Client).await;
            let mut relay = RelayConfig::from_http_listener(slow).unwrap();
            relay.relay_urls = Some(RelayUrls::new([slowly.url.parse().unwrap()]).unwrap());
            relay.access = Arc::new(Shut);
            let mut config = ServerConfig::default();
            config.relay = Some(relay);
            let server = Server::spawn(config).await.unwrap();
            let asked = split.route().peer(Some(slowly)).await.unwrap();
            while decision(&asked).is_none() {
                sleep(Duration::from_millis(5)).await;
            }
            drop((asked, turn));
            (made.unwrap(), server)
        };
        let both = async { tokio::join!(split.route().take(Protocol::Client), refused) };
        let (got_in, (made, _server)) = timeout(Duration::from_secs(20), both).await.unwrap();
        let said = got_in.map(drop);
        assert!(
            matches!(&said, Err(LinkError::TurnedAway(why)) if why == "bad-grant"),
            "{said:?}"
        );
        assert!(made.is_closed());
        assert_eq!(split.came(Protocol::Client), 1);
    }

    /// A connection can be so new that the library has not chosen its way. That says nothing about the
    /// relay either.
    #[tokio::test]
    async fn a_connection_whose_way_is_not_known_is_stopped_and_the_refusal_stays() {
        let split = Split::new(&[]).await;
        let (route, relay) = (split.route(), &split.relays[1]);
        let peer = route.peer(Some(relay)).await.unwrap();
        route.note(relay, "bad-grant");
        assert_eq!(route.stops(&peer, Some(true)), None);
        for _ in 0..2 {
            assert_eq!(route.stops(&peer, None).as_deref(), Some("bad-grant"));
        }
        // That one came through this relay.
        assert_eq!(route.stops(&peer, Some(false)), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_refusal_leaves_the_direct_way_open() {
        let split = Split::new(&["127.0.0.1:0".parse().unwrap()]).await;
        split.route().note(&split.relays[1], "bad-grant");
        let over = split.route().take(Protocol::Client).await.unwrap();
        assert!(over.selected_path().await.is_some_and(|at| at.is_ip()));
        let again = split.route().take(Protocol::Client).await.unwrap();
        assert!(again.is(&over));
    }
}
