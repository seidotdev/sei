//! What an installed Sei does with an engine it cannot confine: it never starts it.
#![cfg(unix)]
use sei_worker::harness::{Engine, NotSent, TurnLimits, TurnSpec, registry, run_turn};
use std::{fs, future::pending, os::unix::fs::PermissionsExt};

#[tokio::test]
async fn an_engine_without_a_sandbox_is_refused_before_anything_starts() {
    let dir = tempfile::tempdir().unwrap();
    let (program, ran) = (dir.path().join("engine"), dir.path().join("ran"));
    fs::write(&program, format!("#!/bin/sh\ntouch {}\n", ran.display())).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let spec = |resume: Option<&str>| {
        let (out, outs) = tokio::sync::mpsc::channel(16);
        let spec = TurnSpec {
            attached: Vec::new(),
            also: Vec::new(),
            delegates: false,
            reads: false,
            aside: false,
            engine: Engine::OpenCode,
            launch: None,
            program: program.clone(),
            cwd: dir.path().to_owned(),
            prompt: "hi".into(),
            instructions: None,
            resume_native_session_id: resume.map(str::to_owned),
            last_turn_id: None,
            returning_to: None,
            rollover: None,
            model: None,
            effort: None,
            env: Vec::new(),
            policy: Default::default(),
            limits: TurnLimits::default(),
            allow: Vec::new(),
            capture: Default::default(),
            proxy: None,
            redactor: sei_worker::stream::Redactor::new([]),
            out,
            steer: Default::default(),
        };
        (spec, outs)
    };
    let (new, mut outs) = spec(None);
    let refused = run_turn(&mut None, new, pending()).await.unwrap_err();
    assert!(
        refused.to_string().contains("only in a sandbox"),
        "{refused}"
    );
    assert!(outs.try_recv().is_err(), "a process was reported");
    let (old, _outs) = spec(Some("ses-1"));
    let outcome = run_turn(&mut None, old, pending()).await.unwrap();
    assert_eq!(outcome.not_sent, Some(NotSent::Unavailable));
    assert!(!ran.exists());
}

#[test]
fn a_registry_entry_that_cannot_be_read_is_left_out() {
    let file = br#"{"version":"1.0.0","agents":[
        {"id":"opencode","name":"OpenCode","version":"1.4.0","distribution":{"binary":{}}},
        {"id":"No Such/Id","name":"Bad","version":"1"},
        {"id":"escape","name":"\u001b[2J","version":"1"},
        {"id":"unversioned","name":"Bad"}, 7]}"#;
    let engines = registry::read(file).unwrap();
    assert_eq!(engines.len(), 1);
    assert_eq!(engines[0].name, "opencode");
    assert!(registry::read(b"<html>").is_err());
}
