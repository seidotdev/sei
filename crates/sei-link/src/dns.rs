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
 * Source: https://github.com/apache/maka/blob/aefb39758f375844f7e1596a45becc546d7fd380/platform/remote-transport/src/dns.rs
 * Modified by Sei.
 */

//! Names of relays, looked up by the operating system. A phone gives its name servers to nobody else.
use futures_util::future::{BoxFuture, FutureExt, Shared, WeakShared};
use iroh::dns::{BoxIter, DnsError, Resolver, TxtRecordData};
use n0_error::{AnyError, e};
use std::{
    fmt, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};

/// How long, and how often, a relay that was found before is looked for: a little less than the library
/// waits, so that it hears why. After each failure it waits twice as long before it tries again, up to 16
/// seconds, and goes on waiting when the network is back.
const PATIENCE: Duration = Duration::from_millis(2_500);
const AGAIN: Duration = Duration::from_millis(250);

type Lookup = BoxFuture<'static, Result<Vec<IpAddr>, Arc<io::Error>>>;
type Answer<T> = BoxFuture<'static, Result<BoxIter<T>, DnsError>>;

pub(crate) struct SystemResolver {
    /// Whether a name is not to be looked up now, which keeps the library from connecting there.
    shut: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    // iroh requests A and AAAA separately; getaddrinfo already resolves both.
    in_flight: Mutex<Option<(String, WeakShared<Lookup>)>>,
    /// Whether the relay was found before. There is one for each endpoint.
    found: Arc<AtomicBool>,
}

impl fmt::Debug for SystemResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SystemResolver")
    }
}

impl SystemResolver {
    pub(crate) fn new(shut: Arc<dyn Fn(&str) -> bool + Send + Sync>) -> Self {
        Self {
            shut,
            in_flight: Mutex::default(),
            found: Arc::default(),
        }
    }

    fn lookup(&self, host: String) -> Shared<Lookup> {
        let mut slot = self.in_flight.lock().unwrap();
        if let Some((name, pending)) = &*slot
            && name == &host
            && let Some(lookup) = pending.upgrade()
        {
            return lookup;
        }
        let name = host.clone();
        let found = self.found.clone();
        let lookup = async move {
            let look = || tokio::net::lookup_host((host.as_str(), 0));
            let addresses = patiently(&found, look).await.map_err(Arc::new)?;
            Ok(addresses.map(|addr| addr.ip()).collect())
        }
        .boxed()
        .shared();
        *slot = lookup.downgrade().map(|weak| (name, weak));
        lookup
    }

    fn addresses<T: Send + 'static>(
        &self,
        host: String,
        select: fn(IpAddr) -> Option<T>,
    ) -> Answer<T> {
        if (self.shut)(&host) {
            let error = AnyError::from_std(io::Error::other("this relay is left alone now"));
            return Box::pin(async { Err(e!(DnsError::Resolve, error)) });
        }
        let lookup = self.lookup(host);
        Box::pin(async move {
            let ips = lookup
                .await
                .map_err(|err| e!(DnsError::Resolve, AnyError::from_std(err)))?;
            Ok(Box::new(ips.into_iter().filter_map(select)) as BoxIter<T>)
        })
    }
}

impl Resolver for SystemResolver {
    fn lookup_ipv4(&self, host: String) -> Answer<Ipv4Addr> {
        self.addresses(host, |ip| match ip {
            IpAddr::V4(addr) => Some(addr),
            IpAddr::V6(_) => None,
        })
    }

    fn lookup_ipv6(&self, host: String) -> Answer<Ipv6Addr> {
        self.addresses(host, |ip| match ip {
            IpAddr::V6(addr) => Some(addr),
            IpAddr::V4(_) => None,
        })
    }

    fn lookup_txt(&self, _: String) -> Answer<TxtRecordData> {
        Box::pin(async {
            Err(e!(
                DnsError::Resolve,
                AnyError::from_std(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "system address lookup does not support TXT records"
                ))
            ))
        })
    }

    fn clear_cache(&self) {}

    fn reset(&self) -> Box<dyn Resolver> {
        Box::new(Self {
            found: self.found.clone(),
            ..Self::new(self.shut.clone())
        })
    }
}

/// Look until there is an answer. Only what was `found` before can come back: any other name is wrong.
async fn patiently<T, F: Future<Output = io::Result<T>>>(
    found: &AtomicBool,
    look: impl Fn() -> F,
) -> io::Result<T> {
    let end = tokio::time::Instant::now() + PATIENCE;
    loop {
        let answer = look().await;
        if answer.is_ok() {
            found.store(true, Relaxed);
        }
        if answer.is_ok() || !found.load(Relaxed) || tokio::time::Instant::now() + AGAIN > end {
            return answer;
        }
        tokio::time::sleep(AGAIN).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    async fn only_a_name_that_was_found_before_is_looked_for_again() {
        let (found, asked) = (AtomicBool::new(false), AtomicUsize::new(0));
        let from = |first: usize| {
            asked.store(0, Relaxed);
            let asked = &asked;
            move || async move {
                let n = asked.fetch_add(1, Relaxed);
                (n >= first).then_some(n).ok_or(io::Error::other("none"))
            }
        };
        assert!(patiently(&found, from(1)).await.is_err());
        assert_eq!(patiently(&found, from(0)).await.unwrap(), 0);
        // The network is away for a moment, and then for longer.
        assert_eq!(patiently(&found, from(2)).await.unwrap(), 2);
        let since = std::time::Instant::now();
        assert!(patiently(&found, from(usize::MAX)).await.is_err());
        assert!(since.elapsed() < Duration::from_secs(3));
    }
}
