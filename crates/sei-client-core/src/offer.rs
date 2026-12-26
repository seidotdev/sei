//! The link that lets one device pair. Everything in it sits behind the `#`, which browsers never
//! send to a server.
use crate::hail::{Greeting, PATH, Pair};
use data_encoding::BASE64URL_NOPAD;
use sei_types::schema::DeviceKind;
use serde::{Deserialize, Serialize};
use std::{io, net::SocketAddr};

const PREFIX: &str = "https://app.sei.dev/#pair=";

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Offer {
    /// The key for the earlier kind of connection.
    pub key: String,
    /// The Space's key. Whoever answers must prove to hold it.
    #[serde(default)]
    pub endpoint: String,
    /// The key that signs where the Space is, for when it goes elsewhere.
    #[serde(default)]
    pub signing: String,
    /// Has the relay let in whoever has the link, for as long as the invitation lasts. There is one
    /// whenever there is a relay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<String>,
    pub offer: String,
    /// Good for one device, once.
    pub token: String,
    #[serde(flatten)]
    pub paths: Paths,
}

/// Where a Space may be reached.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Paths {
    /// `ws://` addresses on the local network or a private one.
    #[serde(default)]
    pub direct: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<Relay>,
    /// Where it answers directly.
    #[serde(default)]
    pub addresses: Vec<SocketAddr>,
    /// The whole address of the relay it waits at. If there is none, nobody is to look for it at
    /// any relay by themselves.
    #[serde(default)]
    pub relay_url: Option<String>,
}

impl Paths {
    /// The WebSockets to try, and which of them lead through a relay. The better ones are first.
    pub fn addresses(&self) -> impl Iterator<Item = (String, bool)> {
        let direct = (self.direct.iter()).map(|url| (format!("{url}{PATH}"), false));
        let relay = (self.relay.iter()).map(|Relay { url, route }| {
            let url = url.trim_end_matches('/');
            (format!("{url}{PATH}/{route}"), true)
        });
        direct.chain(relay)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Relay {
    pub url: String,
    pub route: String,
}

impl Offer {
    /// What a device that calls itself `label` says to be let in.
    pub fn greeting(&self, label: &str, kind: DeviceKind) -> Greeting {
        Greeting {
            pair: Some(Pair {
                offer: self.offer.clone(),
                token: self.token.clone(),
                label: label.to_owned(),
                kind,
            }),
        }
    }

    pub fn link(&self) -> io::Result<String> {
        Ok(PREFIX.to_owned() + &BASE64URL_NOPAD.encode(&serde_json::to_vec(self)?))
    }

    pub fn parse(link: &str) -> io::Result<Self> {
        (link.trim().split_once("#pair="))
            .and_then(|(_, text)| BASE64URL_NOPAD.decode(text.as_bytes()).ok())
            .and_then(|json| serde_json::from_slice(&json).ok())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "this is not a pairing link")
            })
    }
}
