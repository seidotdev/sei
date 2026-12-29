//! Against a receiver on this machine and with made-up credentials only.
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use sei_proxy::{Credential, Egress, Refused, Secret, git, through};
#[cfg(unix)]
use sei_types::policy::AuthRef;
use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

const KEY: &str = "sk-made-up-0123456789";

fn credential(more: &str) -> Credential {
    let base =
        r#"{"name":"model","kind":"llm","url":"https://api.example.test","harness":"claude""#;
    serde_json::from_str(&format!("{base}{more}}}")).unwrap()
}

async fn secret(more: &str) -> Secret {
    let ambient = HashMap::from([("KEY".into(), format!("{KEY}\n"))]);
    let credential = credential(&format!(r#","auth":"env://KEY"{more}"#));
    credential
        .secret(&ambient)
        .await
        .unwrap_or_else(|e| panic!("{e}"))
}

/// Answers every connection with `pieces`, each sent on its own, and keeps what it was asked.
async fn receiver(pieces: Vec<String>) -> (url::Url, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/ask?a=b", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = vec![0; 8192];
            let n = stream.read(&mut request).await.unwrap();
            log.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&request[..n]).into_owned());
            for piece in &pieces {
                let _ = stream.write_all(piece.as_bytes()).await;
                let _ = stream.flush().await;
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
    });
    (url.parse().unwrap(), asked)
}

fn request(headers: &[(&str, &str)]) -> Request<through::Body> {
    let mut request = Request::post("/elsewhere");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let body = Full::new(Bytes::from_static(b"{}")).map_err(|e| match e {});
    request.body(body.boxed()).unwrap()
}

async fn text(answer: hyper::Response<through::Body>) -> String {
    let body = answer.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(body.into()).unwrap()
}

#[tokio::test]
async fn proxy_blocks_metadata_loopback_private_ip_and_redirect_ssrf() {
    let real = Egress::new(false, Default::default()).unwrap();
    for closed in [
        "0.0.0.0",
        "10.1.2.3",
        "100.64.0.1",
        "100.127.255.255",
        "127.0.0.1",
        "169.254.169.254",
        "172.16.0.1",
        "172.31.255.255",
        "192.168.1.1",
        "224.0.0.1",
        "255.255.255.255",
        "::",
        "::1",
        "::ffff:8.8.8.8",
        "fc00::1",
        "fd00:ec2::254",
        "fe80::1",
        "ff02::1",
        // The same metadata service and local network behind a translated or tunnelled address.
        "64:ff9b::a9fe:a9fe",
        "2002:c0a8:101::1",
    ] {
        assert!(!real.open(closed.parse::<IpAddr>().unwrap()), "{closed}");
    }
    for open in [
        "8.8.8.8",
        "100.128.0.1",
        "172.32.0.1",
        "2606:4700::1111",
        "64:ff9b::808:808",
    ] {
        assert!(real.open(open.parse::<IpAddr>().unwrap()), "{open}");
    }

    let (at, asked) = receiver(vec!["HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n".into()]).await;
    let secret = secret("").await;
    let port = at.port().unwrap();
    for url in [
        "http://169.254.169.254/latest/meta-data/".into(),
        format!("http://127.0.0.1:{port}/"),
        format!("https://127.0.0.1:{port}/"),
        format!("https://[::1]:{port}/"),
        // Another spelling, and a name that leads there.
        format!("https://2130706433:{port}/"),
        format!("https://localhost:{port}/"),
        "https://10.0.0.1/".into(),
    ] {
        let got = through::send(&real, &url.parse().unwrap(), &secret, request(&[])).await;
        assert!(matches!(got, Err(Refused::Address(_))), "{url}");
    }
    assert!(asked.lock().unwrap().is_empty(), "nothing was sent");
    // Not even a connection is made without TLS. Nobody has this address.
    let plain = "http://192.0.2.1/".parse().unwrap();
    let got = through::send(&real, &plain, &secret, request(&[])).await;
    assert!(matches!(
        got,
        Err(Refused::Address("only https is allowed"))
    ));

    // The one that is allowed sends it on to one that is not, and to one that would be.
    for to in ["http://169.254.169.254/", "https://example.test/"] {
        let answer = format!("HTTP/1.1 302 Found\r\nlocation: {to}\r\ncontent-length: 0\r\n\r\n");
        let (at, asked) = receiver(vec![answer]).await;
        let test = Egress::new(true, Default::default()).unwrap();
        let got = through::send(&test, &at, &secret, request(&[])).await;
        assert!(matches!(got, Err(Refused::Elsewhere)));
        assert_eq!(asked.lock().unwrap().len(), 1, "it was not followed");
    }
}

#[tokio::test]
async fn nothing_goes_out_and_no_name_is_looked_up_while_offline() {
    let (at, asked) = receiver(vec!["HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n".into()]).await;
    let secret = secret("").await;
    let offline = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let egress = Egress::new(true, offline.clone()).unwrap();
    // A lookup would say that there is no such name.
    for url in [at.clone(), "https://nobody.invalid/".parse().unwrap()] {
        let got = through::send(&egress, &url, &secret, request(&[])).await;
        let Err(Refused::Unreached(why)) = got else {
            panic!("{url}")
        };
        assert!(why.contains("offline"), "{why}");
    }
    assert!(egress.socket(&at).await.is_err());
    assert!(asked.lock().unwrap().is_empty());
    offline.store(false, std::sync::atomic::Ordering::Relaxed);
    let got = through::send(&egress, &at, &secret, request(&[])).await;
    assert!(got.is_ok());
}

#[tokio::test]
async fn the_credential_goes_out_in_its_header_and_never_comes_back() {
    let test = Egress::new(true, Default::default()).unwrap();
    let body = format!("data: {KEY} and {KEY}!");
    let head = format!(
        "HTTP/1.1 401 No\r\nx-echo: {KEY}\r\nset-cookie: a=b\r\nx-id: 7\r\ncontent-length: {}\r\n\r\n",
        body.len()
    );
    // Cut at every place, so also inside the credential.
    for cut in 1..body.len() {
        let (one, two) = body.split_at(cut);
        let (at, asked) = receiver(vec![head.clone(), one.into(), two.into()]).await;
        let mine = [
            ("authorization", "Bearer the-lease"),
            ("x-api-key", "the-lease"),
            ("cookie", "c"),
            ("connection", "x-hop"),
            ("x-hop", "h"),
            ("accept-encoding", "gzip"),
            ("anthropic-version", "2023-06-01"),
        ];
        let answer = through::send(&test, &at, &secret("").await, request(&mine))
            .await
            .unwrap();
        assert_eq!(answer.status(), 401);
        assert_eq!(answer.headers()["x-id"], "7");
        assert!(
            !answer.headers().contains_key("x-echo")
                && !answer.headers().contains_key("set-cookie")
        );
        let stars = "*".repeat(KEY.len());
        assert_eq!(
            text(answer).await,
            format!("data: {stars} and {stars}!"),
            "cut at {cut}"
        );
        let asked = asked.lock().unwrap()[0].to_lowercase();
        assert!(
            asked.starts_with("post /v1/ask?a=b http/1.1\r\n"),
            "{asked}"
        );
        assert!(
            asked.contains(&format!("authorization: bearer {KEY}\r\n")),
            "{asked}"
        );
        assert!(asked.contains(&format!(
            "host: {}\r\n",
            &at[url::Position::BeforeHost..url::Position::AfterPort]
        )));
        assert!(asked.contains("accept-encoding: identity") && asked.contains("anthropic-version"));
        assert!(
            !asked.contains("the-lease") && !asked.contains("x-hop") && !asked.contains("cookie"),
            "{asked}"
        );
        if cut > 1 && cut % 7 != 0 {
            continue;
        }
        // What a model streams must not wait for more than it has to.
        let (at, _) = receiver(vec![
            "HTTP/1.1 200 OK\r\ncontent-length: 99\r\n\r\ndata: one\n\n".into(),
        ])
        .await;
        let mut answer = through::send(&test, &at, &secret("").await, request(&[]))
            .await
            .unwrap();
        let first = answer
            .body_mut()
            .frame()
            .await
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap();
        assert_eq!(first, "data: one\n\n");
    }
    let packed = "HTTP/1.1 200 OK\r\ncontent-encoding: gzip\r\ncontent-length: 1\r\n\r\nx";
    let (at, _) = receiver(vec![packed.into()]).await;
    let got = through::send(&test, &at, &secret("").await, request(&[])).await;
    assert!(matches!(got, Err(Refused::Lost(_))));
}

// Its stand-ins are scripts.
#[cfg(unix)]
#[tokio::test]
async fn connector_rejects_plaintext_secret_and_requires_auth_ref() {
    for plain in [
        "xoxb-1234567890",
        "ghp_abcdefghijkl",
        KEY,
        "env://",
        "env://A B",
        "env://1A",
        "op://vault/item",
        "op://vault//field",
        "op://-x/a/b",
        "keychain://service",
        "keychain://-s/account",
        "https://example.test",
        "",
    ] {
        let refused = AuthRef::try_from(plain.to_owned()).unwrap_err();
        assert!(
            plain.is_empty() || plain.contains("://") || !refused.contains(plain),
            "it does not repeat it"
        );
    }
    for (more, why) in [
        (r#","url":"http://api.example.test""#, "https"),
        (
            r#","url":"https://me:pw@api.example.test""#,
            "host and a path",
        ),
        (
            r#","url":"https://api.example.test?k=1""#,
            "host and a path",
        ),
        (r#","name":"A""#, "name"),
        (r#","harness":"gemini""#, "opencode or plugin/<name>"),
        (r#","harness":"pi""#, "messages or responses"),
        (r#","api":"responses""#, "not set for the harness"),
        (r#","kind":"service""#, "harness is set"),
        (r#","header":"no header""#, "header"),
        (r#","id":"cli_1""#, "id is set"),
        (r#","kind":"lark","harness":null"#, "id is set"),
        (r#","kind":"lark","harness":null,"id":"a/b""#, "id is set"),
    ] {
        let mut value: serde_json::Value = serde_json::from_str(
            r#"{"name":"model","kind":"llm","url":"https://api.example.test","harness":"claude","auth":"env://KEY"}"#,
        ).unwrap();
        let more: serde_json::Value = serde_json::from_str(&format!("{{{}}}", &more[1..])).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        let made: Credential = serde_json::from_value(value).unwrap();
        assert!(made.check(false).unwrap_err().contains(why), "{why}");
    }
    credential(r#","auth":"env://KEY""#).check(false).unwrap();

    // Kept by another program, which gets the reference and says nothing else that is passed on.
    let dir = tempfile::tempdir().unwrap();
    let program = |name: &str, body: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
    };
    let ambient = HashMap::from([(
        "PATH".into(),
        format!("{}:/bin:/usr/bin", dir.path().display()),
    )]);
    program(
        "op",
        r#"[ "$*" = "read --no-newline op://v/i/f" ] && printf made-up-by-op"#,
    );
    let of_op = credential(r#","auth":"op://v/i/f","header":"x-api-key""#);
    let secret = of_op
        .secret(&ambient)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        (secret.header.as_str(), secret.text()),
        ("x-api-key", "made-up-by-op")
    );
    program("op", &format!("echo {KEY}; echo {KEY} >&2; exit 1"));
    let said = of_op.secret(&ambient).await.err().unwrap();
    assert!(!said.contains(KEY) && said.contains("`op`"), "{said}");
    let missing = credential(r#","auth":"env://KEY""#)
        .secret(&ambient)
        .await
        .err()
        .unwrap();
    assert!(
        missing.contains("KEY") && missing.contains("sei daemon stop"),
        "{missing}"
    );
}

fn lines(lines: &[&str]) -> Vec<u8> {
    let mut all = Vec::new();
    for line in lines {
        match *line {
            "" => all.extend_from_slice(b"0000"),
            line => all.extend(format!("{:04x}{line}", line.len() + 4).into_bytes()),
        }
    }
    all
}

#[test]
fn a_push_is_one_plain_change_of_one_ref_and_its_result_is_read_not_guessed() {
    let (none, a, b) = ("0".repeat(40), "a".repeat(40), "b".repeat(40));
    let main = "refs/heads/main";
    let one = format!("{a} {b} {main}\0 report-status side-band-64k agent=git/2");
    let start = lines(&[&one, ""]);
    // It arrives in any pieces.
    for cut in 0..start.len() {
        assert_eq!(git::push(&start[..cut]), Ok(None), "{cut}");
    }
    let push = git::push(&[&start[..], b"PACK..."].concat())
        .unwrap()
        .unwrap();
    assert_eq!((push.name.as_str(), push.creates()), (main, false));
    assert_eq!((push.old.clone(), push.new.clone()), (a.clone(), b.clone()));
    let new = lines(&[&format!("{none} {b} {main}\0report-status"), ""]);
    let plain = git::push(&new).unwrap().unwrap();
    assert!(plain.creates());

    for (refused, why) in [
        (
            lines(&[&one, &format!("{a} {b} refs/heads/other"), ""]),
            "one branch",
        ),
        (
            lines(&[&format!("{a} {none} {main}\0report-status"), ""]),
            "delete",
        ),
        (
            lines(&[&format!("{a} {b} {main}\0report-status push-options"), ""]),
            "options",
        ),
        (lines(&["push-cert\0report-status", ""]), "does not know"),
        (lines(&[&format!("shallow {a}"), &one, ""]), "does not know"),
        (
            lines(&[&format!("{a} {b} HEAD\0report-status"), ""]),
            "does not know",
        ),
        (lines(&[""]), "changes nothing"),
        (b"zzzz".to_vec(), "Git's format"),
        (b"0001".to_vec(), "does not know"),
        ([b"ffff".to_vec(), vec![b'x'; 20_000]].concat(), "too many"),
    ] {
        assert!(git::push(&refused).unwrap_err().contains(why), "{why}");
    }

    let banded = |said: &[&str]| {
        let inner = String::from_utf8(lines(said)).unwrap();
        // The report itself may be cut anywhere.
        let (x, y) = inner.split_at(inner.len() / 2);
        lines(&[
            "\u{2}remote: hello",
            &format!("\u{1}{x}"),
            &format!("\u{1}{y}"),
            "",
        ])
    };
    let ok = format!("ok {main}\n");
    assert_eq!(
        push.report(&banded(&["unpack ok\n", &ok, ""])),
        Some(Ok(()))
    );
    assert_eq!(
        plain.report(&lines(&["unpack ok\n", &ok, ""])),
        Some(Ok(()))
    );
    let ng = format!("ng {main} protected branch\n");
    assert_eq!(
        push.report(&banded(&["unpack ok\n", &ng, ""])),
        Some(Err("protected branch".into()))
    );
    assert_eq!(
        push.report(&banded(&["unpack disk full\n", ""])),
        Some(Err("disk full".into()))
    );
    // Another ref, half an answer and none at all are no result.
    assert_eq!(
        push.report(&banded(&["unpack ok\n", "ok refs/heads/main2\n", ""])),
        None
    );
    assert_eq!(push.report(&banded(&["unpack ok\n"])), None);
    assert_eq!(push.report(b""), None);

    let list = lines(&[
        "# service=git-receive-pack\n",
        "",
        &format!("{a} {main}\0caps\n"),
        &format!("{b} refs/heads/x\n"),
        "",
    ]);
    assert_eq!(git::at(&list, main), Ok(Some(a)));
    assert_eq!(git::at(&list, "refs/heads/x"), Ok(Some(b)));
    assert_eq!(git::at(&list, "refs/heads/y"), Ok(None));
    assert!(
        git::at(&list[..list.len() - 4], "refs/heads/y").is_err(),
        "it may come later"
    );
}

#[test]
fn a_login_and_a_signature_are_only_for_a_service_and_only_as_the_standards_have_them() {
    let with = |more: serde_json::Value| {
        let mut value = serde_json::json!({ "name": "ci", "kind": "service",
            "url": "https://example.amazonaws.com", "auth": "env://KEY" });
        let all = value.as_object_mut().unwrap();
        all.extend(more.as_object().unwrap().clone());
        serde_json::from_value::<Credential>(value).unwrap()
    };
    let oauth =
        |url: &str, grant: &str| serde_json::json!({ "url": url, "client": "sei", "grant": grant });
    let aws = |service: &str| serde_json::json!({ "key": "AKIDEXAMPLE", "region": "us-east-1", "service": service });
    let good = "https://login.example.test/token";
    for (more, why) in [
        (
            serde_json::json!({ "oauth": oauth("http://login.example.test", "refresh_token") }),
            "https",
        ),
        (
            serde_json::json!({ "oauth": oauth("https://a:b@login.example.test", "refresh_token") }),
            "only a host",
        ),
        (
            serde_json::json!({ "oauth": oauth(good, "client_credentials"), "app": "env://APP" }),
            "beside a refresh",
        ),
        (
            serde_json::json!({ "oauth": oauth(good, "refresh_token"), "aws": aws("codebuild") }),
            "no oauth",
        ),
        (
            serde_json::json!({ "aws": aws("codebuild"), "header": "x-key" }),
            "no header",
        ),
        (serde_json::json!({ "aws": aws("s3") }), "s3"),
        (serde_json::json!({ "aws": aws("a/b") }), "a service"),
        (
            serde_json::json!({ "aws": aws("codebuild"), "kind": "git" }),
            "only for kind",
        ),
    ] {
        assert!(with(more).check(false).unwrap_err().contains(why), "{why}");
    }
    with(serde_json::json!({ "oauth": oauth(good, "refresh_token"), "app": "env://APP" }))
        .check(false)
        .unwrap();

    // `get-vanilla` of the examples that AWS publishes for its signature.
    let signs = with(serde_json::json!({ "aws": aws("service") }));
    signs.check(false).unwrap();
    let key = signs
        .carried("wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY")
        .unwrap();
    assert_eq!(key.value, "unsigned", "the key itself is never sent");
    let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_440_938_160);
    let (made, more) = key
        .signs(signs.aws.as_ref().unwrap(), "GET", &signs.url, &[], b"", at)
        .unwrap();
    assert_eq!(
        more,
        [("x-amz-date".to_owned(), "20150830T123600Z".to_owned())]
    );
    let said = made.value.to_str().unwrap();
    let signature = "5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31";
    assert!(
        said.ends_with(&format!(
            "SignedHeaders=host;x-amz-date, Signature={signature}"
        )),
        "{said}"
    );
    assert!(
        made.forms()
            .iter()
            .any(|form| &form[..] == signature.as_bytes())
    );

    // A client that has nothing but its secret.
    let client = with(serde_json::json!({ "oauth": oauth(good, "client_credentials") }));
    let secret = client.carried("a secret").unwrap();
    let (asks, form) = secret.asks(client.oauth.as_ref().unwrap(), None).unwrap();
    assert_eq!(
        (asks.value.to_str().unwrap(), &form[..]),
        ("Basic c2VpOmErc2VjcmV0", "grant_type=client_credentials")
    );
    let refresh = with(serde_json::json!({ "oauth": oauth(good, "refresh_token") }));
    let (asks, form) = secret.asks(refresh.oauth.as_ref().unwrap(), None).unwrap();
    assert_eq!(
        (asks.header.as_str(), &form[..]),
        (
            "accept",
            "grant_type=refresh_token&refresh_token=a+secret&client_id=sei"
        )
    );
}
