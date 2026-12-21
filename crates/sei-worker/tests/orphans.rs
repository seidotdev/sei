//! A dead daemon's services are stopped by the next one, but only while the recorded
//! process is still the same process.
use std::{os::unix::process::CommandExt, process::Command};

fn alive(pid: u32) -> bool {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_ok()
}

fn started(pid: u32) -> String {
    let out = Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[tokio::test]
async fn orphaned_groups_are_stopped_only_when_their_identity_still_matches() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("children.json");
    let mut child = Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = child.id();

    // Same PID, different start time: a process that only reused the number is left alone.
    std::fs::write(
        &ledger,
        serde_json::json!([{ "pid": pid, "started": "Thu Jan  1 00:00:00 1970" }]).to_string(),
    )
    .unwrap();
    assert!(sei_worker::hooks::reap_orphans(&ledger).await.is_empty());
    assert!(alive(pid));
    assert!(!ledger.exists(), "the ledger is consumed");

    std::fs::write(
        &ledger,
        serde_json::json!([{ "pid": pid, "started": started(pid) }]).to_string(),
    )
    .unwrap();
    assert_eq!(sei_worker::hooks::reap_orphans(&ledger).await, [pid]);
    child.wait().unwrap();
}
