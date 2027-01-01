//! Rules that do something by themselves. What a rule says is in its versions, and none of these ever
//! changes. A person approves one as a whole, and only that one counts.
use crate::{
    id::{AgentId, ConnectorId, GateId, ProjectId, TriggerId, WorkItemId},
    policy::Budget,
    store::{Choice, Lane, Route, StoreCaller, StoreResult, Timing},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Most bytes of what one version says, the text of its precheck included.
pub const WHOLE: usize = 256 << 10;

/// What one version of a rule says.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub name: String,
    /// The Goal that it is for. Its budget and its end hold for the rule too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_id: Option<WorkItemId>,
    /// Who does it. A rule that looks for work for a Goal is done by the Bot that leads this one.
    pub bot_id: AgentId,
    /// What that may run on for this rule. Where each of them sends what it is told is looked up when
    /// somebody is asked to approve the version, and approved with it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on: Vec<Choice>,
    pub when: When,
    pub action: Action,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calendar: Option<Calendar>,
    /// It acts for each object by itself. Without this, all that was found is one piece of work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub each: Option<Each>,
    pub scope: Scope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<Budget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precheck: Option<Precheck>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum When {
    All(Vec<When>),
    Any(Vec<When>),
    Not(Box<When>),
    /// A time came, or a channel told of something.
    At(Timing),
    /// What a channel answers to a question that only reads. It wakes nobody.
    Asked {
        channel: ConnectorId,
        operation: String,
        #[serde(default)]
        with: serde_json::Map<String, serde_json::Value>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// Keep what was found.
    Observe {},
    Notify {
        channel: ConnectorId,
        text: String,
    },
    /// Work of its own.
    Run {
        project_id: ProjectId,
        objective: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        done_when: Option<String>,
    },
    /// Go on with a Task that is there.
    Continue {
        task_id: WorkItemId,
    },
    /// Wake the Bot, which looks whether there is something to do.
    Discover {
        question: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Calendar {
    /// An IANA time zone.
    pub zone: String,
    pub period: Period,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Period {
    Day,
    Week,
    Month,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Each {
    /// Such as `pull_request`, or `pull_request@commit` for each commit of one.
    pub object: String,
    /// For how many of them, in one period of the calendar or else in this many hours.
    pub most: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hours: Option<u32>,
}

/// What the rule reaches. Each of the four is allowed by itself, and none of them brings another.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    #[serde(default)]
    pub reads: BTreeSet<Source>,
    /// The projects in which it makes or suggests Tasks.
    #[serde(default)]
    pub creates: BTreeSet<ProjectId>,
    /// The projects in which something runs for it.
    #[serde(default)]
    pub runs: BTreeSet<ProjectId>,
    /// The channels to which it sends.
    #[serde(default)]
    pub sends: BTreeSet<ConnectorId>,
    /// Only these, whatever else is found later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objects: Option<BTreeSet<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Channel(ConnectorId),
    Project(ProjectId),
}

/// A script that says whether there is anything to do, as it was when the version was written.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Precheck {
    pub script: String,
    /// What the script runs, each with the SHA-256 of what was approved.
    #[serde(default)]
    pub needs: std::collections::BTreeMap<String, String>,
    /// The files and folders that it may read.
    #[serde(default)]
    pub reads: BTreeSet<String>,
}

/// Something that the rule is about to do. A [`Route`] is what that would run on and where that one
/// sends what it is told, both as they are at this moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Deed {
    Read(Source),
    Create(ProjectId),
    Run(ProjectId, Route),
    Send(ConnectorId),
    /// Its Bot looks, and is told of what was found.
    Wake(Route),
    /// What it suggests in this project begins without asking. Approving the rule does not allow that.
    Begin(ProjectId, Route),
}

/// One thing that the rule may run on in a project, and where that sends what it is told. Nothing is
/// put together of two of them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleRoute {
    /// Without one, it is what its Bot runs on when the rule wakes that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ProjectId>,
    #[serde(flatten)]
    pub route: Route,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomationChange {
    /// A new rule, or another version of `id` for whoever saw that `seen` was the last one.
    Write {
        id: Option<TriggerId>,
        seen: u32,
        rule: Box<Rule>,
    },
    /// Another rule that says the same. Nobody approved that one.
    Copy {
        id: TriggerId,
        version: u32,
    },
    /// Have the draft approved.
    Ask {
        id: TriggerId,
        version: u32,
    },
    /// What was approved does not hold any longer, or with `on` only that it runs on this.
    Revoke {
        id: TriggerId,
        version: u32,
        #[serde(default)]
        on: Option<Choice>,
    },
    Pause {
        id: TriggerId,
    },
    Resume {
        id: TriggerId,
    },
    /// For good. What it did stays.
    Archive {
        id: TriggerId,
    },
    /// What this version suggests may begin without asking, or not any more.
    Let {
        id: TriggerId,
        version: u32,
        days: Option<u32>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationChanged {
    pub id: TriggerId,
    /// The last version there is.
    pub version: u32,
    /// Where somebody approves that one, if it waits for that.
    pub gate_id: Option<GateId>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AutomationView {
    pub id: TriggerId,
    /// The version that was approved, and the one that is not yet.
    pub approved: Option<AutomationVersion>,
    pub draft: Option<AutomationVersion>,
    pub gate_id: Option<GateId>,
    /// The rule and the version that it was copied from.
    pub copied_from: Option<(TriggerId, u32)>,
    pub paused_at: Option<String>,
    pub archived_at: Option<String>,
    /// Why it does nothing now, if so.
    pub lacks: Option<String>,
    /// Until when what it suggests begins without asking, by project.
    pub begins: Vec<(ProjectId, String)>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AutomationVersion {
    pub version: u32,
    pub rule: Rule,
    /// A device, or `host`.
    pub written_by: String,
    pub created_at: String,
    /// Each time that it was approved, the last one first.
    pub approvals: Vec<Approval>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Approval {
    pub gate_id: GateId,
    pub scope: Scope,
    /// What it may run on, as the card showed it.
    pub on: Vec<RuleRoute>,
    /// The Goal or the Task that its Bot led then. The approval ends when another one leads that.
    pub lead_of: Option<WorkItemId>,
    pub member: String,
    pub device: Option<String>,
    pub approved_at: String,
    pub revoked_at: Option<String>,
    pub revoked_reason: Option<String>,
}

/// Nothing here starts anything.
#[allow(async_fn_in_trait)]
pub trait AutomationStore {
    async fn change_automation(
        &self,
        caller: &StoreCaller,
        key: &str,
        change: &AutomationChange,
        lanes: &[Lane],
    ) -> StoreResult<AutomationChanged>;
    async fn automations(&self) -> StoreResult<Vec<AutomationView>>;
    /// All that the rule ever said, the last version first.
    async fn automation_versions(&self, id: TriggerId) -> StoreResult<Vec<AutomationVersion>>;
    /// Why this version may not do this now, if so. Everything that acts for a rule asks here first.
    /// With a fixed list of objects, `object` has to be one of them.
    async fn automation_lacks(
        &self,
        id: TriggerId,
        version: u32,
        deed: Deed,
        object: Option<&str>,
    ) -> StoreResult<Option<String>>;
}
