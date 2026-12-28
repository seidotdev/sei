//! The Worker's end of its link when one daemon after another goes away at the worst moment.
#![cfg(unix)]
use sei_link::frame;
use sei_types::envelope::Envelope;
use sei_worker::link::{CANCEL, Rejoin, serve};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::io::{AsyncRead, AsyncWrite};

enum Then {
    Say(Value),
    Refuse,
    /// Answer, then go away.
    Last,
    /// Go away without an answer.
    Go,
}

/// A daemon that answers until told to go. Returns what it was asked.
async fn daemon(
    mut link: impl AsyncRead + AsyncWrite + Unpin,
    mut then: impl FnMut(&str, &Value) -> Then,
) -> Vec<(String, Value)> {
    let mut asked = Vec::new();
    while let Some(frame) = frame::read(&mut link).await.unwrap() {
        let Envelope::Request {
            id, method, params, ..
        } = frame
        else {
            continue;
        };
        let then = then(&method, &params);
        asked.push((method, params));
        let reply = match &then {
            Then::Say(result) => json!({ "t": "res", "id": id, "ok": true, "result": result }),
            Then::Last => json!({ "t": "res", "id": id, "ok": true, "result": {} }),
            Then::Refuse => json!({ "t": "res", "id": id, "ok": false, "error": {
                "code": "INVALID_PARAMS", "message": "unknown object", "retryable": false } }),
            Then::Go => break,
        };
        let reply = serde_json::from_value(reply).unwrap();
        frame::write(&mut link, &reply).await.unwrap();
        if matches!(then, Then::Last) {
            break;
        }
    }
    asked
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_daemon_gets_what_the_last_one_had_not_stored_and_nothing_else_again() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("w.sock");
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-codex.py");
    let activity = json!({
        "cwd": dir.path(), "prompt": "fake:big", "run_marker": "psn_1", "program": fake,
        "head": { "segment_id": 1, "path_version": 1, "expected_end_seq": 1 },
    });
    let usual = |method: &str| match method {
        "worker.opened" | "worker.handed_over" => Then::Say(json!({ "expected_end_seq": 1 })),
        "worker.steer" => Then::Say(Value::Null),
        _ => Then::Say(json!({})),
    };
    let rejoin = Rejoin::bind(&socket, Duration::from_secs(120)).unwrap();
    let (ours, theirs) = tokio::io::duplex(4 * 1024 * 1024);
    let (read, write) = tokio::io::split(theirs);
    let worker = serve(read, write, Some(rejoin), std::future::pending());

    let daemons = async {
        // The first stores half of the output.
        let first = daemon(ours, |method, params| match method {
            "worker.claim" => Then::Say(activity.clone()),
            "worker.blob" => {
                assert_eq!(params["done"], false);
                Then::Last
            }
            _ => usual(method),
        })
        .await;
        // The second refuses the other half alone, and has the whole when it goes.
        let mut got = String::new();
        let link = tokio::net::UnixStream::connect(&socket).await.unwrap();
        daemon(link, |method, params| match method {
            "worker.blob" => {
                got += params["text"].as_str().unwrap();
                match (params["done"] == true, got.len()) {
                    (false, _) => Then::Say(json!({})),
                    (true, 1_500_000) => Then::Last,
                    (true, _) => {
                        got.clear();
                        Then::Refuse
                    }
                }
            }
            _ => usual(method),
        })
        .await;
        // The third knows nothing of it, so it gets the output again before the fact that cites it.
        let (mut got, mut refused, mut stored) = (0, Vec::new(), Vec::new());
        let link = tokio::net::UnixStream::connect(&socket).await.unwrap();
        let third = daemon(link, |method, params| match method {
            "worker.blob" => {
                got += params["text"].as_str().unwrap().len();
                Then::Say(json!({}))
            }
            "worker.events" if got == 0 && params.to_string().contains("blob_sha256") => {
                refused.push(params.clone());
                Then::Refuse
            }
            "worker.events" => {
                stored.push(params.clone());
                Then::Say(json!({}))
            }
            "worker.report" => Then::Go,
            _ => usual(method),
        })
        .await;
        assert_eq!(got, 1_500_000);
        assert_eq!(refused, stored[..1], "the same facts at the same place");
        // The last one gets the same report.
        let link = tokio::net::UnixStream::connect(&socket).await.unwrap();
        let last = daemon(link, |method, _| match method {
            "worker.claim" => Then::Go,
            _ => usual(method),
        })
        .await;
        assert_eq!(last[0], *third.last().unwrap());
        assert_eq!(last[0].0, "worker.report");
        assert_eq!(last[0].1["outcome"]["end"]["status"], "completed");
        assert_eq!(last.len(), 2, "{last:?}");
        let opened =
            |asked: &[(String, Value)]| asked.iter().filter(|a| a.0 == "worker.opened").count();
        assert_eq!((opened(&first), opened(&third)), (1, 0), "one turn");
    };
    // It ends by itself: nothing runs any more, so it does not wait for another daemon.
    let both = async { tokio::join!(worker, daemons).0 };
    let end = tokio::time::timeout(Duration::from_secs(60), both).await;
    end.unwrap().unwrap();
}

// On one thread, so that the Worker sees neither before the other.
#[tokio::test]
async fn a_turn_that_comes_with_its_cancel_is_reported_and_reaches_no_model() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-codex.py");
    let activity = json!({
        "cwd": dir.path(), "prompt": "fake:hang", "run_marker": "psn_1", "program": fake,
        "head": { "segment_id": 1, "path_version": 1, "expected_end_seq": 1 },
    });
    let (mut ours, theirs) = tokio::io::duplex(1024 * 1024);
    let (read, write) = tokio::io::split(theirs);
    let worker = serve(read, write, None, std::future::pending());
    let talk = async {
        let mut say = Vec::new();
        let claim = frame::read(&mut ours).await.unwrap().unwrap();
        let Envelope::Request { id, .. } = claim else {
            panic!("{claim:?}");
        };
        // Both in one piece, so that the Worker finds them together.
        for one in [
            json!({ "t": "res", "id": id, "ok": true, "result": activity }),
            json!({ "t": "evt", "sub_id": "", "topic": CANCEL, "ephemeral": true, "data": null }),
        ] {
            let one: Envelope = serde_json::from_value(one).unwrap();
            frame::write(&mut say, &one).await.unwrap();
        }
        tokio::io::AsyncWriteExt::write_all(&mut ours, &say)
            .await
            .unwrap();
        daemon(ours, |method, _| match method {
            "worker.report" => Then::Last,
            _ => Then::Say(json!({ "expected_end_seq": 1 })),
        })
        .await
    };
    let asked = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(worker, talk).1
    })
    .await;
    let asked = asked.expect("it goes on");
    let (method, report) = asked.last().unwrap();
    assert_eq!(method, "worker.report", "{asked:?}");
    assert_eq!(report["outcome"]["end"]["status"], "cancelled", "{report}");
    assert!(report["outcome"]["turn_id"].is_null(), "{report}");
}
