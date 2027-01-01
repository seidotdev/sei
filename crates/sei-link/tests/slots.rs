//! Whether those that nobody knows can keep a paired device out. Everything stays on 127.0.0.0/8.
//! It needs Linux, where each address of that network is there without being set up.
#![cfg(target_os = "linux")]

use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, TransportAddr, endpoint::presets};
use sei_crypto::PublicKey;
use sei_link::{
    host::{self, Answer, Host, Limits},
    local::LinkError,
    peer::{Class, Connection, Peer, Protocol, Stream},
};
use std::{
    collections::{HashMap, HashSet},
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UdpSocket,
    sync::watch,
    task::JoinSet,
    time::{Instant, sleep, timeout},
};

const LONG: Duration = Duration::from_secs(20);

fn key() -> [u8; 32] {
    sei_crypto::random().unwrap()
}

#[derive(Default)]
struct Space(Mutex<HashSet<PublicKey>>);

impl Host for Space {
    type Access = u8;

    async fn access(&self, who: &Connection) -> Answer<u8> {
        match self.0.lock().unwrap().contains(&who.peer()) {
            true => Answer::Paired(1),
            false => Answer::Unknown,
        }
    }

    /// Nobody here says anything that this could wait for.
    async fn pair(&self, who: &Connection) {
        who.closed().await;
    }

    async fn stream(&self, _: &Connection, _: Class, stream: Stream) {
        let (mut read, mut write) = tokio::io::split(stream);
        let _ = tokio::io::copy(&mut read, &mut write).await;
    }
}

struct Running {
    space: Arc<Space>,
    key: PublicKey,
    at: SocketAddr,
    _peer: Arc<Peer>,
    _closing: watch::Sender<bool>,
    _changed: watch::Sender<()>,
}

async fn run(limits: Limits) -> Running {
    let any = ["127.0.0.1:0".parse().unwrap()];
    let peer = Arc::new(Peer::bind(&key(), Some(&any), None, true).await.unwrap());
    let space = Arc::new(Space::default());
    let (_changed, changed) = watch::channel(());
    let (_closing, closing) = watch::channel(false);
    tokio::spawn({
        let (peer, space) = (peer.clone(), space.clone());
        async move { host::serve(&peer, space, changed, closing, limits).await }
    });
    Running {
        space,
        key: peer.key(),
        at: peer.addresses().await[0],
        _peer: peer,
        _closing,
        _changed,
    }
}

/// A new address of this machine each time.
fn elsewhere() -> SocketAddr {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Relaxed);
    let at = Ipv4Addr::from(0x7f10_0000 + (n % 0xf_0000) + 1);
    (at, 0).into()
}

/// What lets the packets of others pass on their way to the Space.
#[derive(Clone, Copy, PartialEq)]
enum Path {
    /// Each connection from an address of its own, and nothing comes back: what a sender with a
    /// false address sees.
    False,
    /// From one address. It proves that address if asked, and then says no more.
    Proves,
    /// All of it, this much later.
    Slow(Duration),
}

/// The id by which the sender knows a connection that begins.
fn begins(packet: &[u8]) -> Option<&[u8]> {
    (packet.first()? & 0x80 != 0).then_some(())?;
    let rest = packet.get(6 + *packet.get(5)? as usize..)?;
    rest.get(1..1 + *rest.first()? as usize)
}

/// Where to send to instead of `to`.
async fn through(to: SocketAddr, path: Path) -> SocketAddr {
    let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let at = front.local_addr().unwrap();
    tokio::spawn(async move {
        let mut known: HashMap<Vec<u8>, (Arc<UdpSocket>, Instant)> = HashMap::new();
        let mut seen = HashSet::new();
        let mut packet = vec![0; 65536];
        loop {
            let Ok((n, from)) = front.recv_from(&mut packet).await else {
                continue;
            };
            let packet = packet[..n].to_vec();
            let id = match path {
                Path::Slow(_) => from.to_string().into_bytes(),
                _ => match begins(&packet) {
                    Some(id) => id.to_vec(),
                    None => continue,
                },
            };
            if !matches!(path, Path::Slow(_))
                && !known.contains_key(&id)
                && !seen.insert(id.clone())
            {
                continue;
            }
            if !matches!(path, Path::Slow(_)) {
                known.retain(|_, (_, since)| since.elapsed() < Duration::from_secs(1));
            }
            if !known.contains_key(&id) {
                let own = match path {
                    Path::False => elsewhere(),
                    Path::Proves => "127.9.9.9:0".parse().unwrap(),
                    Path::Slow(_) => "127.8.8.8:0".parse().unwrap(),
                };
                let own = Arc::new(UdpSocket::bind(own).await.unwrap());
                let (back, front) = (own.clone(), front.clone());
                let heard = match path {
                    Path::False => Duration::ZERO,
                    Path::Proves => Duration::from_secs(1),
                    Path::Slow(_) => LONG,
                };
                tokio::spawn(async move {
                    let mut packet = vec![0; 65536];
                    while let Ok(Ok(n)) = timeout(heard, back.recv(&mut packet)).await {
                        let packet = packet[..n].to_vec();
                        let retry = packet[0] & 0xb0 == 0xb0;
                        match path {
                            Path::Proves if retry => {}
                            Path::Slow(late) => {
                                let front = front.clone();
                                tokio::spawn(async move {
                                    sleep(late).await;
                                    let _ = front.send_to(&packet, from).await;
                                });
                                continue;
                            }
                            _ => continue,
                        }
                        let _ = front.send_to(&packet, from).await;
                    }
                });
                own.connect(to).await.unwrap();
                known.insert(id.clone(), (own, Instant::now()));
            }
            let (own, since) = known[&id].clone();
            match path {
                Path::Slow(late) => {
                    tokio::spawn(async move {
                        sleep(late).await;
                        let _ = own.send(&packet).await;
                    });
                }
                // Not what is sent once more.
                _ if since.elapsed() > Duration::from_millis(400) => {}
                _ => {
                    let _ = own.send(&packet).await;
                }
            }
        }
    });
    at
}

/// Begin `a_second` connections in each second, none of which gets further than `path` lets it.
async fn begin_many(here: &Running, path: Path, a_second: u32) -> JoinSet<()> {
    let at = through(here.at, path).await;
    let id = EndpointId::from_bytes(&here.key).unwrap();
    let mut all = JoinSet::new();
    // Many, for each asks for little at once.
    let mut from = Vec::new();
    for _ in 0..8 {
        let one = Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled);
        from.push(one.bind().await.unwrap());
    }
    all.spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1) / a_second);
        let mut dials = JoinSet::new();
        for from in from.iter().cycle() {
            tick.tick().await;
            while dials.try_join_next().is_some() {}
            let (from, to) = (
                from.clone(),
                EndpointAddr::new(id).with_addrs([TransportAddr::Ip(at)]),
            );
            dials.spawn(async move {
                let _ = timeout(Duration::from_secs(2), from.connect(to, b"sei/pair/1")).await;
            });
        }
    });
    all
}

/// Hold `many` connections from one address that would pair and say nothing, each made again when it
/// ends.
async fn hold_many(here: &Running, many: usize) -> JoinSet<()> {
    let mut all = JoinSet::new();
    for _ in 0..many {
        let from = "127.9.9.9:0".parse().unwrap();
        let peer = Arc::new(
            Peer::bind(&key(), Some(&[from]), None, false)
                .await
                .unwrap(),
        );
        let (key, at) = (here.key, here.at);
        all.spawn(async move {
            loop {
                match peer.dial(&key, &[at], Protocol::Pair).await {
                    Ok(over) => drop(over.closed().await),
                    Err(_) => sleep(Duration::from_millis(100)).await,
                }
            }
        });
    }
    all
}

async fn echo(over: &Connection) -> Result<[u8; 5], LinkError> {
    let mut stream = over.open(Class::Control).await?;
    stream.write_all(b"hello").await?;
    let mut back = [0; 5];
    stream.read_exact(&mut back).await?;
    Ok(back)
}

/// Few places, and more that want them, so that it does not hang on how fast this machine is.
async fn paired_devices_get_in(attack: impl AsyncFnOnce(&Running) -> JoinSet<()>) {
    let limits = Limits {
        unknown: 8,
        ..Limits::default()
    };
    let here = run(limits).await;
    let _all = attack(&here).await;
    sleep(Duration::from_secs(2)).await;
    let far = [through(here.at, Path::Slow(Duration::from_millis(50))).await];
    for n in 1..=5 {
        let device = Arc::new(Peer::bind(&key(), None, None, false).await.unwrap());
        here.space.0.lock().unwrap().insert(device.key());
        let comes = async {
            loop {
                let made = device.connection(&here.key, &far, Protocol::Client);
                let over = made.await.unwrap();
                // Only the Space can answer. One that lost its place comes again.
                if echo(&over).await.is_ok_and(|back| back == *b"hello") {
                    break;
                }
            }
        };
        // Sooner than a device gives up.
        let made = timeout(Duration::from_secs(3), comes).await;
        made.unwrap_or_else(|_| panic!("paired device {n} is kept out"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_address_that_holds_all_places_keeps_no_paired_device_out() {
    paired_devices_get_in(async |here| hold_many(here, 32).await).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn false_addresses_keep_no_paired_device_out() {
    paired_devices_get_in(async |here| begin_many(here, Path::False, 50).await).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_address_that_never_finishes_keeps_no_paired_device_out() {
    paired_devices_get_in(async |here| begin_many(here, Path::Proves, 50).await).await;
}
