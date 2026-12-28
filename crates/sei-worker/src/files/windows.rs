//! Files of a workspace. There is no workspace on Windows itself yet.
use serde::Serialize;
use serde_json::Value;
use std::{convert::Infallible, path::Path};

#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// The path names something outside the workspace.
    Outside,
    /// Not done, and why. The harness may go on and try something else.
    Denied(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    File,
    Folder,
    /// Never followed.
    Link,
    Other,
}

/// What a folder holds under one name.
#[derive(Debug, Serialize)]
pub struct Entry {
    pub name: String,
    pub kind: Kind,
    pub byte_length: u64,
}

/// Whether the call changes a file.
pub fn writes(tool: &str) -> bool {
    matches!(tool, "sei_write" | "sei_edit")
}

/// There is none yet.
pub struct Workspace(Infallible);

impl Workspace {
    pub fn open(_: &Path) -> std::io::Result<Self> {
        Err(crate::process::runs_here().expect_err("this is Windows"))
    }

    pub fn call(&self, _: &str, _: &Value) -> Result<String, Refused> {
        match self.0 {}
    }

    pub fn entries(&self, _: &str) -> Result<Vec<Entry>, Refused> {
        match self.0 {}
    }

    pub fn bytes(&self, _: &str) -> Result<Vec<u8>, Refused> {
        match self.0 {}
    }
}
