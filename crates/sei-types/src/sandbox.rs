//! Where a checkout is that nothing gets out of. Its place alone makes it one, for as long as it
//! exists, so whoever decides about it asks here.
use std::path::{Component, Path, PathBuf};

/// `<space>/sandboxes/<project>/<key>/work/<name>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    /// Holds everything of it, `work` too.
    pub dir: PathBuf,
    pub repo: PathBuf,
}

/// The sandbox that `path` names, by the first part that fits: what is inside one can use the
/// same names.
pub fn place(path: &Path) -> Option<Place> {
    let parts: Vec<_> = path.components().collect();
    let at = parts.windows(5).position(|part| {
        let name = |n: usize| part[n].as_os_str().to_str().unwrap_or_default();
        name(0) == "sandboxes"
            && name(1)
                .strip_prefix("prj_")
                .is_some_and(|id| id.len() == 26)
            && name(2).len() == 16
            && name(2).bytes().all(|b| b.is_ascii_hexdigit())
            && name(3) == "work"
            && matches!(part[4], Component::Normal(_))
    })?;
    Some(Place {
        dir: parts[..at + 3].iter().collect(),
        repo: parts[..at + 5].iter().collect(),
    })
}
