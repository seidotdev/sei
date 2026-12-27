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
    sync::{Arc, Mutex},
};

type Lookup = BoxFuture<'static, Result<Vec<IpAddr>, Arc<io::Error>>>;
type Answer<T> = BoxFuture<'static, Result<BoxIter<T>, DnsError>>;

pub(crate) struct SystemResolver {
    /// Whether a name is not to be looked up now, which keeps the library from connecting there.
    shut: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    // iroh requests A and AAAA separately; getaddrinfo already resolves both.
    in_flight: Mutex<Option<(String, WeakShared<Lookup>)>>,
}

impl fmt::Debug for SystemResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SystemResolver")
    }
}

impl SystemResolver {
    pub(crate) fn new(shut: Arc<dyn Fn(&str) -> bool + Send + Sync>) -> Self {
        let in_flight = Mutex::default();
        Self { shut, in_flight }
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
        let lookup = async move {
            let addresses = tokio::net::lookup_host((host, 0)).await.map_err(Arc::new)?;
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
        Box::new(Self::new(self.shut.clone()))
    }
}
