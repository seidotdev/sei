//! Checkouts that nothing gets out of. What runs in one sees the system's programs, its own copy
//! of the repository and a home of its own. It has no network but the address of this Worker's
//! proxy, and sees no other process.
//!
//! A checkout is a sandbox because of where it is, for as long as it exists:
//! `<space>/sandboxes/<project>/<key>/work/<name>`. Every program started in one goes through
//! [`crate::process`], which asks [`Sandbox::of`], so none has to remember to.
use crate::checkout::{Created, git};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, BufRead, Read},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

/// Written last, so a directory with it is complete, and never readable from inside.
const OUTSIDE: &str = "outside";
pub(crate) const PROGRAMS: [&str; 6] = [
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/usr/bin",
    "/bin",
    "/usr/sbin",
    "/sbin",
];

/// The way out that this process offers to what it starts in a sandbox.
struct Reach {
    /// Of the proxy, on this machine.
    #[cfg_attr(windows, expect(dead_code, reason = "there are no sandboxes yet"))]
    port: u16,
    /// What this process alone writes, to be read inside.
    files: PathBuf,
}

static REACH: OnceLock<Reach> = OnceLock::new();

/// From now on, let sandboxes use the proxy at `port`, and read what is in `files`.
pub fn reach(port: u16, files: PathBuf) -> io::Result<()> {
    let files = files.canonicalize()?;
    let _ = REACH.set(Reach { port, files });
    Ok(())
}

/// In the Space, out of reach of every sandbox: the directories that `config.toml` lets all of
/// them read. A file, because each process that starts something in one has to know them.
const READ: &str = "sandbox-read.json";
const LIMITS: &str = "sandbox-limits.json";

/// What in a person's home is or holds a login, or is their own.
const PRIVATE: [&str; 19] = [
    ".aws",
    ".azure",
    ".cargo/credentials.toml",
    ".claude",
    ".claude.json",
    ".codex",
    ".config",
    ".docker",
    ".gitconfig",
    ".git-credentials",
    ".gnupg",
    ".kube",
    ".local/share/keyrings",
    ".local/share/opencode",
    ".netrc",
    ".npmrc",
    ".pi",
    ".ssh",
    "Library/Keychains",
];

/// The real place of `dir`, which every sandbox of `space` may read too, such as a compiler in
/// the home of the user.
pub fn readable(user: Option<&Path>, space: &Path, dir: &Path) -> io::Result<PathBuf> {
    let no = |why: &str| refuse(format!("{}: {why}", dir.display()));
    let user = user.and_then(|user| user.canonicalize().ok());
    let real = match (dir.strip_prefix("~"), &user) {
        (Ok(rest), Some(user)) => user.join(rest),
        _ => dir.to_owned(),
    };
    if !real.is_absolute() {
        return Err(no("give the whole path"));
    }
    let real = real.canonicalize().map_err(|e| no(&e.to_string()))?;
    if !real.is_dir() {
        return Err(no("it is not a folder"));
    }
    let crosses = |other: &Path| real.starts_with(other) || other.starts_with(&real);
    if crosses(&space.canonicalize()?) {
        return Err(no("it would show this Space"));
    }
    if let Some(user) = &user {
        if user.starts_with(&real) {
            return Err(no("it holds your home folder"));
        }
        if let Some(name) = PRIVATE.iter().find(|name| crosses(&user.join(name))) {
            return Err(no(&format!("~/{name} can hold a login")));
        }
    }
    Ok(real)
}

/// Have all sandboxes of `space` read these from now on, and no others.
pub fn share(space: &Path, dirs: &[PathBuf]) -> io::Result<()> {
    keep(space, READ, &json!(dirs))
}

/// What all sandboxes of a machine get of it together.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub struct Limits {
    /// Such as those of a graphics card. A sandbox has no others.
    pub devices: Vec<PathBuf>,
    /// The systemd slice they run in, which holds the limits.
    pub slice: Option<String>,
}

/// Have all sandboxes of `space` get this from now on.
pub fn limit(space: &Path, limits: &Limits) -> io::Result<()> {
    keep(space, LIMITS, &json!(limits))
}

fn keep(space: &Path, name: &str, what: &serde_json::Value) -> io::Result<()> {
    let staged = space.join(format!("{name}.{}", std::process::id()));
    fs::write(&staged, what.to_string())?;
    fs::rename(staged, space.join(name))
}

static OWN: OnceLock<u16> = OnceLock::new();

/// A port that one program in a sandbox may listen on, for itself.
pub fn own_port() -> io::Result<u16> {
    let port = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    Ok(*OWN.get_or_init(|| port))
}

fn refuse(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message.into())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sandbox {
    /// Holds everything of it. Only what is below `home`, `tmp` and `work/<name>` can change
    /// from inside.
    dir: PathBuf,
    repo: PathBuf,
}

impl Sandbox {
    /// The sandbox that `path` is in. A path that is in one by its name and leads elsewhere, or
    /// that cannot be resolved, is an error: nothing may run there.
    pub fn of(path: &Path) -> io::Result<Option<Self>> {
        let named = Self::named(path);
        let real = match path.canonicalize() {
            Ok(real) => Self::named(&real),
            Err(_) if named.is_none() => None,
            Err(e) => return Err(e),
        };
        match (named, real) {
            (Some(_), None) => Err(refuse(format!(
                "{} leads out of its sandbox",
                path.display()
            ))),
            (Some(named), Some(real)) if named.dir.canonicalize()? != real.dir => Err(refuse(
                format!("{} leads into another sandbox", path.display()),
            )),
            (_, real) => Ok(real),
        }
    }

    fn named(path: &Path) -> Option<Self> {
        let sei_types::sandbox::Place { dir, repo } = sei_types::sandbox::place(path)?;
        Some(Self { dir, repo })
    }

    pub fn repo(&self) -> &Path {
        &self.repo
    }

    /// What programs inside have as their home.
    pub fn home(&self) -> PathBuf {
        self.dir.join("home")
    }

    pub fn tmp(&self) -> PathBuf {
        self.dir.join("tmp")
    }

    fn space(&self) -> &Path {
        self.dir.ancestors().nth(3).unwrap_or(&self.dir)
    }

    /// `<space>/mirrors/<project>.git`, or for another repository of the project
    /// `<space>/mirrors/<project>+<its name>.git`.
    fn mirror(&self) -> PathBuf {
        let apart = self.apart();
        match apart.exists() {
            true => apart,
            false => self.mirrors().join(format!("{}.git", self.project())),
        }
    }

    fn mirrors(&self) -> PathBuf {
        self.space().join("mirrors")
    }

    fn project(&self) -> String {
        let project = self.dir.parent().unwrap_or(&self.dir);
        let name = project.file_name().unwrap_or_default();
        name.to_string_lossy().into_owned()
    }

    fn apart(&self) -> PathBuf {
        let name = self.repo.file_name().unwrap_or_default().to_string_lossy();
        self.mirrors()
            .join(format!("{}+{name}.git", self.project()))
    }

    /// What the user lets all sandboxes read, as far as it is still there.
    fn shared(&self) -> io::Result<Vec<PathBuf>> {
        let mut dirs: Vec<PathBuf> = match fs::read(self.space().join(READ)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            list => serde_json::from_slice(&list?)?,
        };
        dirs.retain(|dir| dir.canonicalize().is_ok_and(|real| real == *dir));
        Ok(dirs)
    }

    pub(crate) fn limits(&self) -> io::Result<Limits> {
        match fs::read(self.space().join(LIMITS)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Limits::default()),
            limits => Ok(serde_json::from_slice(&limits?)?),
        }
    }

    fn key(&self) -> String {
        let name = self.dir.file_name().unwrap_or_default();
        name.to_string_lossy().into_owned()
    }

    /// What to start in place of `program` in `cwd`: it takes the same arguments and becomes, or
    /// on Linux contains, `program`.
    pub fn prefix(&self, program: &OsStr, cwd: &Path) -> io::Result<Vec<OsString>> {
        let needs = self.needs(program)?;
        let mut line = system::line(self, &needs, cwd)?;
        let mut path: Vec<PathBuf> = needs.path;
        path.extend(PROGRAMS.map(PathBuf::from));
        let path = std::env::join_paths(path).map_err(io::Error::other)?;
        line.push("/usr/bin/env".into());
        for (name, value) in [
            ("HOME", self.home().into_os_string()),
            ("TMPDIR", self.tmp().into_os_string()),
            ("CLAUDE_CODE_TMPDIR", self.tmp().into_os_string()),
            ("PATH", path),
            // It could not replace itself anyway, and would only try in vain.
            ("DISABLE_AUTOUPDATER", "1".into()),
            ("DISABLE_UPDATES", "1".into()),
            ("PI_SKIP_VERSION_CHECK", "1".into()),
        ] {
            let mut set = OsString::from(format!("{name}="));
            set.push(value);
            line.push(set);
        }
        line.extend(system::START.iter().map(OsString::from));
        line.push(needs.program);
        Ok(line)
    }

    /// Where `program` is, and what else has to be readable for it to run.
    fn needs(&self, program: &OsStr) -> io::Result<Needs> {
        let mut needs = Needs {
            program: program.to_owned(),
            read: vec![self.mirror().join("objects")],
            path: Vec::new(),
        };
        if let Some(reach) = REACH.get() {
            needs.read.push(reach.files.clone());
        }
        let shared = self.shared()?;
        (needs.path).extend(shared.iter().map(|d| d.join("bin")).filter(|d| d.is_dir()));
        needs.read.extend(shared);
        if !program.as_encoded_bytes().contains(&b'/') {
            return Ok(needs);
        }
        let real = Path::new(program).canonicalize()?;
        needs.program = real.clone().into_os_string();
        Self::program(&self.dir, &real, &mut needs)?;
        Ok(needs)
    }

    /// What has to be readable for the program at `real` to run, besides what every sandbox can
    /// read, and where else to look for programs.
    pub(crate) fn needed(space: &Path, real: &Path) -> io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
        let mut needs = Needs {
            program: real.as_os_str().to_owned(),
            read: Vec::new(),
            path: Vec::new(),
        };
        Self::program(space, real, &mut needs)?;
        Ok((needs.read, needs.path))
    }

    /// Stands for the program at `path` and all that was installed with it, as it is on disk now.
    /// Whatever is written there makes it another one, also if it says the same version.
    pub fn print(space: &Path, path: &Path) -> io::Result<String> {
        let real = path.canonicalize()?;
        let mut left = Self::needed(space, &real)?.0;
        left.push(real);
        left.sort();
        left.dedup();
        let mut sum = Sha256::new();
        while let Some(path) = left.pop() {
            let about = fs::symlink_metadata(&path)?;
            sum.update(path.as_os_str().as_encoded_bytes());
            // Nobody can set the last one, so it tells even what was made to look the same.
            for n in told(&path, &about)? {
                sum.update(n.to_le_bytes());
            }
            if about.is_dir() {
                let mut inside = fs::read_dir(&path)?
                    .map(|one| Ok(one?.path()))
                    .collect::<io::Result<Vec<_>>>()?;
                inside.sort();
                left.extend(inside);
            }
        }
        Ok(data_encoding::HEXLOWER.encode(&sum.finalize()))
    }

    fn program(own: &Path, real: &Path, needs: &mut Needs) -> io::Result<()> {
        Self::with(own, real, needs);
        // A script needs what it is written for.
        let mut first = Vec::new();
        let start = fs::File::open(real)?.take(512);
        io::BufReader::new(start).read_until(b'\n', &mut first)?;
        let first = String::from_utf8_lossy(&first).into_owned();
        let mut words = (first.strip_prefix("#!").unwrap_or_default()).split_whitespace();
        let mut runs = words.next().map(PathBuf::from);
        if runs.as_deref() == Some(Path::new("/usr/bin/env")) {
            let name = words.find(|word| !word.starts_with('-'));
            let env = crate::process::base_env();
            let path = env.into_iter().find(|(name, _)| name == "PATH");
            runs = name.zip(path).and_then(|(name, (_, path))| {
                let mut found = std::env::split_paths(&path).map(|dir| dir.join(name));
                found.find(|file| file.is_file())
            });
            needs.path.extend(runs.as_ref().and_then(|runs| {
                let real = runs.canonicalize().ok()?;
                (!system::given(&real)).then(|| real.parent().map(Path::to_owned))?
            }));
        }
        if let Some(runs) = runs.and_then(|runs| runs.canonicalize().ok()) {
            Self::with(own, &runs, needs);
        }
        Ok(())
    }

    /// Have a program outside the system's directories readable, with what was installed with it.
    fn with(own: &Path, program: &Path, needs: &mut Needs) {
        if system::given(program) {
            return;
        }
        let owner = std::env::home_dir().and_then(|home| home.canonicalize().ok());
        // Never a directory that also holds the user's files or logins, or this Space.
        let shows = |home: &PathBuf, dir: &Path| {
            let crosses = |mine: PathBuf| dir.starts_with(&mine) || mine.starts_with(dir);
            home.starts_with(dir) || PRIVATE.iter().any(|name| crosses(home.join(name)))
        };
        let apart = |dir: &&Path| {
            !own.starts_with(dir) && !owner.as_ref().is_some_and(|home| shows(home, dir))
        };
        let packages = program
            .ancestors()
            .filter(|dir| dir.ends_with("node_modules"));
        let parent = program.parent();
        let installed = packages
            .last()
            .or_else(|| parent.filter(|dir| dir.ends_with("bin"))?.parent());
        // What scripts there load. The rest of it is of everything else that the user runs.
        let lib = installed.filter(|dir| dir.ends_with(".local"));
        let lib = lib.map(|dir| dir.join("lib")).filter(|lib| lib.is_dir());
        needs.read.extend(lib.filter(|lib| apart(&lib.as_path())));
        needs
            .read
            .push(installed.filter(apart).unwrap_or(program).to_owned());
    }

    /// Try whether this machine really keeps what runs here inside.
    pub fn check(&self) -> io::Result<()> {
        let outside = self.dir.join(OUTSIDE);
        fs::metadata(&outside)?;
        let line = self.prefix("sh".as_ref(), &self.repo)?;
        let test = "test -r . && : >\"$TMPDIR/.sei-check\" && rm \"$TMPDIR/.sei-check\" || exit 3; \
                    if cat \"$1\" || (: >>\"$1\"); then exit 4; fi 2>/dev/null; exit 0";
        let out = std::process::Command::new(&line[0])
            .args(&line[1..])
            .args(["-c", test, "sh"])
            .arg(&outside)
            .current_dir(&self.repo)
            .env_clear()
            .envs(crate::process::base_env())
            .stdin(std::process::Stdio::null())
            .output();
        let why = match out {
            Ok(out) if out.status.success() => return Ok(()),
            Ok(out) if out.status.code() == Some(4) => "it does not keep files apart".into(),
            Ok(out) => String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            Err(e) => e.to_string(),
        };
        Err(refuse(format!(
            "this machine cannot isolate a workspace, so nothing runs in it: {why}{}",
            system::HINT
        )))
    }

    /// What it can reach, for a person to read.
    pub fn describe(&self) -> Value {
        json!({
            "writes": [self.repo, self.home(), self.tmp()],
            "reads": ["the programs and libraries of this system", self.mirror().join("objects")],
            "reads_from_config": self.shared().unwrap_or_default(),
            "network": "only the credentials in `sei project outbound`, through Sei, during a turn",
            "hidden": ["your files, keychain and settings", "this Space", "other processes",
                "variables from `sei project env`"],
            "git": "its own repository; commits stay in it until you fetch them",
        })
    }

    /// Where Sei writes down what is about this sandbox. Nothing inside can read or change it.
    pub fn note(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// What its history comes from. All sandboxes of a project share it.
    pub fn source(&self) -> PathBuf {
        self.mirror()
    }

    /// Whether Sei made it, and made it whole.
    pub fn complete(&self) -> bool {
        fs::symlink_metadata(self.dir.join(OUTSIDE)).is_ok_and(|m| m.is_file())
    }

    /// Delete it. Files that a tool made read-only go too.
    pub fn remove(&self) -> io::Result<()> {
        let _one = CHANGING.lock().unwrap();
        self.remove_dir()?;
        let mirror = self.mirror();
        if self
            .dir
            .parent()
            .is_some_and(|all| fs::remove_dir(all).is_ok())
        {
            // It was the project's last one.
            let others_of = format!("{}+", self.project());
            let others = fs::read_dir(self.mirrors()).into_iter().flatten().flatten();
            let others = others
                .filter(|dir| dir.file_name().to_string_lossy().starts_with(&others_of))
                .map(|dir| dir.path());
            return others
                .chain([mirror])
                .try_for_each(|dir| match fs::remove_dir_all(dir) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                    _ => Ok(()),
                });
        }
        let base = format!("refs/sei/base/{}", self.key());
        git(&mirror, &["update-ref", "-d", &base]).map(drop)
    }

    fn remove_dir(&self) -> io::Result<()> {
        let gone = |done: io::Result<()>| match done {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
        if gone(fs::remove_dir_all(&self.dir)).is_ok() {
            return Ok(());
        }
        // Neither follows the links it finds.
        for (program, how) in system::UNLOCK {
            let _ = std::process::Command::new(program)
                .args([OsStr::new("-R"), OsStr::new(how), self.dir.as_os_str()])
                .stderr(std::process::Stdio::null())
                .status();
        }
        gone(fs::remove_dir_all(&self.dir))
    }
}

#[cfg(target_os = "macos")]
pub(crate) use system::PROFILE;

struct Needs {
    program: OsString,
    read: Vec<PathBuf>,
    path: Vec<PathBuf>,
}

/// What tells one state of a file from another.
#[cfg(unix)]
fn told(_: &Path, about: &fs::Metadata) -> io::Result<[u64; 5]> {
    use std::os::unix::fs::MetadataExt;
    Ok([
        about.mode().into(),
        about.ino(),
        about.size(),
        about.ctime() as u64,
        about.ctime_nsec() as u64,
    ])
}

/// What tells one state of a file from another. Whoever writes it can set the last two back.
#[cfg(windows)]
fn told(path: &Path, about: &fs::Metadata) -> io::Result<[u64; 5]> {
    use std::os::windows::fs::MetadataExt;
    Ok([
        about.file_attributes().into(),
        sei_os::fs::id(path)?.1,
        about.file_size(),
        about.creation_time(),
        about.last_write_time(),
    ])
}

/// Try whether sandboxes made below `space` would hold.
pub fn works(space: &Path) -> io::Result<()> {
    let _one = CHANGING.lock().unwrap();
    let at = space.join("sandboxes/prj_00000000000000000000000000/0000000000000000/work/check");
    fs::create_dir_all(&at)?;
    let sandbox = Sandbox::of(&at)?.ok_or_else(|| refuse("that is no place for a sandbox"))?;
    let tried = (|| {
        for dir in [
            sandbox.home(),
            sandbox.tmp(),
            sandbox.mirror().join("objects"),
        ] {
            fs::create_dir_all(dir)?;
        }
        fs::write(sandbox.dir.join(OUTSIDE), "")?;
        sandbox.check()
    })();
    let _ = sandbox.remove_dir();
    let _ = sandbox.dir.parent().map(fs::remove_dir);
    let _ = fs::remove_dir_all(sandbox.mirror());
    tried
}

/// The homes of all sandboxes in `all`, where the harnesses in them keep their own records.
pub fn homes(all: &Path) -> Vec<PathBuf> {
    let list = |dir: &Path| fs::read_dir(dir).into_iter().flatten().flatten();
    list(all)
        .flat_map(|project| list(&project.path()))
        .filter_map(|one| one.path().join("home").canonicalize().ok())
        .collect()
}

/// One is made or removed at a time, because those of a project share its mirror.
static CHANGING: Mutex<()> = Mutex::new(());

/// As [`create`], for a repository that is not the project's own folder. Its history stays apart.
pub fn create_apart(source: &Path, at: &Path, branch: &str, base: &str) -> io::Result<Created> {
    create_in(source, at, (branch, base), true, false)
}

/// As one of the two, for a commit that no other sandbox may see: it is only in this one.
pub fn create_alone(
    source: &Path,
    at: &Path,
    of: (&str, &str),
    apart: bool,
) -> io::Result<Created> {
    create_in(source, at, of, apart, true)
}

/// Make `at` a sandbox with the files of `source` as they are in `base`, on a new `branch`.
///
/// Its repository is its own. The history comes from a mirror that Sei keeps and that is only
/// read here, so nothing done inside can touch the repository it was made from.
// shortcut: files in Git LFS and submodules are not fetched; do that through the mirror when
// a project needs it.
pub fn create(source: &Path, at: &Path, branch: &str, base: &str) -> io::Result<Created> {
    create_in(source, at, (branch, base), false, false)
}

fn create_in(
    source: &Path,
    at: &Path,
    (branch, base): (&str, &str),
    apart: bool,
    alone: bool,
) -> io::Result<Created> {
    let _one = CHANGING.lock().unwrap();
    fs::create_dir_all(at)?;
    let sandbox = Sandbox::of(at)?
        .filter(|s| at.canonicalize().is_ok_and(|at| at == s.repo))
        .ok_or_else(|| refuse(format!("{} is no place for a sandbox", at.display())))?;
    if sandbox.complete() {
        sandbox.check()?;
        return Ok(Created::Adopted);
    }
    if apart {
        fs::create_dir_all(sandbox.apart())?;
    }
    match fill(&sandbox, source, (branch, base), alone) {
        Ok(()) => Ok(Created::Sandbox),
        Err(e) => {
            let _ = sandbox.remove_dir();
            let _ = sandbox.dir.parent().map(fs::remove_dir);
            Err(e)
        }
    }
}

fn fill(
    sandbox: &Sandbox,
    source: &Path,
    (branch, base): (&str, &str),
    alone: bool,
) -> io::Result<()> {
    // What an attempt that did not finish left. Nothing ran in it.
    sandbox.remove_dir()?;
    for dir in [&sandbox.repo, &sandbox.home(), &sandbox.tmp()] {
        sei_os::fs::home(dir)?;
    }
    let commit = format!("{base}^{{commit}}");
    let commit = git(source, &["rev-parse", "--verify", &commit])?;
    let mirror = sandbox.mirror();
    if !mirror.join("HEAD").exists() {
        fs::create_dir_all(&mirror)?;
        git(&mirror, &["init", "-q", "--bare", "--template="])?;
        // Others borrow objects from it that no ref here names.
        git(&mirror, &["config", "gc.auto", "0"])?;
    }
    // All sandboxes of the project can read what is in there.
    let base = (!alone).then(|| format!("+{commit}:refs/sei/base/{}", sandbox.key()));
    let all = "+refs/remotes/origin/*:refs/remotes/origin/*";
    let refs: Vec<&str> = base.as_deref().into_iter().chain([all]).collect();
    // Not by its whole path: Git on Windows does not take one that begins with `\\?\`.
    fetch(&mirror, Path::new("."), source, &refs)?;
    let outside = sandbox.dir.join(OUTSIDE);
    fs::write(&outside, "Nothing in this sandbox can read this.\n")?;
    let filled = populate(sandbox, source, &mirror, (&commit, branch), alone);
    if filled.is_err() {
        // Only a whole one may have it.
        fs::remove_file(&outside)?;
    }
    filled
}

/// `at` is where Git runs: in a sandbox it could not read `source`.
fn fetch(at: &Path, into: &Path, source: &Path, refs: &[&str]) -> io::Result<()> {
    let (into, source) = (
        format!("--git-dir={}", into.display()),
        source.to_string_lossy(),
    );
    let how = [
        &into,
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        // It may be a commit that no branch has.
        "--upload-pack=git -c uploadpack.allowAnySHA1InWant=true upload-pack",
        &source,
    ];
    git(at, &[&how, refs].concat()).map(drop)
}

fn populate(
    sandbox: &Sandbox,
    source: &Path,
    mirror: &Path,
    (commit, branch): (&str, &str),
    alone: bool,
) -> io::Result<()> {
    sandbox.check()?;
    let repo = &sandbox.repo;
    git(repo, &["init", "-q", "--template=", "-b", branch])?;
    let own = repo.join(".git");
    fs::create_dir_all(own.join("objects/info"))?;
    let objects = mirror.join("objects");
    fs::write(
        own.join("objects/info/alternates"),
        format!("{}\n", objects.display()),
    )?;
    if alone {
        // No program ran in there yet that could have left anything for Git to start.
        fetch(
            mirror,
            &own,
            source,
            &[&format!("+{commit}:refs/remotes/sei/base")],
        )?;
    }
    let there = git(
        mirror,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/remotes/origin",
        ],
    )?;
    let start = format!("{commit} refs/heads/{branch}\n{commit} refs/remotes/sei/base\n");
    fs::write(
        own.join("packed-refs"),
        format!("{start}{there}").trim_end().to_owned() + "\n",
    )?;
    if let Ok(url) = git(source, &["remote", "get-url", "origin"]) {
        let url = without_login(&url);
        git(repo, &["config", "remote.origin.url", &url])?;
        let all = "+refs/heads/*:refs/remotes/origin/*";
        git(repo, &["config", "remote.origin.fetch", all])?;
    }
    let settings = sandbox.home().join(".gitconfig");
    let settings = settings.to_string_lossy();
    for name in ["user.name", "user.email"] {
        if let Ok(value) = git(source, &["config", name]) {
            git(source, &["config", "--file", &settings, name, &value])?;
        }
    }
    git(repo, &["reset", "-q", "--hard"]).map(drop)
}

fn without_login(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) if scheme.starts_with("http") => {
            let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
            let host = host.rsplit('@').next().unwrap_or_default();
            format!("{scheme}://{host}/{path}")
        }
        _ => url.to_owned(),
    }
}

#[cfg(target_os = "macos")]
pub(crate) use system::CLOSE;

#[cfg(target_os = "macos")]
mod system {
    use super::{Needs, OsString, Path, PathBuf, REACH, Sandbox, io};

    pub const HINT: &str = "";
    pub const UNLOCK: [(&str, &str); 2] = [
        ("/usr/bin/chflags", "nouchg,nouappnd"),
        ("/bin/chmod", "u+rwX"),
    ];

    /// Another thread may start a program between the moment a file is opened and the moment it
    /// is marked as not for others: macOS has no single call for both. So nothing but the three
    /// that are meant is passed on.
    macro_rules! close {
        () => {
            "for f in /dev/fd/*; do f=${f##*/}; [ \"$f\" -gt 2 ] && eval \"exec $f>&-\"; done; "
        };
    }
    pub const CLOSE: &str = close!();

    /// Start the program with a second process beside it, in a group of its own. When the
    /// program is gone, that ends all that was started here, also what left the program's group:
    /// macOS lets a process signal exactly those in its own sandbox. Without that limit it would
    /// end every process of the user, so nothing starts where the starter, which is outside,
    /// can be signalled or is already gone.
    pub const START: [&str; 4] = [
        "/bin/sh",
        "-c",
        concat!(
            close!(),
            "if [ \"$PPID\" -le 1 ] || kill -0 \"$PPID\" 2>/dev/null; then \
         echo 'this sandbox does not hold: a program in it can reach others' >&2; exit 126; fi; \
         p=$$; (set -m; (trap '' HUP INT TERM; while kill -0 $p; do /bin/sleep 1; done; \
         kill -KILL -1) </dev/null >/dev/null 2>&1 &); exec \"$@\""
        ),
        "sh",
    ];

    pub const PROFILE: &str = include_str!("sandbox.sb");

    pub fn given(program: &Path) -> bool {
        ["/usr", "/bin", "/sbin", "/System", "/opt/homebrew"]
            .iter()
            .any(|dir| program.starts_with(dir))
    }

    /// Where `git` and the compilers really are.
    fn developer() -> Option<PathBuf> {
        let dir = Path::new("/var/db/xcode_select_link").canonicalize().ok()?;
        Some(
            match dir.parent().filter(|_| dir.ends_with("Contents/Developer")) {
                Some(app) => app.to_owned(),
                None => dir,
            },
        )
    }

    pub fn line(sandbox: &Sandbox, needs: &Needs, _cwd: &Path) -> io::Result<Vec<OsString>> {
        let mut line: Vec<OsString> = vec!["/usr/bin/sandbox-exec".into()];
        let mut profile = String::new();
        let read = needs.read.iter().cloned().chain(developer());
        let write = [sandbox.repo.clone(), sandbox.home(), sandbox.tmp()];
        let all = read
            .map(|p| (p, ""))
            .chain(write.map(|p| (p, " file-write*")));
        for (n, (path, more)) in all.enumerate() {
            let mut given = OsString::from(format!("-DP{n}="));
            given.push(path);
            line.push(given);
            profile += &format!(
                "(allow file-read* file-map-executable{more} (subpath (param \"P{n}\")))\n\
                 (allow file-read-metadata (path-ancestors (param \"P{n}\")))\n"
            );
            // Sei looks in there itself, so a link must not take its place.
            if !more.is_empty() {
                profile += &format!("(deny file-write-unlink (literal (param \"P{n}\")))\n");
            }
        }
        if let Some(reach) = REACH.get() {
            profile += &format!(
                "(allow network-outbound (remote tcp4 \"localhost:{}\"))\n",
                reach.port
            );
        }
        if let Some(port) = super::OWN.get() {
            profile += &format!(
                "(allow network-bind network-inbound (local tcp4 \"localhost:{port}\"))\n\
                 (allow network-outbound (remote tcp4 \"localhost:{port}\"))\n"
            );
        }
        line.extend(["-p".into(), format!("{PROFILE}{profile}").into()]);
        Ok(line)
    }
}

/// Windows has none yet, and nothing that is to be in one runs there.
#[cfg(windows)]
mod system {
    use super::{Needs, OsString, Path, Sandbox, io};

    pub const HINT: &str = "";
    pub const UNLOCK: [(&str, &str); 0] = [];
    pub const START: [&str; 0] = [];

    pub fn given(_: &Path) -> bool {
        false
    }

    pub fn line(_: &Sandbox, _: &Needs, _: &Path) -> io::Result<Vec<OsString>> {
        Err(crate::process::unheld("a workspace that is a sandbox"))
    }
}

#[cfg(target_os = "linux")]
mod system {
    use super::{Needs, OsString, Path, PathBuf, REACH, Sandbox, fs, io};
    use crate::filter::{self, OPEN};

    pub const HINT: &str = " (it needs bubblewrap at /usr/bin/bwrap, and user namespaces)";
    pub const UNLOCK: [(&str, &str); 1] = [("/bin/chmod", "u+rwX")];
    /// The kernel ends what is left when the first process of the namespace is gone.
    pub const START: [&str; 0] = [];

    pub fn given(program: &Path) -> bool {
        ["/usr", "/bin", "/sbin"]
            .iter()
            .any(|dir| program.starts_with(dir))
    }

    /// Where the filter is. Others may be reading it, so it is only ever there whole.
    fn filter(sandbox: &Sandbox) -> io::Result<PathBuf> {
        let (file, code) = (
            sandbox.note("filter"),
            filter::agent(std::env::consts::ARCH)?,
        );
        if fs::read(&file).ok().as_deref() != Some(&code) {
            let mut whole = tempfile::NamedTempFile::new_in(&sandbox.dir)?;
            io::Write::write_all(&mut whole, &code)?;
            whole.persist(&file)?;
        }
        Ok(file)
    }

    pub fn line(sandbox: &Sandbox, needs: &Needs, cwd: &Path) -> io::Result<Vec<OsString>> {
        let filter = filter(sandbox)?.into_os_string();
        let mut line: Vec<OsString> = ["/bin/sh", "-c", OPEN, "sh"].map(OsString::from).into();
        line.push(filter);
        let bwrap = [
            "/usr/bin/bwrap",
            "--seccomp",
            "3",
            "--unshare-user",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--unshare-net",
            "--unshare-cgroup-try",
            "--die-with-parent",
            "--cap-drop",
            "ALL",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
        ];
        line.extend(bwrap.map(OsString::from));
        for dir in ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc"] {
            line.extend(["--ro-bind-try", dir, dir].map(OsString::from));
        }
        let mut bind = |how: &str, path: &Path| {
            line.extend([OsString::from(how), path.into(), path.into()]);
        };
        let this = std::env::current_exe()?;
        let reach = REACH.get();
        for device in sandbox.limits()?.devices {
            bind("--dev-bind-try", &device);
        }
        for path in &needs.read {
            bind("--ro-bind", path);
        }
        if reach.is_some() {
            bind("--ro-bind", &this);
        }
        for path in [&sandbox.repo, &sandbox.home(), &sandbox.tmp()] {
            bind("--bind", path);
        }
        // The directories above these are made up, and what is written there would be lost.
        if sandbox.dir.starts_with("/tmp") {
            line.extend(["--remount-ro", "/tmp"].map(OsString::from));
        }
        line.extend(["--remount-ro", "/", "--chdir"].map(OsString::from));
        line.extend([cwd.into(), "--".into()]);
        if let Some(reach) = reach {
            line.extend([this.into(), "inside".into(), "--port".into()]);
            line.extend([reach.port.to_string().into(), "--socket".into()]);
            line.extend([crate::proxy::beside(&reach.files).into(), "--".into()]);
        }
        Ok(line)
    }
}

/// Run `program` where the network is only this process: pass what goes to `port` on to
/// `socket`, which leads outside. Returns the program's exit code.
pub async fn inside(port: u16, socket: PathBuf, program: Vec<OsString>) -> io::Result<i32> {
    let (first, args) = program
        .split_first()
        .ok_or_else(|| refuse("nothing to run"))?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    let mut child = tokio::process::Command::new(first).args(args).spawn()?;
    let passing = crate::proxy::accept(listener, socket);
    tokio::select! {
        status = child.wait() => {
            let status = status?;
            #[cfg(unix)]
            let signal = std::os::unix::process::ExitStatusExt::signal(&status).unwrap_or_default();
            // There every process ends with a code.
            #[cfg(windows)]
            let signal = 0;
            Ok(status.code().unwrap_or(128 + signal))
        }
        () = passing => unreachable!("it accepts for ever"),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_path_is_in_one_sandbox_or_in_none_and_never_leads_out() {
        let dir = tempfile::tempdir().unwrap();
        let space = dir.path().canonicalize().unwrap();
        let project = space.join("sandboxes/prj_01ARZ3NDEKTSV4RRFFQ69G5FAV");
        let one = project.join("0123456789abcdef/work/demo");
        let other = project.join("fedcba9876543210/work/demo");
        for dir in [&one.join("src"), &other, &space.join("elsewhere")] {
            fs::create_dir_all(dir).unwrap();
        }
        let of = |path: &Path| Sandbox::of(path).map(|found| found.map(|s| s.repo));
        assert_eq!(of(&one.join("src")).unwrap(), Some(one.clone()));
        assert_eq!(of(&space.join("elsewhere")).unwrap(), None);
        // By another name it is still the same one.
        symlink(&one, space.join("elsewhere/link")).unwrap();
        assert_eq!(
            of(&space.join("elsewhere/link/src")).unwrap(),
            Some(one.clone())
        );
        // What runs inside can put links there, and can remove what Sei asks about.
        for (name, to) in [
            ("out", space.join("elsewhere")),
            ("up", "../..".into()),
            ("across", other),
            ("gone", "nowhere".into()),
        ] {
            symlink(to, one.join(name)).unwrap();
            assert!(of(&one.join(name)).is_err(), "{name}");
        }
        // It cannot make a directory of its own count as another one.
        let made = one.join("sandboxes/prj_01ARZ3NDEKTSV4RRFFQ69G5FAV/0000000000000000/work/x");
        fs::create_dir_all(&made).unwrap();
        assert_eq!(of(&made).unwrap(), Some(one));
    }

    /// Only ever with the signal taken out: where the limit is missing, it would reach everything.
    #[cfg(target_os = "macos")]
    #[test]
    fn nothing_starts_where_signals_reach_out_of_the_sandbox() {
        let script = system::START[2].replace("kill -KILL -1", ":");
        assert_ne!(script, system::START[2]);
        assert!(!script.contains("KILL"), "{script}");
        let code = |profile: Option<&str>| {
            let mut line = vec!["/bin/sh", "-c", &script, "sh", "/usr/bin/true"];
            if let Some(profile) = profile {
                line.splice(0..0, ["/usr/bin/sandbox-exec", "-p", profile]);
            }
            let mut start = std::process::Command::new(line[0]);
            start.args(&line[1..]).status().unwrap().code()
        };
        let open =
            system::PROFILE.replace("(allow signal (target same-sandbox))", "(allow signal)");
        assert_ne!(open, system::PROFILE);
        assert_eq!(code(Some(system::PROFILE)), Some(0));
        assert_eq!(code(Some(&open)), Some(126));
        assert_eq!(code(None), Some(126));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_file_that_slipped_through_is_closed_and_errors_are_still_heard() {
        let script = format!(
            "exec 9</dev/null 60</dev/null; {} echo heard >&2; \
             for n in 9 60; do (: <&$n) 2>/dev/null && echo $n; done; :",
            system::CLOSE
        );
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .output();
        let out = out.unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "");
        assert_eq!(String::from_utf8_lossy(&out.stderr), "heard\n");
        assert!(system::START[2].starts_with(system::CLOSE));
    }

    #[test]
    fn only_folders_without_the_users_own_are_shared_with_sandboxes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (space, user) = (root.join("space"), root.join("users/me"));
        let tools = user.join(".rustup/toolchains/one");
        let repo = space.join("sandboxes/prj_01ARZ3NDEKTSV4RRFFQ69G5FAV/0123456789abcdef/work/x");
        for dir in [&repo, &tools.join("bin"), &user.join(".cargo/registry")] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::create_dir_all(user.join(".ssh/keys")).unwrap();
        fs::write(root.join("file"), "").unwrap();
        symlink(&tools, root.join("link")).unwrap();
        symlink(user.join(".ssh"), root.join("innocent")).unwrap();
        let ask = |dir: &Path| readable(Some(&user), &space, dir);
        for (dir, real) in [
            (root.join("link"), &tools),
            ("~/.rustup/toolchains/one".into(), &tools),
            ("~/.cargo/registry".into(), &user.join(".cargo/registry")),
        ] {
            assert_eq!(ask(&dir).unwrap(), *real);
        }
        for (dir, why) in [
            ("tools".into(), "whole path"),
            (root.join("nowhere"), "No such file"),
            (root.join("file"), "not a folder"),
            (root.clone(), "this Space"),
            (space.join("sandboxes"), "this Space"),
            ("/".into(), "this Space"),
            ("~".into(), "home folder"),
            (root.join("users"), "home folder"),
            ("~/.ssh/keys".into(), "~/.ssh can hold a login"),
            (root.join("innocent"), "~/.ssh can hold a login"),
            ("~/.cargo".into(), "~/.cargo/credentials.toml can hold"),
        ] {
            let said = ask(&dir).unwrap_err().to_string();
            assert!(said.contains(why), "{dir:?}: {said}");
        }

        let sandbox = Sandbox::of(&repo).unwrap().unwrap();
        assert!(sandbox.shared().unwrap().is_empty());
        share(&space, std::slice::from_ref(&tools)).unwrap();
        let needs = sandbox.needs("sh".as_ref()).unwrap();
        assert!(needs.read.contains(&tools) && needs.path == [tools.join("bin")]);
        // What has moved away is left out, not followed.
        fs::rename(&tools, root.join("moved")).unwrap();
        symlink(&user, &tools).unwrap();
        assert!(sandbox.shared().unwrap().is_empty());
    }

    #[test]
    fn a_login_in_an_address_stays_behind() {
        for (url, clean) in [
            ("https://me:key@host/a/b@c.git", "https://host/a/b@c.git"),
            ("https://key@host", "https://host/"),
            ("https://host/a.git", "https://host/a.git"),
            ("git@host:a/b.git", "git@host:a/b.git"),
        ] {
            assert_eq!(without_login(url), clean);
        }
    }
}
