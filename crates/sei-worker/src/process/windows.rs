//! Processes that belong together, as Windows has them: job objects.
use process_wrap::tokio::{ChildWrapper, CommandWrap, CreationFlags, JobObject, KillOnDrop};
use std::{
    any::Any,
    fs::File,
    io,
    os::windows::io::{AsHandle, BorrowedHandle},
    path::{Path, PathBuf},
    pin::Pin,
    process::ExitStatus,
    process::Stdio,
    sync::Mutex,
    time::Duration,
};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

/// A console program gets no window of its own.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The PowerShell that is part of Windows.
pub fn powershell() -> io::Result<PathBuf> {
    let windows = std::env::var_os("SYSTEMROOT")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "SYSTEMROOT is not set"))?;
    Ok(Path::new(&windows).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
}

/// A job that this process owns. What a member starts is a member too and cannot leave. Windows ends
/// all of them when this is dropped, and also when this process dies.
#[derive(Debug)]
pub struct Guard {
    id: u32,
    job: Mutex<Box<dyn ChildWrapper>>,
}

/// Start `command` as the first member of a job. It does nothing before it is in there.
pub fn start(command: Command) -> io::Result<(Child, Guard)> {
    let mut command = CommandWrap::from(command);
    command
        .wrap(CreationFlags(CREATE_NO_WINDOW))
        .wrap(JobObject)
        .wrap(KillOnDrop);
    let mut job =
        command.spawn_with_child(|command| Ok(Box::new(First(Some(command.spawn()?), None))))?;
    let first: &mut dyn Any = job.inner_mut();
    let first = first
        .downcast_mut::<First>()
        .and_then(|first| first.0.take());
    let gone = || io::Error::other("the process is already gone");
    let child = first.ok_or_else(gone)?;
    let id = child.id().ok_or_else(gone)?;
    Ok((
        child,
        Guard {
            id,
            job: Mutex::new(job),
        },
    ))
}

/// Make `process`, which is there already, the first member of a job. What it starts from now on is a
/// member too. Only [`Guard::stop`], [`Guard::end`] and [`Guard::kill`] end them: they go on when the
/// guard is dropped.
pub fn hold(id: u32, process: File) -> io::Result<Guard> {
    let mut command = CommandWrap::from(Command::new(""));
    command.wrap(JobObject);
    let job = command.spawn_with_child(|_| Ok(Box::new(First(None, Some(process)))))?;
    Ok(Guard {
        id,
        job: Mutex::new(job),
    })
}

impl Guard {
    /// The process ID of the first member.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Whether the job still has a member that runs.
    pub async fn is_needed(&self) -> bool {
        !self.is_empty()
    }

    /// Wait up to `leave` for the members to go by themselves, and end those left. Windows has no
    /// way to ask a program without a window to stop, so there is no time for that. It returns once
    /// all are gone, however long that takes: others then get the files that they worked on.
    pub async fn stop(self, leave: Duration, _: Duration) {
        if !self.empty_within(leave).await {
            self.end().await;
        }
    }

    /// End all members and wait until they are gone.
    pub async fn end(&self) {
        self.kill();
        while !self.empty_within(Duration::from_secs(5)).await {
            self.kill();
        }
    }

    /// End all members. They may be there for a moment longer.
    pub fn kill(&self) {
        // If it fails, somebody still waits for them to be gone, and tries again.
        let _ = self.job.lock().expect("never poisoned").start_kill();
    }

    fn is_empty(&self) -> bool {
        let mut job = self.job.lock().expect("never poisoned");
        matches!(job.try_wait(), Ok(Some(_)))
    }

    async fn empty_within(&self, limit: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        while !self.is_empty() {
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        true
    }
}

/// The first member, until whoever started it takes it out, or a handle of it. Only the job is asked
/// about then.
#[derive(Debug)]
struct First(Option<Child>, Option<File>);

impl ChildWrapper for First {
    fn inner(&self) -> &dyn ChildWrapper {
        self
    }
    fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
        self
    }
    fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
        self
    }
    fn process_handle(&self) -> Option<BorrowedHandle<'_>> {
        match &self.0 {
            Some(child) => child.process_handle(),
            None => self.1.as_ref().map(AsHandle::as_handle),
        }
    }
    fn stdin(&mut self) -> &mut Option<ChildStdin> {
        unreachable!("whoever started it has it")
    }
    fn stdout(&mut self) -> &mut Option<ChildStdout> {
        unreachable!("whoever started it has it")
    }
    fn stderr(&mut self) -> &mut Option<ChildStderr> {
        unreachable!("whoever started it has it")
    }
    fn id(&self) -> Option<u32> {
        self.0.as_ref()?.id()
    }
    fn start_kill(&mut self) -> io::Result<()> {
        self.0.as_mut().map_or(Ok(()), Child::start_kill)
    }
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        (self.0.as_mut()).map_or(Ok(Some(ExitStatus::default())), Child::try_wait)
    }
    fn wait(&mut self) -> Pin<Box<dyn Future<Output = io::Result<ExitStatus>> + Send + '_>> {
        Box::pin(async {
            match &mut self.0 {
                Some(child) => child.wait().await,
                None => Ok(ExitStatus::default()),
            }
        })
    }
}

/// Wait until the first member of a job is gone, and say whether that was seen. Only for a job whose
/// owner has died: Windows ends all members then. The ID may be another process's by now, which can
/// make the answer `false`, never `true`, wrongly.
pub async fn gone_within(id: u32, limit: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if tokio::task::spawn_blocking(move || !is_there(id))
            .await
            .unwrap_or(false)
        {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Whether a process has this ID, whoever's it is. Where that cannot be found out, one has.
pub fn is_there(pid: u32) -> bool {
    let mut look = std::process::Command::new("tasklist");
    std::os::windows::process::CommandExt::creation_flags(&mut look, CREATE_NO_WINDOW);
    let out = (look
        .args(["/NH", "/FO", "CSV", "/FI"])
        .arg(format!("PID eq {pid}")))
    .stdin(Stdio::null())
    .output();
    out.map_or(true, |out| {
        // What it says when there is none is in the user's language.
        !out.status.success()
            || String::from_utf8_lossy(&out.stdout).contains(&format!("\",\"{pid}\",\""))
    })
}

/// Remove a temporary directory that a job had to itself. A process holds its files for a moment
/// after it was ended.
pub async fn clear(dir: &Path) -> io::Result<()> {
    for _ in 0..20 {
        match tokio::fs::remove_dir_all(dir).await {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {}
            done => return done,
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::fs::remove_dir_all(dir).await
}

/// Windows has no documented way to do that, so nothing was seen to stand still.
pub async fn suspend(_: u32, _: bool) -> io::Result<bool> {
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;

    /// A process whose own child outlives it, and the ID of that child.
    async fn parentless(dir: &Path) -> (Guard, u32) {
        let script = "$p = Start-Process ping -ArgumentList '-n','60','127.0.0.1' -PassThru \
                      -WindowStyle Hidden; Set-Content -Path pid -Value $p.Id";
        let args = ["-NoProfile", "-NonInteractive", "-Command", script];
        let mut command = tokio::process::Command::new("powershell");
        command
            .args(args)
            .current_dir(dir)
            .env_clear()
            .envs(base_env());
        let (mut first, guard) = start(command).unwrap();
        assert_eq!(first.id(), Some(guard.id()));
        assert!(first.wait().await.unwrap().success());
        let left = std::fs::read_to_string(dir.join("pid")).unwrap();
        let left = left.trim().parse().unwrap();
        assert!(is_there(left));
        (guard, left)
    }

    #[tokio::test]
    async fn what_a_process_left_behind_ends_with_its_guard() {
        let dir = tempfile::tempdir().unwrap();
        let (guard, left) = parentless(dir.path()).await;
        assert!(guard.is_needed().await);
        guard.stop(Duration::ZERO, Duration::ZERO).await;
        assert!(!is_there(left));

        let (guard, left) = parentless(dir.path()).await;
        assert!(!gone_within(left, Duration::from_millis(100)).await);
        drop(guard);
        assert!(gone_within(left, Duration::from_secs(5)).await);
    }

    /// Stands for a daemon that dies: the test below starts it, and it starts the rest.
    #[tokio::test]
    #[ignore = "started by another test"]
    async fn dies_with_a_job() {
        let dir = std::env::var_os("SEI_TEST_JOB").unwrap();
        let (guard, _) = parentless(Path::new(&dir)).await;
        std::fs::write(Path::new(&dir).join("ready"), "").unwrap();
        std::future::pending::<()>().await;
        drop(guard);
    }

    #[tokio::test]
    async fn nothing_goes_on_without_the_one_that_owns_the_job() {
        let dir = tempfile::tempdir().unwrap();
        let mut owner = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["dies_with_a_job", "--ignored"])
            .env("SEI_TEST_JOB", dir.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        // PowerShell alone can take 20 seconds to start.
        for _ in 0..600 {
            if dir.path().join("ready").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !dir.path().join("ready").exists() {
            owner.kill().unwrap();
            owner.wait().unwrap();
            panic!("the owner did not get ready");
        }
        let left = std::fs::read_to_string(dir.path().join("pid")).unwrap();
        let left = left.trim().parse().unwrap();
        assert!(is_there(left));
        owner.kill().unwrap();
        owner.wait().unwrap();
        assert!(gone_within(left, Duration::from_secs(5)).await);
    }

    #[tokio::test]
    async fn one_that_ends_by_itself_is_waited_for_and_keeps_its_exit_code() {
        let mut command = tokio::process::Command::new("cmd");
        command.args(["/c", "exit 7"]);
        let (mut first, guard) = start(command).unwrap();
        assert_eq!(first.wait().await.unwrap().code(), Some(7));
        guard.stop(Duration::from_secs(5), Duration::ZERO).await;
    }
}
