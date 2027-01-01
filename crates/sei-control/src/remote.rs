//! What a Space asks of a machine that runs Sessions for it, and how the files of a sandbox get
//! there and back. The Space's own copy of a checkout stays the one that counts: it is brought up
//! to date at the end of each turn, and before that whenever the code is judged.
use sei_link::{
    peer::Class,
    streams::{self, Opener, Stream},
};
use sei_types::id::HostId;
use sei_worker::{
    carry::{self, State},
    hooks::Hook,
    sandbox::Sandbox,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    future::Future,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::watch,
};

/// Starts each stream from the Space. The answer follows on it, and then what is said here.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum Ask {
    /// How much is free where its copies go, and what it says of its version.
    Room,
    /// What kind of machine it is, answered with `HostFacts`. `space` says where the Space can be
    /// reached from now on, and `side` which Sei it has.
    Look {
        space: Value,
        #[serde(default)]
        side: crate::update::Side,
    },
    /// Have this build of Sei there, checked, for [`Ask::Change`]. It takes its time: asked again, it
    /// says how far that is, as [`Bringing`].
    Prepare {
        build: String,
    },
    /// Go on with the build that is there now. It ends all Workers, and the connection.
    Change {
        build: String,
    },
    /// The Workers and the checkouts that are there, as [`Held`].
    List,
    /// What stands for its Sei and for this program, as they are there now.
    Print {
        program: String,
    },
    /// How much of a pack it has already.
    Offer {
        pack: String,
        size: u64,
    },
    /// The rest of it follows. Answered once all of it is there and right.
    Put {
        pack: String,
        from: u64,
    },
    /// The rest of a pack that [`Ask::Capture`] made is to follow the answer.
    Pull {
        pack: String,
        from: u64,
    },
    Drop {
        pack: String,
    },
    /// Its copy of a checkout, as [`Shown`].
    Show {
        rel: String,
    },
    /// Make one, from commits that the pack brings.
    Make(Box<Make>),
    /// Have it hold exactly this.
    Adopt {
        rel: String,
        state: State,
        pack: String,
    },
    /// Pack what it holds now, but for what is here. Answered with [`Captured`].
    Capture {
        rel: String,
        has: Vec<String>,
    },
    /// The Space has this state as well now.
    Agree {
        rel: String,
        state: State,
    },
    /// Run what the project's `sei.json` has for a new checkout.
    Setup {
        rel: String,
        hooks: Vec<Hook>,
    },
    Remove {
        rel: String,
    },
    /// Start a Worker. After the answer the stream is its input and output.
    Start {
        id: String,
        given: Option<Value>,
        window_secs: u64,
    },
    /// The same for one whose stream ended.
    Rejoin {
        id: String,
    },
    Suspend {
        id: String,
        on: bool,
    },
    Kill {
        id: String,
    },
    /// Wait until the Worker and its process groups are gone. Answered with whether they are.
    Stop {
        id: String,
        groups: Vec<u32>,
    },
}

impl Ask {
    /// To stop something must not wait behind files.
    fn class(&self) -> Class {
        match self {
            Self::Put { .. } | Self::Pull { .. } => Class::Bulk,
            Self::Start { .. } | Self::Rejoin { .. } => Class::Terminal,
            _ => Class::Control,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "is", content = "why", rename_all = "snake_case")]
pub(crate) enum Bringing {
    Going,
    There,
    /// It does not come, for now or at all.
    Not(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Make {
    pub rel: String,
    pub pack: String,
    pub branch: String,
    pub commit: String,
    /// What the project's own repository is said to have, by branch.
    pub origin: BTreeMap<String, String>,
    pub url: Option<String>,
    /// Who the commits are by.
    pub name: Option<String>,
    pub email: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Said {
    Ok(Value),
    Error(String),
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Held {
    pub workers: Vec<String>,
    pub copies: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Shown {
    pub copy: Option<Copied>,
    /// What it has of the project's history.
    pub source: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Copied {
    /// Where it is there.
    pub root: String,
    pub now: State,
    /// What both sides had last. If it is not `now`, something changed there since.
    pub carried: Option<State>,
    pub tips: Vec<String>,
    pub set_up: bool,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Captured {
    pub state: State,
    pub pack: String,
    pub size: u64,
}

pub(crate) fn parsed<T: serde::de::DeserializeOwned>(value: Value) -> io::Result<T> {
    Ok(serde_json::from_value(value)?)
}

pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(io::Error::other)?
}

/// The name of a file by what is in it, and its size.
pub(crate) fn digest(file: &mut File) -> io::Result<(String, u64)> {
    file.seek(SeekFrom::Start(0))?;
    let (mut sum, mut size, mut piece) = (Sha256::new(), 0, vec![0; 1 << 16]);
    loop {
        match file.read(&mut piece)? {
            0 => break,
            n => {
                sum.update(&piece[..n]);
                size += n as u64;
            }
        }
    }
    file.seek(SeekFrom::Start(0))?;
    Ok((format!("{:x}", sum.finalize()), size))
}

/// The connected machines.
#[derive(Default)]
pub(crate) struct Hosts {
    up: Mutex<HashMap<HostId, Up>>,
    pub changed: watch::Sender<()>,
    /// Some copy is somewhere else now.
    pub moved: watch::Sender<()>,
}

#[derive(Clone)]
struct Up {
    opener: Opener,
    harnesses: BTreeMap<String, String>,
    since_ms: i64,
}

/// Whether the connection failed, not what was asked.
pub(crate) fn is_lost(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::WriteZero
    )
}

impl Hosts {
    pub fn arrived(&self, host: HostId, opener: Opener, harnesses: BTreeMap<String, String>) {
        let up = Up {
            opener,
            harnesses,
            since_ms: crate::update::now_ms(),
        };
        // It came again, so its earlier connection is dead, which takes long to show by itself.
        // Turns that still wait on that one find the new one at once.
        if let Some(earlier) = self.up.lock().unwrap().insert(host, up) {
            earlier.opener.close();
        }
        self.changed.send_replace(());
    }

    /// What it can run for the Space now.
    pub fn does(&self, host: HostId, harnesses: BTreeMap<String, String>) {
        if let Some(up) = self.up.lock().unwrap().get_mut(&host) {
            up.harnesses = harnesses;
        }
    }

    /// When it connected.
    pub fn since(&self, host: HostId) -> Option<i64> {
        self.up.lock().unwrap().get(&host).map(|up| up.since_ms)
    }

    /// Whether the machine is away now. It may have connected again meanwhile.
    pub fn left(&self, host: HostId) -> bool {
        let mut up = self.up.lock().unwrap();
        let gone = up.get(&host).is_none_or(|up| !up.opener.is_open());
        if gone {
            up.remove(&host);
        }
        gone
    }

    pub fn is_up(&self, host: HostId) -> bool {
        self.up.lock().unwrap().contains_key(&host)
    }

    pub fn has(&self, harness: &str) -> bool {
        let up = self.up.lock().unwrap();
        up.values().any(|up| up.harnesses.contains_key(harness))
    }
}

/// One machine, whether it is connected or not.
#[derive(Clone)]
pub(crate) struct Remote {
    pub hosts: Arc<Hosts>,
    pub host: HostId,
}

/// Ask over `opener`, and return the answer and the stream it came on.
pub(crate) async fn ask_over(opener: &Opener, ask: &Ask) -> io::Result<(Value, Stream)> {
    let head = serde_json::to_value(ask)?;
    let mut stream = opener.open(&head, ask.class()).await?;
    Ok((answer(&mut stream).await?, stream))
}

pub(crate) async fn answer(stream: &mut Stream) -> io::Result<Value> {
    match streams::hear(stream).await? {
        Said::Ok(value) => Ok(value),
        Said::Error(why) => Err(io::Error::other(why)),
    }
}

impl Remote {
    fn up(&self) -> io::Result<Up> {
        let up = self.hosts.up.lock().unwrap();
        (up.get(&self.host).cloned())
            .filter(|up| up.opener.is_open())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    "the machine it runs on is not connected",
                )
            })
    }

    pub async fn stream(&self, ask: &Ask) -> io::Result<(Value, Stream)> {
        ask_over(&self.up()?.opener, ask).await
    }

    pub async fn ask(&self, ask: &Ask) -> io::Result<Value> {
        self.stream(ask).await.map(|(said, _)| said)
    }

    /// Where a harness is on it.
    pub fn program(&self, harness: &str) -> io::Result<String> {
        let up = self.up()?;
        (up.harnesses.get(harness).cloned())
            .ok_or_else(|| io::Error::other(format!("it has no {harness} that Sei can use")))
    }

    /// Resolves once it is connected.
    pub async fn back(&self) {
        let mut changed = self.hosts.changed.subscribe();
        while self.up().is_err() {
            if changed.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// Do it again for as long as only the connection fails, which may be away for `limit`.
    async fn patiently<T, F: Future<Output = io::Result<T>>>(
        &self,
        limit: Duration,
        work: impl Fn() -> F,
    ) -> io::Result<T> {
        loop {
            match work().await {
                Err(e) if is_lost(&e) => match tokio::time::timeout(limit, self.back()).await {
                    // It may be the end of a connection that nobody has noticed yet.
                    Ok(()) => tokio::time::sleep(Duration::from_millis(200)).await,
                    Err(_) => return Err(e),
                },
                done => return done,
            }
        }
    }

    /// Have it take the whole file, from where an earlier try ended.
    async fn put(&self, file: &File, limit: Duration) -> io::Result<String> {
        let mut own = file.try_clone()?;
        let (pack, size) = blocking(move || digest(&mut own)).await?;
        self.patiently(limit, || async {
            let offer = Ask::Offer {
                pack: pack.clone(),
                size,
            };
            let from = self.ask(&offer).await?["have"].as_u64().unwrap_or(0);
            let put = Ask::Put {
                pack: pack.clone(),
                from,
            };
            let (head, class) = (serde_json::to_value(&put)?, put.class());
            let mut stream = self.up()?.opener.open(&head, class).await?;
            let mut own = tokio::fs::File::from_std(file.try_clone()?);
            own.seek(SeekFrom::Start(from)).await?;
            tokio::io::copy(&mut own, &mut stream).await?;
            stream.shutdown().await?;
            answer(&mut stream).await.map(drop)
        })
        .await?;
        Ok(pack)
    }

    async fn pull(&self, of: &Captured, limit: Duration) -> io::Result<File> {
        let file = tempfile::tempfile()?;
        self.patiently(limit, || async {
            let mut own = tokio::fs::File::from_std(file.try_clone()?);
            let from = own.seek(SeekFrom::End(0)).await?;
            let ask = Ask::Pull {
                pack: of.pack.clone(),
                from,
            };
            let (_, stream) = self.stream(&ask).await?;
            tokio::io::copy(&mut stream.take(of.size.saturating_sub(from)), &mut own).await?;
            own.flush().await?;
            match own.metadata().await?.len() == of.size {
                true => Ok(()),
                false => Err(io::ErrorKind::UnexpectedEof.into()),
            }
        })
        .await?;
        let of = of.pack.clone();
        blocking(move || {
            let mut file = file;
            match digest(&mut file)?.0 == of {
                true => Ok(file),
                false => Err(io::Error::other("what came is not what was sent")),
            }
        })
        .await
    }
}

/// The name that files got here because they were not used: both sides had changed.
pub(crate) type Aside = Option<String>;

/// Whose files are used when both sides changed since they had the same.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wins {
    /// Those of a turn that just ended there.
    There,
    /// Those that changed, or if both did, what is here.
    Newer,
    /// What is here, whatever changed.
    Here,
}

/// The copy that a machine has of one checkout.
pub(crate) struct Copy {
    pub remote: Remote,
    pub root: PathBuf,
    rel: String,
    /// How long the machine may be away in the middle of something.
    limit: Duration,
}

impl Copy {
    /// `None` when the checkout is no sandbox of the Space at `home`: then it stays here.
    pub fn of(remote: Remote, home: &Path, root: &str, limit: Duration) -> Option<Self> {
        let root = PathBuf::from(root);
        let rel = root.strip_prefix(home.join("sandboxes")).ok()?;
        let rel = rel.to_str()?.to_owned();
        Some(Self {
            remote,
            root,
            rel,
            limit,
        })
    }

    async fn here(&self) -> io::Result<State> {
        let root = self.root.clone();
        blocking(move || carry::state(&root)).await
    }

    pub async fn shown(&self) -> io::Result<Shown> {
        let show = Ask::Show {
            rel: self.rel.clone(),
        };
        let shown = self
            .remote
            .patiently(self.limit, || self.remote.ask(&show))
            .await;
        parsed(shown?)
    }

    /// Have the machine hold what is here, with everything it needs to work on it. Returns where
    /// that is there.
    pub async fn send(&self, setup: Vec<Hook>) -> io::Result<(String, Aside)> {
        let mut aside = None;
        let mut shown = self.shown().await?;
        if shown.copy.is_none() {
            self.make(&shown.source).await?;
            self.remote.hosts.moved.send_replace(());
            shown = self.shown().await?;
        }
        let copy = |shown: Shown| {
            shown
                .copy
                .ok_or_else(|| io::Error::other("it is not there"))
        };
        let mut there = copy(shown)?;
        if (there.carried.as_ref()).is_some_and(|carried| *carried != there.now) {
            aside = self.take(Wins::Newer).await?;
            there = copy(self.shown().await?)?;
        }
        let here = self.here().await?;
        if there.now != here || there.carried.is_none() {
            let (root, state) = (self.root.clone(), here.clone());
            let file = blocking(move || {
                let file = tempfile::tempfile()?;
                carry::pack_state(&root, &state, &there.tips, file.try_clone()?)?;
                Ok(file)
            });
            let pack = self.remote.put(&file.await?, self.limit).await?;
            let adopt = Ask::Adopt {
                rel: self.rel.clone(),
                state: here,
                pack,
            };
            (self.remote)
                .patiently(self.limit, || self.remote.ask(&adopt))
                .await?;
        }
        if !there.set_up {
            let setup = Ask::Setup {
                rel: self.rel.clone(),
                hooks: setup,
            };
            self.remote.ask(&setup).await?;
        }
        Ok((there.root, aside))
    }

    async fn make(&self, has: &[String]) -> io::Result<()> {
        let (root, has) = (self.root.clone(), has.to_vec());
        let (file, mut make) = blocking(move || {
            let sandbox = Sandbox::of(&root)?.ok_or_else(|| io::Error::other("no sandbox"))?;
            let source = sandbox.source();
            let git = |dir: &Path, args: &[&str]| sei_worker::checkout::git(dir, args);
            let commit = git(
                &root,
                &["rev-parse", "--verify", "refs/remotes/sei/base^{commit}"],
            )?;
            let all = git(
                &source,
                &[
                    "for-each-ref",
                    "--format=%(objectname) %(refname:lstrip=3)",
                    "refs/remotes/origin",
                ],
            )?;
            let origin: BTreeMap<String, String> = (all.lines())
                .filter_map(|line| line.split_once(' '))
                .filter(|(_, name)| *name != "HEAD")
                .map(|(id, name)| (name.to_owned(), id.to_owned()))
                .collect();
            let settings = sandbox.home().join(".gitconfig");
            let setting = |name: &str| {
                let settings = settings.to_string_lossy();
                git(&source, &["config", "--file", &settings, name]).ok()
            };
            let make = Make {
                rel: String::new(),
                pack: String::new(),
                // Its name now, so that no other one is in the way of it.
                branch: carry::state(&root)?
                    .branch
                    .unwrap_or_else(|| "start".into()),
                url: git(&root, &["config", "remote.origin.url"]).ok(),
                name: setting("user.name"),
                email: setting("user.email"),
                commit,
                origin,
            };
            let mut want: Vec<&str> = vec![&make.commit];
            want.extend(make.origin.values().map(String::as_str));
            let file = tempfile::tempfile()?;
            carry::pack(&source, &want, &has, file.try_clone()?)?;
            Ok((file, make))
        })
        .await?;
        make.rel.clone_from(&self.rel);
        make.pack = self.remote.put(&file, self.limit).await?;
        let make = Ask::Make(Box::new(make));
        (self.remote)
            .patiently(self.limit, || self.remote.ask(&make))
            .await
            .map(drop)
    }

    /// Have here what the machine holds. Files that are replaced or not used get a name.
    pub async fn take(&self, wins: Wins) -> io::Result<Aside> {
        let Some(there) = self.shown().await?.copy else {
            return Err(io::Error::other("the machine has no copy of it any more"));
        };
        let here = self.here().await?;
        if there.carried.as_ref() == Some(&there.now) && wins != Wins::There {
            return Ok(None);
        }
        if there.now == here {
            return self.agree(there.now).await.map(|()| None);
        }
        let root = self.root.clone();
        let has = blocking(move || carry::tips(&root)).await?;
        let capture = Ask::Capture {
            rel: self.rel.clone(),
            has,
        };
        let captured = (self.remote)
            .patiently(self.limit, || self.remote.ask(&capture))
            .await?;
        let captured: Captured = parsed(captured)?;
        captured.state.check()?;
        let file = self.remote.pull(&captured, self.limit).await?;
        let moved_on = there.carried.as_ref() != Some(&here);
        let ours = wins == Wins::Here || wins == Wins::Newer && moved_on;
        let (root, state) = (self.root.clone(), captured.state.clone());
        let aside = blocking(move || {
            carry::unpack(&root, file)?;
            let aside = match ours {
                true => Some(&state.commit),
                false => moved_on.then_some(&here.commit),
            };
            let name = aside.map(|id| (format!("refs/sei/aside/{}", &id[..12]), id));
            if let Some((name, id)) = &name {
                carry::name(&root, &[(name.clone(), Some(id.as_str()))])?;
            }
            if !ours {
                carry::adopt(&root, &state)?;
            }
            Ok(name.map(|(name, _)| name))
        })
        .await?;
        // Only once it is here.
        self.agree(captured.state).await?;
        let _ = self
            .remote
            .ask(&Ask::Drop {
                pack: captured.pack,
            })
            .await;
        Ok(aside)
    }

    async fn agree(&self, state: State) -> io::Result<()> {
        let agree = Ask::Agree {
            rel: self.rel.clone(),
            state,
        };
        (self.remote)
            .patiently(self.limit, || self.remote.ask(&agree))
            .await
            .map(drop)
    }

    pub async fn remove(&self) -> io::Result<()> {
        let remove = Ask::Remove {
            rel: self.rel.clone(),
        };
        self.remote.ask(&remove).await.map(drop)
    }
}
