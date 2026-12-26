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
use sei_types::error::{ErrorCode, SeiError};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{Semaphore, watch},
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
    /// Connections at once.
    pub unknown: usize,
    /// Time for each, from its first packet.
    pub patience: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            unknown: 64,
            patience: Duration::from_secs(15),
        }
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
    let unknown = Arc::new(Semaphore::new(limits.unknown));
    let mut connections = JoinSet::new();
    let ends = closing.clone();
    loop {
        tokio::select! {
            biased;
            () = turned(&mut closing) => break,
            Some(_) = connections.join_next() => {}
            incoming = peer.accept() => {
                let Some(incoming) = incoming else { break };
                let Ok(slot) = unknown.clone().try_acquire_owned() else {
                    incoming.refuse();
                    continue;
                };
                let deadline = Instant::now() + limits.patience;
                // Before it is asked who this is, so that no change after that is missed, not even
                // one during the handshake. Many changes are told as one, and never as none.
                let mut changed = changed.clone();
                changed.mark_unchanged();
                let (host, mut ends) = (host.clone(), ends.clone());
                connections.spawn(async move {
                    let made = tokio::select! {
                        made = timeout_at(deadline, incoming) => made,
                        // One that was given up in the middle would hold this up to the deadline.
                        () = turned(&mut ends) => return,
                    };
                    if let Ok(Ok(made)) = made
                        && let Some(who) = Connection::accepted(made)
                        && let Some(access) = meet(&*host, &who, deadline).await
                    {
                        drop(slot);
                        serve_paired(&host, &who, access, changed, ends).await;
                    }
                });
            }
        }
    }
    while connections.join_next().await.is_some() {}
}

/// Find out who it is, and be done with everybody who is not paired.
async fn meet<H: Host>(host: &H, who: &Connection, deadline: Instant) -> Option<H::Access> {
    match timeout_at(deadline, host.access(who)).await {
        Ok(Answer::Refused(why)) => who.refuse(&why),
        Ok(Answer::Later) | Err(_) => who.close(),
        Ok(_) if who.protocol() == Protocol::Pair => {
            let pairing = host.pair(who);
            tokio::pin!(pairing);
            tokio::select! {
                () = &mut pairing => {
                    // It leaves when it has the answer.
                    let _ = timeout_at(deadline, who.closed()).await;
                    who.close();
                }
                () = sleep_until(deadline) => {
                    who.close();
                    pairing.await;
                }
            }
        }
        Ok(Answer::Paired(access)) => return Some(access),
        Ok(Answer::Unknown) => who.refuse(&stranger()),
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
