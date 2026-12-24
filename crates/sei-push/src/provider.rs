//! Apple's and Google's services, spoken to as their documentation says. They get the phone's
//! token, a text that is the same for everybody, and what only the phone can read.
use crate::{Apns, Fcm};
use bytes::Bytes;
use data_encoding::BASE64URL_NOPAD;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, StatusCode, header};
use hyper_rustls::HttpsConnector;
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use ring::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, RSA_PKCS1_SHA256, RsaKeyPair},
};
use rustls::pki_types::{PrivatePkcs8KeyDer, pem::PemObject};
use sei_types::push::Provider;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const ANSWER: Duration = Duration::from_secs(10);
const LARGEST: usize = 16 * 1024;
/// Apple takes a statement of who sends for an hour, and wants no new one within 20 minutes.
const STATED: i64 = 40 * 60;
/// All that anybody on the way could show.
const TITLE: &str = "Sei";
const BODY: &str = "Something needs you";

/// What became of it.
#[derive(Debug, PartialEq, Eq)]
pub enum Fate {
    Taken,
    /// This token leads to no phone any more.
    Gone,
    /// It may go better later.
    Later,
    /// It will not take this.
    Refused,
}

/// What goes to a phone.
pub enum Message<'a> {
    /// Nobody sees it, whoever caused it. The application gives it back to its Space.
    Challenge(&'a str),
    Notice {
        sealed: &'a str,
        ttl: u32,
    },
}

/// What lets this gateway in, and when that was made or ends.
type Pass = Option<(String, i64)>;

pub struct Providers {
    client: Client<HttpsConnector<HttpConnector>, Full<Bytes>>,
    random: SystemRandom,
    apns: Option<(Apns, EcdsaKeyPair, Mutex<Pass>)>,
    fcm: Option<(Fcm, Account, RsaKeyPair, tokio::sync::Mutex<Pass>)>,
}

/// A service account as Google gives it out.
#[derive(Deserialize)]
struct Account {
    project_id: String,
    client_email: String,
    private_key: String,
    token_uri: String,
}

pub fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs() as i64)
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// A key's file, which not just anybody on the machine may read. No message quotes it.
fn key(path: &Path) -> io::Result<Vec<u8>> {
    let named = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", path.display()));
    if fs::metadata(path).map_err(named)?.permissions().mode() & 0o007 != 0 {
        return Err(named(bad(
            "everybody on this machine can use this key; take that away",
        )));
    }
    fs::read(path).map_err(named)
}

fn pkcs8(pem: &[u8]) -> io::Result<PrivatePkcs8KeyDer<'static>> {
    PrivatePkcs8KeyDer::from_pem_slice(pem).map_err(|_| bad("this is no PKCS #8 key in PEM"))
}

/// The first two parts of a JSON Web Token.
fn claims(head: Value, claims: Value) -> String {
    let part = |value: Value| BASE64URL_NOPAD.encode(value.to_string().as_bytes());
    format!("{}.{}", part(head), part(claims))
}

impl Providers {
    pub fn new(
        apns: &Option<Apns>,
        fcm: &Option<Fcm>,
        tls: rustls::ClientConfig,
    ) -> io::Result<Self> {
        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_only()
            .enable_all_versions()
            .build();
        let random = SystemRandom::new();
        let apns = apns.clone().map(|apns| {
            let pem = pkcs8(&key(&apns.key_file)?)?;
            let kind = &ECDSA_P256_SHA256_FIXED_SIGNING;
            let key = EcdsaKeyPair::from_pkcs8(kind, pem.secret_pkcs8_der(), &random);
            let key = key.map_err(|_| bad("apns: key_file is no key for ES256"))?;
            Ok::<_, io::Error>((apns, key, Mutex::default()))
        });
        let fcm = fcm.clone().map(|fcm| {
            let account: Account = serde_json::from_slice(&key(&fcm.service_account_file)?)
                .map_err(|_| bad("fcm: service_account_file is no service account"))?;
            let pem = pkcs8(account.private_key.as_bytes())?;
            let key = RsaKeyPair::from_pkcs8(pem.secret_pkcs8_der());
            let key = key.map_err(|_| bad("fcm: the service account has no RSA key"))?;
            Ok::<_, io::Error>((fcm, account, key, Default::default()))
        });
        Ok(Self {
            client: Client::builder(TokioExecutor::new()).build(https),
            random,
            apns: apns.transpose()?,
            fcm: fcm.transpose()?,
        })
    }

    /// Whether this one is set up, and the token could be one of its.
    pub fn takes(&self, provider: Provider, token: &str) -> bool {
        match provider {
            // It becomes part of an address.
            Provider::Apns => {
                self.apns.is_some()
                    && (64..=200).contains(&token.len())
                    && token.bytes().all(|b| b.is_ascii_hexdigit())
            }
            Provider::Fcm => {
                self.fcm.is_some()
                    && (20..=2048).contains(&token.len())
                    && token
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b":_-".contains(&b))
            }
        }
    }

    pub async fn send(
        &self,
        provider: Provider,
        token: &str,
        registration: &str,
        message: Message<'_>,
    ) -> Fate {
        let sent = async {
            match provider {
                Provider::Apns => self.apple(token, registration, message).await,
                Provider::Fcm => self.google(token, registration, message).await,
            }
        };
        match tokio::time::timeout(ANSWER, sent).await {
            Ok(Some(fate)) => fate,
            _ => Fate::Later,
        }
    }

    async fn ask(&self, request: Request<Full<Bytes>>) -> Option<(StatusCode, Value)> {
        let answer = self.client.request(request).await.ok()?;
        let status = answer.status();
        let body = Limited::new(answer.into_body(), LARGEST).collect().await;
        let body = body.map(|body| body.to_bytes()).unwrap_or_default();
        Some((status, serde_json::from_slice(&body).unwrap_or_default()))
    }

    async fn apple(&self, token: &str, registration: &str, message: Message<'_>) -> Option<Fate> {
        let (apns, key, stated) = self.apns.as_ref()?;
        let bearer = {
            let mut stated = stated.lock().unwrap();
            if stated
                .as_ref()
                .is_none_or(|(_, at)| (now() - at).abs() > STATED)
            {
                let at = now();
                let text = claims(
                    json!({ "alg": "ES256", "kid": apns.key_id }),
                    json!({ "iss": apns.team_id, "iat": at }),
                );
                let signature = key.sign(&self.random, text.as_bytes()).ok()?;
                let text = format!("{text}.{}", BASE64URL_NOPAD.encode(signature.as_ref()));
                *stated = Some((text, at));
            }
            stated.as_ref()?.0.clone()
        };
        let (kind, priority, ttl, body) = match message {
            Message::Challenge(challenge) => (
                "background",
                "5",
                crate::grants::CONFIRM as u32,
                json!({ "aps": { "content-available": 1 },
                    "sei": { "v": 1, "registration": registration, "challenge": challenge } }),
            ),
            Message::Notice { sealed, ttl } => (
                "alert",
                "10",
                ttl,
                json!({ "aps": { "alert": { "title": TITLE, "body": BODY }, "mutable-content": 1,
                        "sound": "default" },
                    "sei": { "v": 1, "registration": registration, "sealed": sealed } }),
            ),
        };
        let request = Request::post(format!("{}/3/device/{token}", apns.endpoint))
            .header(header::AUTHORIZATION, format!("bearer {bearer}"))
            .header("apns-topic", &apns.topic)
            .header("apns-push-type", kind)
            .header("apns-priority", priority)
            .header("apns-expiration", now() + i64::from(ttl))
            .body(Full::new(body.to_string().into()))
            .ok()?;
        let (status, said) = self.ask(request).await?;
        let why = said["reason"].as_str().unwrap_or_default();
        Some(match (status.as_u16(), why) {
            (200, _) => Fate::Taken,
            (410, _) | (400, "BadDeviceToken" | "DeviceTokenNotForTopic") => Fate::Gone,
            (429 | 500.., _) => Fate::Later,
            (403, "ExpiredProviderToken") => {
                stated.lock().unwrap().take();
                Fate::Later
            }
            _ => refused("Apple", status, why),
        })
    }

    async fn google(&self, token: &str, registration: &str, message: Message<'_>) -> Option<Fate> {
        let (fcm, account, key, access) = self.fcm.as_ref()?;
        let bearer = {
            let mut access = access.lock().await;
            if access.as_ref().is_none_or(|(_, until)| now() >= *until) {
                *access = Some(match self.access(account, key).await? {
                    Ok(access) => access,
                    Err(fate) => return Some(fate),
                });
            }
            access.as_ref()?.0.clone()
        };
        let (ttl, data) = match message {
            Message::Challenge(challenge) => (
                crate::grants::CONFIRM as u32,
                json!({ "v": "1", "registration": registration, "challenge": challenge }),
            ),
            Message::Notice { sealed, ttl } => (
                ttl,
                json!({ "v": "1", "registration": registration, "sealed": sealed }),
            ),
        };
        let body = json!({ "message": { "token": token, "data": data,
            "android": { "priority": "HIGH", "ttl": format!("{ttl}s") } } });
        let url = format!(
            "{}/v1/projects/{}/messages:send",
            fcm.endpoint, account.project_id
        );
        let request = Request::post(url)
            .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(body.to_string().into()))
            .ok()?;
        let (status, said) = self.ask(request).await?;
        let details = said["error"]["details"].as_array().into_iter().flatten();
        let why = details.filter_map(|one| one["errorCode"].as_str()).next();
        let why = why.or(said["error"]["status"].as_str()).unwrap_or_default();
        Some(match (status.as_u16(), why) {
            (200, _) => Fate::Taken,
            (404, "UNREGISTERED") | (403, "SENDER_ID_MISMATCH") => Fate::Gone,
            (429 | 500.., _) => Fate::Later,
            (401, _) => {
                access.lock().await.take();
                Fate::Later
            }
            _ => refused("Google", status, why),
        })
    }

    /// What Google lets in for an hour, for a statement signed with the account's key.
    async fn access(
        &self,
        account: &Account,
        key: &RsaKeyPair,
    ) -> Option<Result<(String, i64), Fate>> {
        let at = now();
        let text = claims(
            json!({ "alg": "RS256", "typ": "JWT" }),
            json!({ "iss": account.client_email, "aud": account.token_uri, "iat": at,
                "exp": at + 3600, "scope": "https://www.googleapis.com/auth/firebase.messaging" }),
        );
        let mut signature = vec![0; key.public().modulus_len()];
        key.sign(
            &RSA_PKCS1_SHA256,
            &self.random,
            text.as_bytes(),
            &mut signature,
        )
        .ok()?;
        let body = format!(
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion={text}.{}",
            BASE64URL_NOPAD.encode(&signature)
        );
        let request = Request::post(&account.token_uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Full::new(body.into()))
            .ok()?;
        let (status, said) = self.ask(request).await?;
        let (Some(token), Some(lasts)) =
            (said["access_token"].as_str(), said["expires_in"].as_i64())
        else {
            let why = said["error"].as_str().unwrap_or_default();
            return Some(Err(match status.as_u16() {
                429 | 500.. => Fate::Later,
                _ => refused("Google's sign-in", status, why),
            }));
        };
        Some(Ok((token.to_owned(), at + (lasts - 60).max(0))))
    }
}

/// Most likely this gateway is set up wrong, so whoever runs it hears of it. An answer could quote
/// the token, so only what looks like one of the known words is shown.
fn refused(who: &str, status: StatusCode, why: &str) -> Fate {
    let word = !why.is_empty()
        && why.len() <= 40
        && why.bytes().all(|b| b.is_ascii_alphabetic() || b == b'_');
    eprintln!(
        "sei-push: {who} refused it: {status} {}",
        if word { why } else { "" }
    );
    Fate::Refused
}
