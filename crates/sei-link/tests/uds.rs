#![cfg(unix)]
use sei_link::uds::{self, PublishError};
use std::{
    fs,
    os::unix::{fs::MetadataExt, net::UnixStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

fn leftovers(home: &std::path::Path) -> Vec<String> {
    fs::read_dir(home)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".s"))
        .collect()
}

#[test]
fn uds_atomic_publish_never_unlinks_replacement_and_rejects_live_incumbent() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let public = home.join(uds::SOCKET);
    let first = uds::publish(home).unwrap();
    assert_eq!(fs::metadata(&public).unwrap().mode() & 0o777, 0o600);

    // A live incumbent is never replaced, and the loser leaves no private name behind.
    assert!(matches!(uds::publish(home), Err(PublishError::Incumbent)));
    assert!(UnixStream::connect(&public).is_ok());
    assert!(leftovers(home).is_empty());

    // The first daemon exits without touching the public name. A successor replaces the dead
    // endpoint with one rename: the public name exists at every moment.
    drop(first);
    assert!(uds::is_dead(&public).unwrap());
    let watching = Arc::new(AtomicBool::new(true));
    let watcher = {
        let (watching, public) = (watching.clone(), public.clone());
        std::thread::spawn(move || {
            let mut gaps = 0;
            while watching.load(Ordering::Relaxed) {
                gaps += usize::from(fs::symlink_metadata(&public).is_err());
            }
            gaps
        })
    };
    let second = uds::publish(home).unwrap();
    watching.store(false, Ordering::Relaxed);
    assert_eq!(watcher.join().unwrap(), 0);
    second.set_nonblocking(true).unwrap();
    let _client = UnixStream::connect(&public).unwrap();
    assert!(
        second.accept().is_ok(),
        "the public name reaches the successor"
    );
    assert!(leftovers(home).is_empty());
}
