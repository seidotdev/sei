//! A terminal in a workspace. There is none on Windows itself yet.
use crate::process::runs_here;
use sei_types::id::WorkspaceSurfaceId;
use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

pub struct Spec {
    pub surface: WorkspaceSurfaceId,
    pub socket: PathBuf,
    /// How long it goes on without a daemon.
    pub window: Duration,
    pub cols: u16,
    pub rows: u16,
    /// What runs in it, or else the user's login shell.
    pub program: Vec<String>,
}

pub async fn host(_: Spec) -> io::Result<()> {
    runs_here()
}

pub fn start(
    _: &Spec,
    _: &Path,
    _: Vec<(OsString, OsString)>,
) -> io::Result<tokio::process::Child> {
    Err(runs_here().expect_err("this is Windows"))
}
