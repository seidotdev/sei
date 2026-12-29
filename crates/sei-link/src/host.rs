/*
 * Licensed to the Apache Software Foundation (ASF) under one
 * or more contributor license agreements.  See the NOTICE file
 * distributed with this work for additional information
 * regarding copyright ownership.  The ASF licenses this file
 * to you under the Apache License, Version 2.0 (the
 * "License"); you may not use this file except in compliance
 * with the License.  You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing,
 * software distributed under the License is distributed on an
 * "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
 * KIND, either express or implied.  See the License for the
 * specific language governing permissions and limitations
 * under the License.
 *
 * Source: https://github.com/apache/maka/blob/aefb39758f375844f7e1596a45becc546d7fd380/platform/remote-transport/src/host.rs
 * Modified by Sei.
 */

//! The Space's side of the connections: who gets in, for how long, and how fast somebody is out
//! again.
use crate::peer::{Class, Connection, Peer, Protocol, Stream, classed, error};
use iroh::endpoint::IncomingAddr;
use sei_types::error::{ErrorCode, SeiError};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv6Addr},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::watch,
    task::JoinSet,
    time::{Instant, sleep_until, timeout_at},
};

/// What a Space says about whoever holds a key.
pub enum Answer<A> {
    /// It is paired. When what it may do changes, it has to come again.
    Paired(A),
    /// Nobody knows it, so all it can do is pair.
    Unknown,
    /// It is told why, and need not come back.
    Refused(SeiError),
    /// That cannot be said now.
    Later,
}

/// A Space, for [`serve`].
pub trait Host: Send + Sync + 'static {
    type Access: PartialEq + Send;

    /// Who this is, by its key and what it wants. Asked again after each change.
    fn access(&self, who: &Connection) -> impl Future<Output = Answer<Self::Access>> + Send;

    /// Let a device use an invitation. When this takes too long the connection is closed under it,
    /// but what it began is not cut short.
    fn pair(&self, who: &Connection) -> impl Future<Output = ()> + Send;

    /// Serve one stream of a paired device to its end.
    fn stream(
        &self,
        from: &Connection,
        class: Class,
        stream: Stream,
    ) -> impl Future<Output = ()> + Send;
}

/// What those may take that are not known to be paired.
#[derive(Clone, Copy)]
pub struct Limits {
    /// Connections at once that have yet to say who they are, and as many again that pair.
    /// None counts as one: whoever comes is always let in.
    pub unknown: usize,
    /// Time for each, from its first packet.
    pub patience: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            unknown: 256,
            patience: Duration::from_secs(15),
        }
    }
}

/// Where a connection comes from: an address, the network of one for IPv6, where everybody has many,
/// or `None` for all that come through a relay, where a key costs nothing.
type Source = Option<IpAddr>;

fn source(at: &IncomingAddr) -> Source {
    let IncomingAddr::Ip(at) = at else {
        return None;
    };
    Some(match at.ip().to_canonical() {
        IpAddr::V6(at) => Ipv6Addr::from_bits(at.to_bits() >> 64 << 64).into(),
        at => at,
    })
}

/// So many connections at once. One more is always let in: strangers that hold every place would
/// keep the paired devices out. Whoever has the most then loses the one that is there for longest.
struct Places {
    most: usize,
    /// The oldest first. Each hears that it lost its place when its sender is dropped.
    held: Mutex<Vec<(Source, watch::Sender<()>)>>,
}

struct Place {
    lost: watch::Receiver<()>,
    of: Arc<Places>,
}

impl Places {
    fn new(most: usize) -> Arc<Self> {
        let held = Mutex::default();
        Arc::new(Self { most, held })
    }

    fn half_full(&self) -> bool {
        self.held.lock().unwrap().len() >= self.most / 2
    }

    fn take(self: &Arc<Self>, source: Source) -> Place {
        let mut held = self.held.lock().unwrap();
        if held.len() >= self.most {
            let mut has = HashMap::new();
            for (source, _) in held.iter() {
                *has.entry(*source).or_insert(0) += 1;
            }
            let most = has.values().max();
            if let Some(out) = (held.iter()).position(|(source, _)| has.get(source) == most) {
                held.remove(out);
            }
        }
        let (keep, lost) = watch::channel(());
        held.push((source, keep));
        Place {
            lost,
            of: self.clone(),
        }
    }
}

impl Place {
    async fn lost(&mut self) {
        while self.lost.changed().await.is_ok() {}
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut held = self.of.held.lock().unwrap();
        held.retain(|(_, keep)| !keep.subscribe().same_channel(&self.lost));
    }
}

/// Serve whoever connects to `peer`, until `closing` turns true or the peer is closed. Then nothing
/// new begins, and this returns once what had begun is done.
///
/// `changed` must be told after each change of what [`Host::access`] would answer.
pub async fn serve<H: Host>(
    peer: &Peer,
    host: Arc<H>,
    changed: watch::Receiver<()>,
    mut closing: watch::Receiver<bool>,
    limits: Limits,
) {
    let (unknown, pairing) = (Places::new(limits.unknown), Places::new(limits.unknown));
    let mut connections = JoinSet::new();
    let ends = closing.clone();
    loop {
        tokio::select! {
            biased;
            () = turned(&mut closing) => break,
            Some(_) = connections.join_next() => {}
            incoming = peer.accept() => {
                let Some(incoming) = incoming else { break };
                let at = incoming.remote_addr();
                // A false address costs its sender nothing. A true one can answer first.
                if unknown.half_full()
                    && matches!(at, IncomingAddr::Ip(_))
                    && !incoming.remote_addr_validated()
                {
                    let _ = incoming.retry();
                    continue;
                }
                let source = source(&at);
                let (mut place, pairing) = (unknown.take(source), pairing.clone());
                let deadline = Instant::now() + limits.patience;
                // Before it is asked who this is, so that no change after that is missed, not even
                // one during the handshake. Many changes are told as one, and never as none.
                let mut changed = changed.clone();
                changed.mark_unchanged();
                let (host, guests, mut ends) = (host.clone(), peer.guests(), ends.clone());
                connections.spawn(async move {
                    // Told so before it is let in, it comes again by itself, and nothing that it says
                    // is lost.
                    let enters = async {
                        if guests.sure().await {
                            incoming.refuse();
                            return None;
                        }
                        let _shaking = guests.clone().shakes();
                        incoming.await.ok()
                    };
                    let ended = async {
                        turned(&mut ends).await;
                        guests.finish().await;
                    };
                    let made = tokio::select! {
                        biased;
                        () = place.lost() => return,
                        // One that was given up in the middle would hold this up to the deadline.
                        () = ended => return,
                        made = timeout_at(deadline, enters) => made,
                    };
                    let Ok(Some(made)) = made else { return };
                    let Some(who) = Connection::accepted(made) else { return };
                    if *ends.borrow() {
                        return who.close();
                    }
                    // It may take its time, and must not do so in the way of a paired device.
                    if who.protocol() == Protocol::Pair {
                        place = pairing.take(source);
                    }
                    let over = async {
                        tokio::select! {
                            () = sleep_until(deadline) => {}
                            () = place.lost() => {}
                        }
                    };
                    // Before the host hears of it, which may begin work with it at once.
                    let Some(mut guest) = guests.enter() else {
                        return who.close();
                    };
                    if let Some(access) = meet(&*host, &who, over).await {
                        drop(place);
                        guest.mind(&who);
                        serve_paired(&host, &who, access, changed, ends).await;
                    }
                });
            }
        }
    }
    while connections.join_next().await.is_some() {}
}

/// Find out who it is, and be done with everybody who is not paired, at the latest when it is `over`.
async fn meet<H: Host>(
    host: &H,
    who: &Connection,
    over: impl Future<Output = ()>,
) -> Option<H::Access> {
    tokio::pin!(over);
    let answer = tokio::select! {
        answer = host.access(who) => answer,
        () = &mut over => Answer::Later,
    };
    match answer {
        Answer::Refused(why) => who.refuse(&why),
        Answer::Later => who.close(),
        _ if who.protocol() == Protocol::Pair => {
            let pairing = host.pair(who);
            tokio::pin!(pairing);
            tokio::select! {
                () = &mut pairing => {
                    // It leaves when it has the answer.
                    tokio::select! {
                        _ = who.closed() => {}
                        () = &mut over => {}
                    }
                    who.close();
                }
                () = &mut over => {
                    who.close();
                    pairing.await;
                }
            }
        }
        Answer::Paired(access) => return Some(access),
        Answer::Unknown => who.refuse(&stranger()),
    }
    None
}

fn stranger() -> SeiError {
    error(
        ErrorCode::Unauthorized,
        "the Space does not know this device; pair it",
    )
}

async fn serve_paired<H: Host>(
    host: &Arc<H>,
    who: &Connection,
    had: H::Access,
    mut changed: watch::Receiver<()>,
    mut closing: watch::Receiver<bool>,
) {
    let mut streams = JoinSet::new();
    let mut leaving = false;
    let confirm = who.confirm_access();
    tokio::pin!(confirm);
    let mut confirmed = false;
    loop {
        if leaving && streams.is_empty() {
            who.close();
            break;
        }
        tokio::select! {
            // Losing access goes before everything else, also while a stream is stuck.
            biased;
            told = changed.changed() => {
                let answer = match told {
                    Ok(()) => host.access(who).await,
                    Err(_) => Answer::Later,
                };
                match answer {
                    Answer::Paired(has) if has == had => continue,
                    Answer::Refused(why) => who.refuse(&why),
                    Answer::Unknown => who.refuse(&stranger()),
                    // What it follows may be beyond it now.
                    Answer::Paired(_) | Answer::Later => who.close(),
                }
                break;
            }
            () = turned(&mut closing), if !leaving => leaving = true,
            () = &mut confirm, if !confirmed && !leaving => confirmed = true,
            Some(_) = streams.join_next() => {}
            stream = who.next(), if !leaving => {
                let Some(stream) = stream else { break };
                let (host, who) = (host.clone(), who.clone());
                streams.spawn(async move {
                    if let Some((class, stream)) = classed(stream).await {
                        host.stream(&who, class, stream).await;
                    }
                });
            }
        }
    }
    // Its streams are dead. Each sees that by itself, and leaves nothing half done.
    while streams.join_next().await.is_some() {}
}

async fn turned(closing: &mut watch::Receiver<bool>) {
    let _ = closing.wait_for(|closing| *closing).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whoever_has_the_most_places_loses_the_oldest() {
        let at = |at: &str| source(&IncomingAddr::Ip(format!("{at}:1").parse().unwrap()));
        let relay = "https://relay.example".parse().unwrap();
        let endpoint_id = iroh::SecretKey::from_bytes(&[1; 32]).public();
        let relayed = source(&IncomingAddr::Relay {
            url: relay,
            endpoint_id,
        });
        let places = Places::new(6);
        let lost = |place: &Place| place.lost.has_changed().is_err();
        let one = places.take(at("192.0.2.1"));
        // Two addresses of one network, and one that is written in both ways.
        let net = ["[2001:db8::1]", "[2001:db8::2:0:0:1]"].map(|one| places.take(at(one)));
        let both = ["192.0.2.2", "[::ffff:192.0.2.2]"].map(|one| places.take(at(one)));
        let through = places.take(relayed);
        assert!(places.half_full());

        let next = places.take(at("192.0.2.3"));
        assert!(lost(&net[0]), "the oldest of those that have two");
        let last = places.take(relayed);
        assert!(lost(&both[0]) && !lost(&through));
        let stay = [&one, &net[1], &both[1], &through, &next, &last];
        assert!(!stay.into_iter().any(lost));
        // One that has lost its place gives up no other one.
        drop(net);
        drop(both);
        assert_eq!(places.held.lock().unwrap().len(), 4);
    }
}
