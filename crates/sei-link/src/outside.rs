//! The address that a peer has on the internet. A relay without UDP cannot tell it, and unless both
//! sides know theirs, everything goes through that relay. So a peer asks a public server, by STUN.
use crate::peer::private;
use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::{
    net::{UdpSocket, lookup_host},
    time::timeout,
};

/// How long the start of a peer may take longer for it.
pub(crate) const AT_START: Duration = Duration::from_millis(300);
/// The same where there was an answer before: a network that has just come up is slower.
pub(crate) const AGAIN: Duration = Duration::from_secs(1);
/// How long to wait where nobody waits for it, or where it is asked only once.
pub(crate) const LATER: Duration = Duration::from_secs(3);

const COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];

/// What a server saw of a packet from this machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Seen {
    /// Where it left. The IP address is another one after a change of the network.
    pub from: SocketAddr,
    /// Where it came from, as seen there.
    pub at: SocketAddr,
}

/// How a peer is known to the outside.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Known {
    pub from: IpAddr,
    pub at: SocketAddr,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Next {
    Stay,
    /// Say this address too. It is a guess: a router that kept one port keeps the other one as well.
    Say(SocketAddr),
    /// Only a new endpoint can ask from its own port.
    Anew,
}

/// What follows when another socket than that of the peer, which is at `port`, was `seen`.
/// `lost` is whether the relay or a direct way was lost before that, and `tried` whether an endpoint
/// was opened anew on this network already, which is another one if its public address is.
///
/// An address that was measured stays while the network does, and opening anew leads to that again
/// at most once.
pub(crate) fn next(known: Option<Known>, seen: Seen, port: u16, lost: bool, tried: bool) -> Next {
    let stays = match known {
        // Some networks give each socket another address, so a difference alone says little.
        Some(known) => known.from == seen.from.ip() && (known.at.ip() == seen.at.ip() || !lost),
        None => false,
    };
    if stays {
        Next::Stay
    } else if seen.at.port() == seen.from.port() {
        Next::Say(SocketAddr::new(seen.at.ip(), port))
    } else if known.is_none() && tried {
        Next::Stay
    } else {
        Next::Anew
    }
}

/// Ask `server` how `socket` is seen there. `None` if there is no answer in time.
pub(crate) async fn ask(socket: UdpSocket, server: &str, patience: Duration) -> Option<Seen> {
    let asked = async {
        let reach = || async {
            let server = lookup_host(server).await?.find(SocketAddr::is_ipv4);
            // Then only its answers arrive.
            socket.connect(server.ok_or(io::ErrorKind::NotFound)?).await
        };
        at_last(reach).await;
        let from = socket.local_addr().ok()?;
        let id = sei_crypto::random::<12>().ok()?;
        let request = [&[0, 1, 0, 0], &COOKIE[..], &id].concat();
        let mut again = Duration::from_millis(100);
        loop {
            // One that cannot be sent now, as while a network comes up, can be a little later.
            let _ = socket.send(&request).await;
            let answer = async {
                let mut answer = [0; 512];
                loop {
                    match socket.recv(&mut answer).await {
                        Ok(n) => {
                            if let Some(at) = read(&answer[..n], &id) {
                                return at;
                            }
                        }
                        Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                    }
                }
            };
            if let Ok(at) = timeout(again, answer).await {
                return Some(Seen { from, at });
            }
            again *= 2;
        }
    };
    let seen = timeout(patience, asked).await.ok().flatten()?;
    // Whoever is on the way could lead others into this network.
    (!private(seen.at.ip()) && seen.at.port() != 0).then_some(seen)
}

/// Do this until it works, as while a network comes up. After a second it is done a second time as
/// well: a question to a name server that got lost is not answered, but a slow answer still counts.
async fn at_last<F: Future<Output = io::Result<()>>>(work: impl Fn() -> F) {
    let tries = async || {
        while work().await.is_err() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let later = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        tries().await;
    };
    tokio::select! {
        () = tries() => {}
        () = later => {}
    }
}

/// The address in an answer to the request with this `id`.
fn read(answer: &[u8], id: &[u8; 12]) -> Option<SocketAddr> {
    let (head, mut rest) = answer.split_at_checked(20)?;
    if head[..2] != [1, 1] || head[4..8] != COOKIE || head[8..] != *id {
        return None;
    }
    while let Some((&[k0, k1, l0, l1], tail)) = rest.split_first_chunk() {
        let len = usize::from(u16::from_be_bytes([l0, l1]));
        // XOR-MAPPED-ADDRESS, for IPv4.
        if [k0, k1] == [0, 0x20]
            && let Some(&[_, 1, p0, p1, a, b, c, d]) = tail.get(..len)
        {
            let port = u16::from_be_bytes([p0 ^ COOKIE[0], p1 ^ COOKIE[1]]);
            let ip = u32::from_be_bytes([a, b, c, d]) ^ u32::from_be_bytes(COOKIE);
            return Some((Ipv4Addr::from(ip), port).into());
        }
        rest = tail.get(len.next_multiple_of(4)..)?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn a_measured_address_stays_and_a_new_network_opens_anew_only_where_ports_change() {
        let home = Known {
            from: at("192.168.1.5:0").ip(),
            at: at("8.8.8.8:7345"),
        };
        let seen = |from, to| Seen {
            from: at(from),
            at: at(to),
        };
        let kept = seen("192.168.1.5:5000", "8.8.8.8:5000");
        let other = seen("192.168.1.5:5000", "8.8.8.8:61000");
        // Only the relay was gone.
        assert_eq!(next(Some(home), kept, 7345, true, false), Next::Stay);
        assert_eq!(next(Some(home), other, 7345, true, false), Next::Stay);
        // The router got another address.
        let moved = seen("192.168.1.5:5000", "9.9.9.9:5000");
        let say = Next::Say(at("9.9.9.9:7345"));
        assert_eq!(next(Some(home), moved, 7345, true, false), say);
        let moved = seen("192.168.1.5:5000", "9.9.9.9:61000");
        assert_eq!(next(Some(home), moved, 7345, true, true), Next::Anew);
        // A network that gives each socket another address does not open anew without end.
        assert_eq!(next(Some(home), moved, 7345, false, false), Next::Stay);
        // Another network.
        let phone = seen("172.20.10.2:5000", "9.9.9.9:5000");
        assert_eq!(next(Some(home), phone, 7345, false, false), say_at(7345));
        let phone = seen("172.20.10.2:5000", "9.9.9.9:61000");
        assert_eq!(next(Some(home), phone, 7345, false, true), Next::Anew);
        // None was known, such as when it started without a network.
        assert_eq!(
            next(None, kept, 7345, false, true),
            Next::Say(at("8.8.8.8:7345"))
        );
        assert_eq!(next(None, other, 7345, false, false), Next::Anew);
        assert_eq!(next(None, other, 7345, true, true), Next::Stay);
    }

    fn say_at(port: u16) -> Next {
        Next::Say(SocketAddr::new(at("9.9.9.9:0").ip(), port))
    }

    #[tokio::test]
    async fn a_name_that_is_not_found_at_once_is_looked_for_again() {
        let tries = std::cell::Cell::new(0);
        let work = || async {
            tries.set(tries.get() + 1);
            match tries.get() {
                1 | 2 => Err(io::ErrorKind::NotFound.into()),
                3 => std::future::pending().await,
                _ => Ok(()),
            }
        };
        timeout(LATER, at_last(work)).await.unwrap();
        assert_eq!(tries.get(), 4);
    }

    #[tokio::test]
    async fn a_name_server_that_takes_its_time_is_waited_for() {
        let slow = || async {
            tokio::time::sleep(Duration::from_millis(1300)).await;
            Ok(())
        };
        timeout(LATER, at_last(slow)).await.unwrap();
    }

    #[test]
    fn only_a_whole_answer_to_the_same_question_is_read() {
        let id = [7; 12];
        let mut answer = [&[1, 1, 0, 20], &COOKIE[..], &id].concat();
        // Something unknown first, with its padding.
        answer.extend([0x80, 0x22, 0, 3, b'a', b'b', b'c', 0]);
        answer.extend([0, 0x20, 0, 8, 0, 1, 0x1c ^ 0x21, 0xb1 ^ 0x12]);
        answer.extend([8 ^ 0x21, 8 ^ 0x12, 4 ^ 0xa4, 4 ^ 0x42]);
        assert_eq!(read(&answer, &id), Some(at("8.8.4.4:7345")));
        assert_eq!(read(&answer, &[8; 12]), None);
        for n in 0..answer.len() {
            assert_eq!(read(&answer[..n], &id), None, "{n}");
        }
    }
}
