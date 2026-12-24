//! Apple's and Google's services as this machine plays them, over TLS with keys made for one test.
//! They check what the real ones check: who sends, how that is signed, and how it is addressed.
#![allow(dead_code)]
use bytes::Bytes;
use data_encoding::BASE64URL_NOPAD;
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, body::Incoming, service::service_fn};
use hyper_util::rt::{TokioExecutor, TokioIo};
use ring::signature::{ECDSA_P256_SHA256_FIXED, RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{Arc, Mutex},
};

/// What a service got for a phone.
#[derive(Clone, Debug)]
pub struct Got {
    pub token: String,
    pub headers: HashMap<String, String>,
    pub body: Value,
}

impl Got {
    /// The part that is for Sei's application, whoever brought it.
    pub fn sei(&self) -> &Value {
        match self.body["sei"].is_object() {
            true => &self.body["sei"],
            false => &self.body["message"]["data"],
        }
    }
}

#[derive(Default)]
pub struct Seen {
    pub got: Vec<Got>,
    /// What a token leads to instead of a phone: a status and a reason.
    pub fails: HashMap<String, (u16, &'static str)>,
    pub signed_in: usize,
    pub wrong: Vec<String>,
}

pub struct Services {
    pub seen: Arc<Mutex<Seen>>,
    pub tls: rustls::ClientConfig,
    /// The certificate that they show.
    pub pem: String,
    /// The gateway's configuration for them.
    pub config: String,
}

/// Made for one test; it opens nothing.
fn rsa() -> String {
    let made = std::process::Command::new("openssl")
        .args([
            "genpkey",
            "-algorithm",
            "RSA",
            "-pkeyopt",
            "rsa_keygen_bits:2048",
        ])
        .output()
        .unwrap();
    String::from_utf8(made.stdout).unwrap()
}

fn private(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

/// Checks the signature of a JSON Web Token and gives back its two parts.
fn token(text: &str, key: &UnparsedPublicKey<Vec<u8>>) -> Option<(Value, Value)> {
    let (said, signature) = text.rsplit_once('.')?;
    let signature = BASE64URL_NOPAD.decode(signature.as_bytes()).ok()?;
    key.verify(said.as_bytes(), &signature).ok()?;
    let (head, claims) = said.split_once('.')?;
    let part =
        |part: &str| serde_json::from_slice(&BASE64URL_NOPAD.decode(part.as_bytes()).ok()?).ok();
    Some((part(head)?, part(claims)?))
}

impl Services {
    #[expect(deprecated)] // As in the gateway.
    pub async fn start(dir: &Path) -> Self {
        let made = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let certificate = made.cert.der().clone();
        let secret = rustls::pki_types::PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
        let provider = || Arc::new(rustls::crypto::ring::default_provider());
        let mut server = rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], secret.into())
            .unwrap();
        // As Apple's: nothing older than HTTP/2.
        server.alpn_protocols = vec![b"h2".to_vec()];
        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate).unwrap();
        let tls = rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = format!(
            "https://localhost:{}",
            listener.local_addr().unwrap().port()
        );
        let apple = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        private(&dir.join("apns.p8"), &apple.serialize_pem());
        let google = rsa();
        let account = json!({ "type": "service_account", "project_id": "test-project",
            "client_email": "push@test-project.example", "private_key": google,
            "token_uri": format!("{at}/token") });
        private(&dir.join("fcm.json"), &account.to_string());
        let config = format!(
            "listen = \"127.0.0.1:0\"\nstate = {:?}\n\
             [apns]\nendpoint = \"{at}/\"\ntopic = \"dev.example.sei\"\nteam_id = \"TEAM\"\n\
             key_id = \"KEY\"\nkey_file = {:?}\n\
             [fcm]\nendpoint = \"{at}\"\nservice_account_file = {:?}\n",
            dir.join("state.db"),
            dir.join("apns.p8"),
            dir.join("fcm.json"),
        );

        let rsa = {
            use rustls::pki_types::pem::PemObject;
            let pem =
                rustls::pki_types::PrivatePkcs8KeyDer::from_pem_slice(google.as_bytes()).unwrap();
            let key = ring::signature::RsaKeyPair::from_pkcs8(pem.secret_pkcs8_der()).unwrap();
            ring::signature::KeyPair::public_key(&key).as_ref().to_vec()
        };
        let keys = Arc::new((
            UnparsedPublicKey::new(
                &ECDSA_P256_SHA256_FIXED as &dyn ring::signature::VerificationAlgorithm,
                rcgen::PublicKeyData::der_bytes(&apple).to_vec(),
            ),
            UnparsedPublicKey::new(
                &RSA_PKCS1_2048_8192_SHA256 as &dyn ring::signature::VerificationAlgorithm,
                rsa,
            ),
            format!("{at}/token"),
        ));
        let seen = Arc::new(Mutex::new(Seen::default()));
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
        let shared = seen.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (acceptor, seen, keys) = (acceptor.clone(), shared.clone(), keys.clone());
                tokio::spawn(async move {
                    let Ok(stream) = acceptor.accept(stream).await else {
                        return;
                    };
                    let answer = service_fn(move |request: Request<Incoming>| {
                        let (seen, keys) = (seen.clone(), keys.clone());
                        async move {
                            let (head, body) = request.into_parts();
                            let body = body.collect().await.unwrap().to_bytes();
                            let (status, said) = answer(&seen, &keys, &head, &body);
                            let answer = Response::builder().status(status);
                            Ok::<_, std::convert::Infallible>(
                                answer
                                    .body(Full::new(Bytes::from(said.to_string())))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(stream), answer)
                        .await;
                });
            }
        });
        Self {
            seen,
            tls,
            pem: made.cert.pem(),
            config,
        }
    }

    pub fn fails(&self, token: &str, how: (u16, &'static str)) {
        self.seen.lock().unwrap().fails.insert(token.into(), how);
    }

    pub fn got(&self) -> Vec<Got> {
        let seen = self.seen.lock().unwrap();
        assert!(seen.wrong.is_empty(), "{:?}", seen.wrong);
        seen.got.clone()
    }
}

type Keys = (
    UnparsedPublicKey<Vec<u8>>,
    UnparsedPublicKey<Vec<u8>>,
    String,
);

fn answer(
    seen: &Mutex<Seen>,
    (apple, google, sign_in): &Keys,
    head: &hyper::http::request::Parts,
    body: &[u8],
) -> (u16, Value) {
    let mut seen = seen.lock().unwrap();
    let headers: HashMap<String, String> = (head.headers.iter())
        .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
        .collect();
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() as i64;
    let header = |name: &str| headers.get(name).map_or("", String::as_str);
    let path = head.uri.path();
    if path == "/token" {
        let text = String::from_utf8_lossy(body).into_owned();
        let said = (text.split_once("&assertion=")).and_then(|(_, text)| token(text, google));
        let fine = said.is_some_and(|(head, claims)| {
            head["alg"] == "RS256"
                && claims["iss"] == "push@test-project.example"
                && claims["aud"] == **sign_in
                && claims["scope"] == "https://www.googleapis.com/auth/firebase.messaging"
                && claims["exp"]
                    .as_i64()
                    .is_some_and(|exp| exp > now && exp <= now + 3600)
        });
        if !fine {
            seen.wrong.push("the sign-in at Google".into());
            return (400, json!({ "error": "invalid_grant" }));
        }
        seen.signed_in += 1;
        return (
            200,
            json!({ "access_token": "let-me-in", "expires_in": 3599 }),
        );
    }
    let body: Value = serde_json::from_slice(body).unwrap();
    let to = if let Some(to) = path.strip_prefix("/3/device/") {
        let bearer = header("authorization")
            .strip_prefix("bearer ")
            .unwrap_or_default();
        let fine = token(bearer, apple).is_some_and(|(head, claims)| {
            head["alg"] == "ES256"
                && head["kid"] == "KEY"
                && claims["iss"] == "TEAM"
                && claims["iat"]
                    .as_i64()
                    .is_some_and(|iat| (now - iat).abs() < 3600)
        });
        if !fine || header("apns-topic") != "dev.example.sei" {
            seen.wrong.push(format!("who sends to Apple: {headers:?}"));
            return (403, json!({ "reason": "InvalidProviderToken" }));
        }
        to.to_owned()
    } else if path == "/v1/projects/test-project/messages:send" {
        if header("authorization") != "Bearer let-me-in" {
            return (401, json!({ "error": { "status": "UNAUTHENTICATED" } }));
        }
        body["message"]["token"].as_str().unwrap().to_owned()
    } else {
        seen.wrong.push(format!("the address {path}"));
        return (404, json!({}));
    };
    let fails = seen.fails.get(&to).copied();
    seen.got.push(Got {
        token: to,
        headers,
        body,
    });
    match fails {
        None => (200, json!({ "name": "projects/test-project/messages/1" })),
        Some((status, why)) if path.starts_with("/3/") => (status, json!({ "reason": why })),
        Some((status, why)) => (
            status,
            json!({ "error": { "status": "NOT_FOUND",
            "details": [{ "errorCode": why }] } }),
        ),
    }
}
