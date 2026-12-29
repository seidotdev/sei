use futures_lite::future::block_on;
use sei_store::{BlobStore, sqlite::StorePool};
use std::fs;

#[test]
fn concurrent_puts_publish_one_verified_private_blob() {
    let tmp = tempfile::tempdir().unwrap();
    let space = tmp.path().join("space");
    let pool = StorePool::open(&space).unwrap();
    assert_eq!(block_on(pool.get(&[0; 32])).unwrap(), None);
    let ids = std::thread::scope(|scope| {
        let writes: Vec<_> = (0..4)
            .map(|_| scope.spawn(|| block_on(pool.put(b"abc"))))
            .collect();
        writes
            .into_iter()
            .map(|w| w.join().unwrap().unwrap())
            .collect::<Vec<_>>()
    });
    assert!(ids.iter().all(|id| *id == ids[0]));
    let expected = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let path = space.join("blobs/ba/78").join(expected);
    assert_eq!(fs::read(&path).unwrap(), b"abc");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert_eq!(
        block_on(pool.get(&ids[0])).unwrap().as_deref(),
        Some(b"abc".as_slice())
    );
    fs::write(&path, b"corrupt").unwrap();
    assert!(block_on(pool.get(&ids[0])).is_err());
    assert!(block_on(pool.put(b"abc")).is_err());
    assert_eq!(fs::read(path).unwrap(), b"corrupt");
}

/// Who knows a name in there gets to it without a way through the folders around it, so each one
/// has to keep the others out.
#[test]
#[cfg(windows)]
fn what_others_were_let_into_is_not_used_again() {
    let tmp = tempfile::tempdir().unwrap();
    let space = tmp.path().join("space");
    let pool = StorePool::open(&space).unwrap();
    let id = block_on(pool.put(b"abc")).unwrap();
    let icacls = |at: &std::path::Path, what: &[&str]| {
        let done = std::process::Command::new("icacls")
            .arg(at)
            .args(what)
            .output();
        assert!(done.unwrap().status.success());
    };
    let name = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    let shard = space.join("blobs/ba/78");
    for at in [shard.join(name), shard, space.join("blobs")] {
        assert!(block_on(pool.get(&id)).is_ok());
        icacls(&at, &["/grant", "*S-1-1-0:(R)"]);
        assert!(block_on(pool.get(&id)).is_err(), "{at:?}");
        assert!(block_on(pool.put(b"abc")).is_err(), "{at:?}");
        icacls(&at, &["/remove", "*S-1-1-0"]);
    }
    assert!(block_on(pool.get(&id)).is_ok());
}
