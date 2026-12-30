use sei_os::{
    fs::{create, folder, home, id, is_private, is_private_file, is_private_folder, private},
    net::{UnixListener, UnixStream, blocking},
};
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};

/// Let everybody read it, as in a folder that is for all.
#[cfg(unix)]
fn open_to_all(at: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if at.is_dir() { 0o755 } else { 0o644 };
    fs::set_permissions(at, fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(windows)]
fn open_to_all(at: &std::path::Path) {
    grant(at, "*S-1-1-0:(R)");
}

/// As at the top of a disk: everybody may make and change files, but not say who else gets at them.
/// It makes a difference only to a process that is not elevated.
#[cfg(windows)]
fn let_all_change(at: &std::path::Path) {
    grant(at, "*S-1-1-0:(OI)(CI)(M)");
    let done = std::process::Command::new("icacls")
        .args([at.as_os_str(), "/inheritance:r".as_ref()])
        .output()
        .unwrap();
    assert!(done.status.success(), "{done:?}");
}

#[cfg(windows)]
fn grant(at: &std::path::Path, what: &str) {
    let done = std::process::Command::new("icacls")
        .args([at.as_os_str(), "/grant".as_ref(), what.as_ref()])
        .output()
        .unwrap();
    assert!(done.status.success(), "{done:?}");
}

#[test]
fn a_home_and_all_in_it_are_for_one_user() {
    let dir = tempfile::tempdir().unwrap();
    // Whatever the folder around it allows, which goes on to what is made in it.
    #[cfg(windows)]
    {
        let_all_change(dir.path());
        fs::create_dir(dir.path().join("other")).unwrap();
        assert!(!is_private(&dir.path().join("other")).unwrap());
    }
    let at = dir.path().join("a 家").join("space");
    home(&at).unwrap();
    home(&at).unwrap();
    assert!(is_private(&at).unwrap());
    assert_eq!(fs::read_dir(at.parent().unwrap()).unwrap().count(), 1);

    let inner = at.join("run");
    folder(&inner).unwrap();
    folder(&inner).unwrap();
    // Also where the process that makes it is elevated, and Windows would call others the owner.
    assert!(is_private_folder(&inner).unwrap());
    assert_eq!(fs::read_dir(&at).unwrap().count(), 1);
    let key = inner.join("key");
    let mut new = create(&key).unwrap();
    assert_eq!(create(&key).unwrap_err().kind(), ErrorKind::AlreadyExists);
    assert!(!is_private_folder(&key).unwrap());
    new.write_all(b"secret").unwrap();
    assert!(is_private_file(&new).unwrap());
    // So is what SQLite makes there, which knows nothing of owners.
    #[cfg(windows)]
    assert!(is_private_file(&File::create(inner.join("log")).unwrap()).unwrap());
    let listener = blocking::UnixListener::bind(at.join("s")).unwrap();
    // While somebody listens in it, Windows lets nobody put another folder in its place.
    let moved = fs::rename(&at, dir.path().join("moved"));
    assert_eq!(moved.is_err(), cfg!(windows));
    drop(listener);
    if moved.is_ok() {
        fs::rename(dir.path().join("moved"), &at).unwrap();
    }

    open_to_all(&key);
    assert!(!is_private_file(&File::open(&key).unwrap()).unwrap());
    assert!(is_private_folder(&inner).unwrap());
    open_to_all(&inner);
    folder(&inner).unwrap();
    assert!(!is_private_folder(&inner).unwrap());
    assert!(is_private(&at).unwrap());
    open_to_all(&at);
    assert!(!is_private(&at).unwrap());
    // It is not taken over in silence.
    home(&at).unwrap();
    assert!(!is_private(&at).unwrap());
}

/// Two processes of one Space may start at the same time.
#[test]
fn a_file_is_private_to_whoever_sees_it_first() {
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().join("space");
    home(&at).unwrap();
    for n in 0..300 {
        let file = at.join(n.to_string());
        std::thread::scope(|both| {
            both.spawn(|| create(&file).unwrap());
            let seen = loop {
                match File::open(&file) {
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    seen => break seen.unwrap(),
                }
            };
            assert!(is_private_file(&seen).unwrap(), "{n}");
        });
    }
}

/// Such as a copy that somebody keeps on another disk.
#[test]
fn a_file_is_for_one_user_also_in_a_folder_for_all() {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    let_all_change(dir.path());
    let at = dir.path().join("copy");
    let mut new = create(&at).unwrap();
    new.write_all(b"secret").unwrap();
    assert!(is_private_file(&new).unwrap());
    assert_eq!(create(&at).unwrap_err().kind(), ErrorKind::AlreadyExists);
    // It is one that others can use like any, such as SQLite.
    assert_eq!(fs::read(&at).unwrap(), b"secret");
    fs::rename(&at, dir.path().join("kept")).unwrap();
    assert!(is_private(&dir.path().join("kept")).unwrap());
}

#[test]
fn a_link_is_not_followed() {
    let dir = tempfile::tempdir().unwrap();
    let (real, link) = (dir.path().join("real"), dir.path().join("link"));
    fs::create_dir(&real).unwrap();
    fs::write(real.join("key"), "secret").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real, &link).unwrap();
    // Unlike a symbolic link, everybody can make a junction.
    #[cfg(windows)]
    assert!(
        std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([&link, &real])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_ne!(id(&real).unwrap(), id(&link).unwrap());
    let same = dir.path().join("same");
    fs::hard_link(real.join("key"), &same).unwrap();
    assert_eq!(id(&real.join("key")).unwrap(), id(&same).unwrap());
    // What is opened in place of a link is the link, or nothing.
    let mut options = OpenOptions::new();
    let opened = private(options.read(true)).open(&link);
    assert!(opened.is_err() || !is_private_file(&opened.unwrap()).unwrap());
}

#[tokio::test]
async fn a_socket_has_a_file_for_its_address() {
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().join("套接字.sock");
    let gone =
        |e: std::io::Error| matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused);
    assert!(gone(UnixStream::connect(&at).await.unwrap_err()));
    let old = UnixListener::bind(&at).unwrap();
    assert!(UnixListener::bind(&at).is_err());

    // Another one takes its place in one step.
    let next = dir.path().join("next");
    let new = blocking::UnixListener::bind(&next).unwrap();
    new.set_nonblocking(true).unwrap();
    let new = UnixListener::from_std(new).unwrap();
    assert_ne!(id(&at).unwrap(), id(&next).unwrap());
    fs::rename(&next, &at).unwrap();
    let mut client = UnixStream::connect(&at).await.unwrap();
    let (mut server, _) = new.accept().await.unwrap();
    let waits = timeout(Duration::from_millis(100), old.accept()).await;
    assert!(waits.is_err());

    client.write_all(b"question").await.unwrap();
    client.shutdown().await.unwrap();
    let mut heard = String::new();
    server.read_to_string(&mut heard).await.unwrap();
    assert_eq!(heard, "question");
    // It still hears after it said all.
    server.write_all(b"answer").await.unwrap();
    drop(server);
    heard.clear();
    client.read_to_string(&mut heard).await.unwrap();
    assert_eq!(heard, "answer");

    drop((old, new));
    assert!(gone(blocking::UnixStream::connect(&at).err().unwrap()));
    assert!(fs::symlink_metadata(&at).is_ok(), "nobody removed its name");
}

#[tokio::test]
async fn a_pair_carries_more_than_fits_into_it() {
    let (one, mut two) = UnixStream::pair().unwrap();
    let (mut read, mut write) = one.into_split();
    let much = vec![7; 4 << 20];
    let send = async {
        write.write_all(&much).await.unwrap();
        write.shutdown().await.unwrap();
    };
    let back = async {
        let mut heard = Vec::new();
        two.read_to_end(&mut heard).await.unwrap();
        two.write_all(b"all").await.unwrap();
        drop(two);
        heard
    };
    let ((), heard) = tokio::join!(send, back);
    assert!(heard == much);
    let mut last = String::new();
    read.read_to_string(&mut last).await.unwrap();
    assert_eq!(last, "all");
}
