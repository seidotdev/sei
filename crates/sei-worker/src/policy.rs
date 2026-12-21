//! Whether a harness may do what it asks. Pure: the driver supplies the request and acts on the
//! decision.
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
}

/// Access to a directory tree. Write implies read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub root: PathBuf,
    pub access: Access,
}

impl Grant {
    fn covers(&self, path: &Path, access: Access) -> bool {
        path.starts_with(&self.root) && (self.access == Access::Write || access == Access::Read)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny,
    /// A person can answer: ask them.
    Ask,
    /// Nobody can answer: refuse and end the run as blocked (exit 3).
    FailClosed,
}

#[derive(Clone, Debug, Default)]
pub struct Policy {
    /// Never allowed, whatever else is granted.
    pub deny: Vec<PathBuf>,
    pub granted: Vec<Grant>,
    pub interactive: bool,
    /// Allowed by a person for this session only.
    session: Vec<Grant>,
}

impl Policy {
    /// `subagent` marks a request from a subagent thread, which never uses session grants.
    pub fn decide(&self, path: &Path, access: Access, subagent: bool) -> Decision {
        if self.deny.iter().any(|d| path.starts_with(d)) {
            return Decision::Deny;
        }
        let session = if subagent { &[][..] } else { &self.session[..] };
        if self
            .granted
            .iter()
            .chain(session)
            .any(|g| g.covers(path, access))
        {
            return Decision::Allow;
        }
        if self.interactive {
            Decision::Ask
        } else {
            Decision::FailClosed
        }
    }

    /// Record a person's "allow for this session". It can never lift a denial.
    pub fn allow_for_session(&mut self, grant: Grant) {
        self.session.push(grant);
    }

    /// The policy a fork starts with: the same standing rules, no session grants.
    pub fn fork(&self) -> Self {
        Self {
            session: Vec::new(),
            ..self.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn session_grants_stay_inside_their_path_and_direction_and_are_not_inherited() {
        let mut policy = Policy {
            deny: vec![p("/repo/.git")],
            interactive: true,
            ..Policy::default()
        };
        assert_eq!(
            policy.decide(&p("/repo/src/a.rs"), Access::Write, false),
            Decision::Ask
        );
        policy.allow_for_session(Grant {
            root: p("/repo/src"),
            access: Access::Read,
        });
        policy.allow_for_session(Grant {
            root: p("/repo"),
            access: Access::Write,
        });
        assert_eq!(
            policy.decide(&p("/repo/src/a.rs"), Access::Write, false),
            Decision::Allow
        );
        // Path and direction are bounded.
        assert_eq!(
            policy.decide(&p("/repository/x"), Access::Read, false),
            Decision::Ask
        );
        let reader = Policy {
            session: vec![Grant {
                root: p("/repo/src"),
                access: Access::Read,
            }],
            ..Policy::default()
        };
        assert_eq!(
            reader.decide(&p("/repo/src/a.rs"), Access::Write, false),
            Decision::FailClosed
        );
        // A session grant never lifts a denial.
        assert_eq!(
            policy.decide(&p("/repo/.git/config"), Access::Write, false),
            Decision::Deny
        );
        // Subagents and forks do not inherit it.
        assert_eq!(
            policy.decide(&p("/repo/src/a.rs"), Access::Write, true),
            Decision::Ask
        );
        assert_eq!(
            policy
                .fork()
                .decide(&p("/repo/src/a.rs"), Access::Write, false),
            Decision::Ask
        );
        // Without a person to ask, an unauthorized request fails closed.
        let headless = Policy {
            interactive: false,
            ..policy.fork()
        };
        assert_eq!(
            headless.decide(&p("/repo/src/a.rs"), Access::Write, false),
            Decision::FailClosed
        );
    }
}
