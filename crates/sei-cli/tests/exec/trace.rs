//! Where time and tokens went, what your own monitoring gets, and finished work as examples.
use super::race::{of, sh, track, verdicts};
use super::remote::run;
use super::*;
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};

/// A collector that is not ready at first. It passes on what it took.
fn collector() -> (u16, mpsc::Receiver<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (send, took) = mpsc::channel();
    std::thread::spawn(move || {
        for (n, stream) in listener.incoming().enumerate() {
            let mut stream = stream.unwrap();
            let mut got = Vec::new();
            let mut part = [0; 4096];
            let body = loop {
                let read = stream.read(&mut part).unwrap();
                got.extend(&part[..read]);
                let text = String::from_utf8_lossy(&got).into_owned();
                let Some((head, body)) = text.split_once("\r\n\r\n") else {
                    continue;
                };
                assert!(head.starts_with("POST /v1/traces "), "{head}");
                let length = head.lines().find_map(|line| {
                    let (name, value) = line.split_once(": ")?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.parse::<usize>().unwrap())
                });
                if body.len() == length.unwrap() {
                    break body.to_owned();
                }
            };
            let status = ["503 Not Yet", "200 OK"][n.min(1)];
            write!(stream, "HTTP/1.1 {status}\r\ncontent-length: 2\r\n\r\n{{}}").unwrap();
            if n > 0 && send.send(serde_json::from_str(&body).unwrap()).is_err() {
                return;
            }
        }
    });
    (port, took)
}

fn json_of(home: &Path, args: &[&str]) -> Value {
    let (code, out, said) = run(home, args);
    assert_eq!(code, 0, "{args:?}: {said}");
    serde_json::from_str(&out).unwrap()
}

#[test]
fn only_figures_leave_and_only_once_somebody_asks_for_them() {
    let (dir, _, project) = space();
    let home = dir.path();
    let turn = |n: u32| {
        let counts = format!(r#"[{{"total": [{n}, 40, 10], "last": [{n}, 40, 10]}}]"#);
        let prompt = format!("Look at BLUEFIN. fake:used {counts}");
        let out = sei(
            home,
            "hang",
            &[
                "exec",
                "--project",
                &project,
                "--pass-env",
                "FAKE_CODEX",
                &prompt,
            ],
        );
        assert!(out.status.success(), "{}", text(&out.stderr));
    };
    turn(100);
    wait_for("the daemon to go", || daemon_gone(home));
    let (port, took) = collector();
    let metrics = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let config = format!("[observe]\notlp = \"127.0.0.1:{port}\"\nmetrics = \"{metrics}\"\n");
    fs::write(home.join("space/config.toml"), config).unwrap();
    let up = sei(home, "hang", &["daemon", "start"]);
    assert!(up.status.success(), "{}", text(&up.stderr));
    let _up = Resident(home.to_owned());
    turn(200);
    // What was before it was asked for is not sent, and a collector that was away gets the rest.
    let got = took.recv_timeout(Duration::from_secs(60)).unwrap();
    let said = got.to_string();
    let spans = got["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap();
    assert_eq!(spans.len(), 1, "{got:#}");
    let shown = |key: &str| {
        let all = spans[0]["attributes"].as_array().unwrap();
        let one = all.iter().find(|one| one["key"] == key);
        one.unwrap_or_else(|| panic!("{key}: {got:#}"))["value"].clone()
    };
    assert_eq!(
        shown("gen_ai.usage.input_tokens"),
        json!({ "intValue": "200" })
    );
    assert_eq!(
        shown("gen_ai.agent.name"),
        json!({ "stringValue": "codex" })
    );
    let mut stream = TcpStream::connect(metrics).unwrap();
    write!(stream, "GET /metrics HTTP/1.1\r\nhost: x\r\n\r\n").unwrap();
    let mut page = String::new();
    stream.read_to_string(&mut page).unwrap();
    assert!(page.contains("kind=\"input\"} 300\n"), "{page}");
    assert!(page.contains("sei_turns_total{harness=\"codex\""), "{page}");
    for (what, text) in [("traces", &said), ("metrics", &page)] {
        for private in ["BLUEFIN", home.to_str().unwrap(), "demo"] {
            assert!(!text.contains(private), "{what}: {private}: {text}");
        }
    }
    assert!(!page.contains("agt_") && !page.contains("ses_"), "{page}");
    // The same turn has the same IDs here.
    let session = shown("sei.session.id")["stringValue"]
        .as_str()
        .unwrap()
        .to_owned();
    let mine = json_of(home, &["trace", &session, "--json"]);
    assert_eq!(mine["traces"][0]["trace_id"], spans[0]["traceId"]);
    let all = json_of(home, &["usage", "--by", "day", "--json"]);
    assert_eq!(all["models"][0]["input_tokens"], 300);
    // It was sent once, also after a restart.
    assert!(sei(home, "hang", &["daemon", "stop"]).status.success());
    turn(400);
    let next = took.recv_timeout(Duration::from_secs(60)).unwrap();
    assert!(
        next.to_string().contains("\"400\"") && !next.to_string().contains("\"200\""),
        "{next}"
    );
}

#[test]
fn finished_work_becomes_examples_without_secrets_and_its_history_can_be_gone_through_again() {
    let (_dir, t, _up) = track("2");
    let say = json!({ "say": "It is $FAKE_MODEL" }).to_string();
    let prompt = t.prompt(&[
        ("good", "echo 3 >answer.txt"),
        ("bad", "echo 0 >answer.txt"),
    ]);
    let prompt = format!("{},{say}]", prompt.strip_suffix(']').unwrap());
    let home = t.home.to_str().unwrap();
    let objective = format!("Never print {SECRET}. {prompt}");
    let verify = [
        "--objective",
        &objective,
        "--verify",
        "sh tests/strict.sh",
        "Raise it",
    ];
    let task = tasks::create(&t.home, &t.project, &verify);
    let (code, race, said) = t.race(&task, &["--with", "codex:good,codex:bad", "--auto-pick"]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(verdicts(&race), ["passed", "failed"], "{race}");
    let session = of(&race, 0, "session_id");

    let trace = json_of(&t.home, &["trace", session, "--json"]);
    let spans = trace["traces"][0]["spans"].as_array().unwrap();
    let kinds: Vec<_> = spans.iter().map(|s| s["kind"].as_str().unwrap()).collect();
    for kind in ["run", "turn", "tool"] {
        assert!(kinds.contains(&kind), "{kinds:?}");
    }
    assert!(!trace.to_string().contains("Never print"), "{trace}");
    let (code, shown, said) = run(&t.home, &["trace", session]);
    assert!(code == 0 && shown.contains("turn codex:"), "{shown}{said}");
    let (code, again, said) = run(&t.home, &["debug", "replay", session, "--json"]);
    assert_eq!(code, 0, "{said}");
    let again: Value = serde_json::from_str(&again).unwrap();
    assert_eq!(
        (&again["verdict"], &again["turns"][0]["run"]),
        (&json!("same"), &json!(["completed", "completed"]))
    );

    let out = t.home.join("examples");
    let made = |format: &str| -> (Vec<Value>, Value) {
        let args = [
            "corpus",
            "export",
            "--format",
            format,
            "--out",
            out.to_str().unwrap(),
            "--json",
        ];
        let told = json_of(&t.home, &args);
        let rows = fs::read_to_string(told["path"].as_str().unwrap()).unwrap();
        assert!(!rows.contains(SECRET) && !rows.contains(home), "{rows}");
        let rows = rows.lines().map(|line| serde_json::from_str(line).unwrap());
        (rows.collect(), told["meta"].clone())
    };
    let (rows, meta) = made("sft");
    assert_eq!(rows.len(), 1, "{meta}");
    let roles = rows[0]["messages"].as_array().unwrap().iter();
    let roles: Vec<_> = roles.map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["user", "assistant", "tool", "assistant"]);
    // The other one did not get its Task done, not even with a repair.
    assert_eq!(meta["left_out"]["not_completed"], 1, "{meta}");
    let (rows, _) = made("eval");
    assert_eq!(rows[0]["ideal"], "It is good");
    let (rows, meta) = made("dpo");
    assert_eq!(rows.len(), 1, "{meta}");
    let end = |which: &str| rows[0][which].as_array().unwrap().last().unwrap()["content"].clone();
    // Not what it said after it had been told that its check failed.
    assert_eq!(
        (end("chosen"), end("rejected")),
        (json!("It is good"), json!("It is bad"))
    );
    assert_eq!(rows[0]["rejected"].as_array().unwrap().len(), 3);
    sh(
        &t.home,
        "test $(stat -c %a examples/sft.jsonl 2>/dev/null || stat -f %Lp examples/sft.jsonl) = 600",
    );
}

#[test]
fn monitoring_opt_out_reaches_the_harness_without_opening_the_environment() {
    let (dir, repo, project) = space();
    let off = [
        ("DO_NOT_TRACK", "1"),
        ("DISABLE_TELEMETRY", "1"),
        ("DISABLE_ERROR_REPORTING", "true"),
        ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
        ("OTEL_SDK_DISABLED", "true"),
        ("GEMINI_TELEMETRY_ENABLED", "false"),
    ];
    let out = command(
        dir.path(),
        "env",
        &[
            "exec",
            "--project",
            &project,
            "--pass-env",
            "FAKE_CODEX",
            "go",
        ],
    )
    .envs(off)
    .env("CLAUDE_CODE_ENABLE_TELEMETRY", "1")
    .env("CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY", "private-value")
    .output()
    .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let env: Value = serde_json::from_slice(&fs::read(repo.join("env.json")).unwrap()).unwrap();
    for (key, value) in off {
        assert_eq!(env[key], value, "{key}");
    }
    for key in [
        "OPENAI_API_KEY",
        "CLAUDE_CODE_ENABLE_TELEMETRY",
        "CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY",
    ] {
        assert!(env.get(key).is_none(), "{key}");
    }
}

fn counted(home: &Path, project: &str, model: &str, tokens: u32) {
    let prompt = format!(r#"fake:used [{{"total":[{tokens},0,0],"last":[{tokens},0,0]}}]"#);
    let out = sei(
        home,
        "hang",
        &[
            "exec",
            "--project",
            project,
            "--model",
            model,
            "--pass-env",
            "FAKE_CODEX",
            &prompt,
        ],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
}

#[test]
fn monitoring_keeps_the_previous_collectors_backlog_private() {
    let (dir, _, project) = space();
    let home = dir.path();
    let config = home.join("space/config.toml");
    let old = TcpListener::bind("127.0.0.1:0").unwrap();
    fs::write(
        &config,
        format!("[observe]\notlp = \"{}\"\n", old.local_addr().unwrap()),
    )
    .unwrap();
    counted(home, &project, "old", 171);
    let (port, took) = collector();
    fs::write(config, format!("[observe]\notlp = \"127.0.0.1:{port}\"\n")).unwrap();
    assert!(sei(home, "hang", &["daemon", "start"]).status.success());
    let _up = Resident(home.to_owned());
    counted(home, &project, "new", 282);
    let got = took.recv_timeout(Duration::from_secs(60)).unwrap();
    let spans = got["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap();
    assert_eq!(spans.len(), 1, "{got}");
    assert!(spans[0].to_string().contains("\"282\""), "{got}");
}

#[test]
fn monitoring_restarts_after_a_gap_and_groups_private_model_names() {
    let (dir, _, project) = space();
    let home = dir.path();
    let config = home.join("space/config.toml");
    let (port, took) = collector();
    let metrics = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let settings = format!("[observe]\notlp = \"127.0.0.1:{port}\"\nmetrics = \"{metrics}\"\n");
    fs::write(&config, &settings).unwrap();
    counted(home, &project, "private-a", 111);
    fs::write(&config, "").unwrap();
    counted(home, &project, "private-b", 222);
    fs::write(&config, settings).unwrap();
    assert!(sei(home, "hang", &["daemon", "start"]).status.success());
    let _up = Resident(home.to_owned());
    counted(home, &project, "gpt-5.4-private-c", 333);
    let got = took
        .recv_timeout(Duration::from_secs(60))
        .unwrap()
        .to_string();
    assert!(!got.contains("private-"), "{got}");
    assert!(
        got.contains("\"333\"") && !got.contains("\"222\"") && !got.contains("\"111\""),
        "{got}"
    );
    let mut stream = TcpStream::connect(metrics).unwrap();
    write!(stream, "GET /metrics HTTP/1.1\r\nhost: x\r\n\r\n").unwrap();
    let mut page = String::new();
    stream.read_to_string(&mut page).unwrap();
    assert!(!page.contains("private-"), "{page}");
    assert_eq!(
        page.lines()
            .filter(|l| l.starts_with("sei_turns_total{"))
            .count(),
        1
    );
    assert!(
        page.contains("model=\"custom\",kind=\"input\"} 666\n"),
        "{page}"
    );
    assert!(
        json_of(home, &["usage", "--json"])
            .to_string()
            .contains("gpt-5.4-private-c")
    );
}
