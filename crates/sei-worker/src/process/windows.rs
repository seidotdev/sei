//! No program runs on Windows itself yet, so there is none to hold together or to end.
use super::runs_here;
use std::{convert::Infallible, io, path::Path, time::Duration};
use tokio::process::Child;

/// There is none yet.
#[derive(Debug)]
pub struct Guard(Infallible);

impl Guard {
    pub fn new(_: &Child) -> io::Result<Self> {
        Err(runs_here().expect_err("this is Windows"))
    }

    pub fn id(&self) -> u32 {
        match self.0 {}
    }

    pub async fn is_needed(&self) -> bool {
        match self.0 {}
    }

    pub async fn stop(self, _: Duration, _: Duration) {
        match self.0 {}
    }
}

/// Never seen.
pub async fn gone_within(_: u32, _: Duration) -> bool {
    false
}

/// Not known, which is no reason to say that it is gone.
pub fn is_there(_: u32) -> bool {
    true
}

pub async fn clear(dir: &Path) -> io::Result<()> {
    tokio::fs::remove_dir_all(dir).await
}

pub async fn suspend(_: u32, _: bool) -> io::Result<bool> {
    runs_here().map(|()| false)
}
