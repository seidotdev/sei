use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};
use thiserror::Error;
use ulid::Ulid;

#[derive(Debug, Error)]
#[error("expected {prefix} followed by a canonical 26-character ULID")]
pub struct InvalidId {
    prefix: &'static str,
}

fn parse_id(text: &str, prefix: &'static str) -> Result<Ulid, InvalidId> {
    let suffix = text.strip_prefix(prefix).ok_or(InvalidId { prefix })?;
    let id = Ulid::from_string(suffix).map_err(|_| InvalidId { prefix })?;
    if id.to_string() != suffix {
        return Err(InvalidId { prefix });
    }
    Ok(id)
}

/// Generates ordered IDs with a clock and 80 bits of entropy supplied by the host.
#[derive(Default, Debug)]
pub struct IdGenerator {
    last: Option<Ulid>,
}

#[derive(Debug, Error)]
pub enum GenerationError {
    #[error("timestamp exceeds the ULID range")]
    Timestamp,
    #[error("ULID sequence exhausted for this millisecond")]
    Exhausted,
}

impl IdGenerator {
    fn next(
        &mut self,
        millis: u64,
        entropy: impl FnOnce() -> [u8; 10],
    ) -> Result<Ulid, GenerationError> {
        if millis >= 1 << Ulid::TIME_BITS {
            return Err(GenerationError::Timestamp);
        }
        let next = match self.last {
            Some(last) if millis <= last.timestamp_ms() => {
                last.increment().map_err(|_| GenerationError::Exhausted)?
            }
            _ => {
                let mut bytes = [0; 16];
                bytes[6..].copy_from_slice(&entropy());
                Ulid::from_parts(millis, u128::from_be_bytes(bytes))
            }
        };
        self.last = Some(next);
        Ok(next)
    }
}

macro_rules! define_entity_id {
    ($name:ident, $prefix:literal) => {
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(Ulid);

        impl $name {
            /// Generate an ordered ID using the caller's clock and generator.
            pub fn generate_at(
                generator: &mut IdGenerator,
                millis: u64,
                entropy: impl FnOnce() -> [u8; 10],
            ) -> Result<Self, GenerationError> {
                generator.next(millis, entropy).map(Self)
            }

            /// The ID without its prefix, where text would be too long.
            pub fn to_bytes(self) -> [u8; 16] {
                self.0.to_bytes()
            }
        }

        impl FromStr for $name {
            type Err = InvalidId;
            fn from_str(text: &str) -> Result<Self, Self::Err> {
                parse_id(text, $prefix).map(Self)
            }
        }

        impl TryFrom<String> for $name {
            type Error = InvalidId;
            fn try_from(text: String) -> Result<Self, Self::Error> {
                text.parse()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}{}", $prefix, self.0)
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> Self {
                id.to_string()
            }
        }
    };
}

/// Every Agent has one Session, and every Session is of one Agent: both IDs end the same.
impl From<AgentId> for SessionId {
    fn from(agent: AgentId) -> Self {
        Self(agent.0)
    }
}

impl From<SessionId> for AgentId {
    fn from(session: SessionId) -> Self {
        Self(session.0)
    }
}

impl SessionId {
    /// The Agent whose Session this is.
    pub fn agent(self) -> AgentId {
        self.into()
    }
}

define_entity_id!(SpaceId, "spc_");
define_entity_id!(HostId, "hst_");
define_entity_id!(DeviceId, "dev_");
define_entity_id!(ProjectId, "prj_");
define_entity_id!(ProjectHostId, "phs_");
define_entity_id!(WorkspaceId, "wks_");
define_entity_id!(CheckoutId, "chk_");
define_entity_id!(ExternalLinkId, "lnk_");
define_entity_id!(AgentId, "agt_");
define_entity_id!(SessionId, "ses_");
define_entity_id!(PhysicalSessionId, "psn_");
define_entity_id!(EventId, "evt_");
define_entity_id!(CheckpointId, "cpk_");
define_entity_id!(GateId, "gat_");
define_entity_id!(ConnectorId, "con_");
define_entity_id!(PluginId, "plg_");
define_entity_id!(RuleId, "rul_");
define_entity_id!(TriggerId, "trg_");
define_entity_id!(FlowId, "flw_");
define_entity_id!(ButtonId, "btn_");
define_entity_id!(PanelId, "pnl_");
define_entity_id!(DraftId, "dft_");
define_entity_id!(EffectId, "eff_");
define_entity_id!(HookId, "hok_");
define_entity_id!(RequestId, "prq_");
define_entity_id!(ChannelBindingId, "chn_");
define_entity_id!(WorkItemId, "wrk_");
define_entity_id!(WorkspaceSurfaceId, "srf_");
define_entity_id!(QueueItemId, "que_");
define_entity_id!(UploadId, "upl_");
