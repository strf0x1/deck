//! The plain approval vocabulary: what a request is, what can be decided,
//! what a grant allows, and the timing settings.
//!
//! The design choice: these types are the wire and disk shapes as well as the
//! view's model, so none of them carry a clock, a socket or a lock.

use serde::{Deserialize, Serialize};
use std::time::Duration;

/// How long a pending item waits for a decision while a window is attached.
pub const HOLD: Duration = Duration::from_secs(20);
/// How long a pending item stays decidable. A year stands for "until the user
/// comes back": an item leaves when it is decided, withdrawn, or its task stops
/// (ADR 0004 §5). It stays a time because the item's record carries one.
pub const PENDING: Duration = Duration::from_secs(365 * 24 * 60 * 60);
/// How long a settled item still answers an agent that asks late.
pub const KEEP: Duration = Duration::from_secs(5 * 60);
/// How long an allow-once grant may be used by a retry.
pub const ONCE: Duration = Duration::from_secs(60);
/// How long an allow-for-five-minutes grant lives.
pub const TIMED: Duration = Duration::from_secs(5 * 60);
/// How long an allow-for-task grant lives. A task grant is not unbounded
/// (ADR 0004 §5): a long build may outlive the run that asked for it, but a
/// destination approved once is not approved forever.
pub const TASK: Duration = Duration::from_secs(12 * 60 * 60);

/// What a guest request is asking to do across the boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Details {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Host gateway fingerprint of the write's validated target and content.
    /// Read operations use their gateway/operation/destination authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    /// What the agent says it is publishing (ADR 0008 §7). It is guest-
    /// supplied description shown on the card; the gateway's bundle, not
    /// this, decides which commit lands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<Summary>,
}

/// A publish's bounded guest-supplied description: the commit subject and how
/// many commits are new.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub subject: String,
    pub count: u64,
}

/// How broad an allowance is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Once,
    Timed,
    Task,
    Project,
    /// The approval mode admitted a covered write without a card (ADR 0008
    /// §6). It is recorded for the boundary feed, never reusable authority.
    Default,
}

impl Scope {
    /// The wire name used by the boundary status endpoint and notifications.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Timed => "timed",
            Self::Task => "task",
            Self::Project => "project",
            Self::Default => "default",
        }
    }
}

/// What the human chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Once,
    Timed,
    Task,
    Project,
    Deny,
}

impl Decision {
    pub(super) fn scope(self) -> Option<Scope> {
        match self {
            Self::Once => Some(Scope::Once),
            Self::Timed => Some(Scope::Timed),
            Self::Task => Some(Scope::Task),
            Self::Project => Some(Scope::Project),
            Self::Deny => None,
        }
    }
}

/// The item's state. `allowed` carries the scope it was allowed for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Pending,
    Allowed(Scope),
    Denied,
    Expired,
    Withdrawn,
}

impl State {
    pub fn pending(&self) -> bool {
        *self == Self::Pending
    }
}

/// One boundary approval as `deckd` records it and a window shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    pub id: String,
    pub task: String,
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    pub gateway: String,
    pub operation: String,
    pub destination: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    #[serde(default)]
    pub details: Details,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub created_ms: u64,
    pub expires_ms: u64,
    /// Absolute deadline for the reusable grant created by this decision.
    /// This is distinct from `expires_ms`, which is the pending card's expiry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_expires_ms: Option<u64>,
    pub policy: u64,
    pub state: State,
    /// How many agents are long-polling this item through the guest's
    /// boundary status endpoint. The card says the agent is waiting while
    /// this is non-zero and that it has moved on otherwise.
    #[serde(default)]
    pub waiters: u32,
}

impl Approval {
    /// Whether two requests ask for the same thing and share a pending item.
    pub(super) fn same_request(&self, other: &Incoming) -> bool {
        self.task == other.task
            && self.gateway == other.gateway
            && self.operation == other.operation
            && self.destination == other.destination
            && self.credential == other.credential
            && self.details.identity == other.details.identity
    }
}

/// The gateway's classification of a GitHub write (ADR 0008 §6): whether it
/// is a write to the task's own branch, and the repository's visibility. Both
/// are host facts the queue cannot read itself; the mode is the daemon's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
    pub own_branch: bool,
    /// `Some(false)` is private. `None` means the gateway could not read the
    /// repository, which is treated like a public one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public: Option<bool>,
}

/// A gateway's request without the task record fields `deckd` adds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    pub gateway: String,
    pub operation: String,
    pub destination: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    #[serde(default)]
    pub details: Details,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<Coverage>,
}

impl Ask {
    pub(crate) fn into_incoming(
        self,
        task: String,
        project: String,
        session: Option<String>,
        approvals: Option<crate::github::Approvals>,
    ) -> Incoming {
        Incoming {
            task,
            project,
            session,
            gateway: self.gateway,
            operation: self.operation,
            destination: self.destination,
            credential: self.credential,
            details: self.details,
            reason: self.reason,
            coverage: self.coverage,
            approvals,
        }
    }
}

/// What the gateway asks `deckd`. `deckd` fills in the project and session
/// from the task record before it reaches the queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Incoming {
    pub task: String,
    #[serde(default)]
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    pub gateway: String,
    pub operation: String,
    pub destination: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    #[serde(default)]
    pub details: Details,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The gateway's own-branch/visibility classification, for a GitHub write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<Coverage>,
    /// The task's approval mode, filled from the live project file by `deckd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvals: Option<crate::github::Approvals>,
}

/// A live allowance. Task and project grants persist; once grants live in
/// memory for [`ONCE`] or until a request uses one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub gateway: String,
    pub operation: String,
    pub destination: String,
    /// Credential name, never its value. Legacy rules without a binding
    /// authorize only requests that do not use a credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    pub scope: Scope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_ms: Option<u64>,
    /// Once admission identity, held only in memory like the allowance itself.
    #[serde(skip)]
    pub reviewed: Option<Reviewed>,
}

/// The write-specific part of a Once allowance. The credential name is
/// bound on Grant for every scope; Once also binds the reviewed write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reviewed {
    pub identity: Option<String>,
}

impl Grant {
    /// A GitHub project rule names the repository (`owner/name`) and covers
    /// every `owner/name#branch` or `owner/name#pr<N>` the gateway asks about
    /// (ADR 0007 §3); every other grant matches its destination exactly.
    pub(super) fn matches(&self, request: &Incoming) -> bool {
        let destination = self.destination == request.destination
            || (self.gateway == GITHUB
                && self.scope == Scope::Project
                && request
                    .destination
                    .strip_prefix(self.destination.as_str())
                    .is_some_and(|detail| detail.starts_with('#')));
        let reviewed = self.scope != Scope::Once
            || self.reviewed.as_ref().is_some_and(|reviewed| reviewed.identity == request.details.identity);
        self.gateway == request.gateway
            && self.operation == request.operation
            && destination
            && self.credential == request.credential
            && reviewed
    }
}

/// The GitHub gateway's name in approvals and grants.
pub(super) const GITHUB: &str = "github";

/// The destination a GitHub project rule is written on: the repository part
/// of `owner/name#detail`, so Always allow trusts the repository rather than
/// one branch or pull request.
pub(super) fn github_repository(destination: &str) -> &str {
    destination.split_once('#').map_or(destination, |(repository, _)| repository)
}

/// Timing knobs, fixed in production and shortened in tests.
#[derive(Debug, Clone, Copy)]
pub struct Settings {
    pub hold: Duration,
    pub pending: Duration,
    pub keep: Duration,
    pub once: Duration,
    pub timed: Duration,
    pub task: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self { hold: HOLD, pending: PENDING, keep: KEEP, once: ONCE, timed: TIMED, task: TASK }
    }
}
