//! The vocabulary of a job: who works, what state it is in, and what counts as
//! evidence. No I/O here.

pub mod evidence;
pub mod workflow;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// An enum that is stored and sent as text.
macro_rules! text_enum {
    ($(#[$m:meta])* $name:ident { $($(#[$v:meta])* $variant:ident = $text:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        pub enum $name { $($(#[$v])* #[serde(rename = $text)] $variant),+ }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }

            pub fn parse(s: &str) -> Option<Self> {
                match s { $($text => Some(Self::$variant),)+ _ => None }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl rusqlite::ToSql for $name {
            fn to_sql(&self, a: rusqlite::types::Assign<'_>) -> rusqlite::Result<()> {
                self.as_str().to_sql(a)
            }
        }

        impl rusqlite::types::FromSql for $name {
            fn column_result(v: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
                Self::parse(v.as_str()?).ok_or(rusqlite::types::FromSqlError::InvalidType)
            }
        }
    };
}

/// A number from the database with a name of its own, so ids are not mixed up.
macro_rules! number_id {
    ($(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub i64);

        impl rusqlite::ToSql for $name {
            fn to_sql(&self, a: rusqlite::types::Assign<'_>) -> rusqlite::Result<()> {
                self.0.to_sql(a)
            }
        }

        impl rusqlite::types::FromSql for $name {
            fn column_result(v: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
                v.as_i64().map(Self)
            }
        }
    };
}

number_id!(
    /// `J-00041`
    JobId
);
number_id!(
    /// `T-12`, unique across all jobs.
    TaskId
);
number_id!(ActionId);

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "J-{:05}", self.0)
    }
}

impl FromStr for JobId {
    type Err = ();

    /// `J-00041`, `j-41` and `41`.
    fn from_str(s: &str) -> Result<Self, ()> {
        let digits = s.strip_prefix("J-").or_else(|| s.strip_prefix("j-")).unwrap_or(s);
        let plain = !digits.is_empty() && digits.len() <= 12 && digits.bytes().all(|b| b.is_ascii_digit());
        digits.parse().ok().filter(|id| plain && *id > 0).map(Self).ok_or(())
    }
}

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "T-{}", self.0)
    }
}

impl FromStr for TaskId {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        let digits = s.strip_prefix("T-").or_else(|| s.strip_prefix("t-")).unwrap_or(s);
        digits.parse().ok().filter(|id| *id > 0).map(Self).ok_or(())
    }
}

text_enum!(
    /// The four backends. Which model or plan is behind one is its own matter.
    Agent {
        Claude = "claude",
        Codex = "codex",
        OpenCode = "opencode",
        Agy = "agy",
    }
);

impl Agent {
    /// Name for people.
    pub fn label(self) -> &'static str {
        match self {
            Agent::Claude => "Claude",
            Agent::Codex => "Codex",
            Agent::OpenCode => "OpenCode",
            Agent::Agy => "AGY",
        }
    }
}

text_enum!(
    /// Where a job stands as a whole. What it is doing is its [`Stage`].
    JobState {
        CreatingTopic = "creating_topic",
        Queued = "queued",
        Running = "running",
        WaitingApproval = "waiting_approval",
        Paused = "paused",
        Blocked = "blocked",
        Cancelling = "cancelling",
        Cancelled = "cancelled",
        Failed = "failed",
        Done = "done",
    }
);

impl JobState {
    /// Nothing more happens in this job unless the owner opens it again.
    pub fn is_final(self) -> bool {
        matches!(self, JobState::Cancelled | JobState::Failed | JobState::Done)
    }
}

text_enum!(Stage {
    Plan = "plan",
    PlanReview = "plan_review",
    Implement = "implement",
    CodeReview = "code_review",
    Test = "test",
    /// An independent look at the commit and its evidence, after the checks.
    QualityAudit = "quality_audit",
    Repair = "repair",
    Pr = "pr",
    Ci = "ci",
    Merge = "merge",
    Report = "report",
});

text_enum!(Mode {
    Quick = "quick",
    Full = "full",
    Council = "council",
    Research = "research",
    /// Like full, and the tested commit is audited before anything follows.
    Supervised = "supervised",
});

text_enum!(
    /// How far a project lets a job go.
    Completion {
        LocalOnly = "local_only",
        PrOnly = "pr_only",
        ManualMerge = "manual_merge",
    }
);

impl Completion {
    /// What a job ends with, in words for people.
    pub fn goal(self) -> &'static str {
        match self {
            Completion::LocalOnly => "a tested commit on this computer",
            Completion::PrOnly => "a pull request",
            Completion::ManualMerge => "a merge",
        }
    }
}

text_enum!(Outcome {
    ResearchComplete = "research_complete",
    LocalComplete = "local_complete",
    PrReady = "pr_ready",
    Merged = "merged",
});

text_enum!(
    /// What a turn may change. Enforced by the agent's own sandbox or by its
    /// permission requests, not by the prompt.
    Access {
        ReadOnly = "read_only",
        Write = "write",
    }
);

text_enum!(Role {
    Lead = "lead",
    /// Writes an independent plan for a council.
    Planner = "planner",
    /// Criticises the plans of the others in a council.
    Critic = "critic",
    PlanReviewer = "plan_reviewer",
    Implementer = "implementer",
    CodeReviewer = "code_reviewer",
    Tester = "tester",
    Advisor = "advisor",
    /// Audits a tested commit against the plan and the recorded evidence.
    QualityAuditor = "quality_auditor",
});

impl Role {
    /// Name for people.
    pub fn label(self) -> &'static str {
        match self {
            Role::Lead => "Lead",
            Role::Planner => "Planner",
            Role::Critic => "Critic",
            Role::PlanReviewer => "Plan reviewer",
            Role::Implementer => "Implementer",
            Role::CodeReviewer => "Code reviewer",
            Role::Tester => "Tester",
            Role::Advisor => "Advisor",
            Role::QualityAuditor => "Quality auditor",
        }
    }

    pub fn lane(self) -> Lane {
        match self {
            Role::Lead => Lane::Lead,
            Role::Implementer => Lane::Work,
            Role::PlanReviewer | Role::CodeReviewer => Lane::Review,
            // Not the session in which the same agent may have approved the code.
            Role::QualityAuditor => Lane::Audit,
            Role::Planner | Role::Critic | Role::Tester | Role::Advisor => Lane::Advice,
        }
    }
}

text_enum!(
    /// One agent has a session of its own for each of these in a job, so a
    /// reviewer does not remember having written the code.
    Lane {
        Lead = "lead",
        Work = "work",
        Review = "review",
        Audit = "audit",
        Advice = "advice",
    }
);

text_enum!(TaskState {
    /// Ready to run as soon as its requirements are done and there is room.
    Queued = "queued",
    Running = "running",
    /// Its turn is over, and tasks it asked for are not.
    Waiting = "waiting",
    Done = "done",
    Failed = "failed",
    Cancelled = "cancelled",
    /// Given to another agent or overtaken by a newer revision.
    Stale = "stale",
});

impl TaskState {
    pub fn is_over(self) -> bool {
        matches!(self, TaskState::Done | TaskState::Failed | TaskState::Cancelled | TaskState::Stale)
    }
}

text_enum!(
    /// What the owner is asked to decide.
    Gate {
        Plan = "plan",
        /// Accept a review that does not pass by itself: it found something, or
        /// nobody but the author's own agent could do it.
        Review = "review",
        PushPr = "push_pr",
        Merge = "merge",
        Reopen = "reopen",
        /// A writer was interrupted and left changes behind.
        Interrupted = "interrupted",
        /// A question of the lead.
        Decision = "decision",
        /// Which project a new job belongs to.
        Project = "project",
        /// A topic may or may not have been created.
        Topic = "topic",
        /// Trust one version of a skill that comes with a project.
        Skill = "skill",
        /// One command or edit an agent wants to make.
        Permission = "permission",
    }
);

text_enum!(GateState {
    Pending = "pending",
    Approved = "approved",
    Rejected = "rejected",
    Expired = "expired",
    /// What it was about has changed.
    Superseded = "superseded",
});

text_enum!(
    /// How far something is that is done outside the database.
    ActionState {
        Queued = "queued",
        Running = "running",
        Done = "done",
        /// It did not work, or was withdrawn.
        Failed = "failed",
    }
);

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, millis)
}

/// As stored in the database. A duration too long to store becomes the longest.
pub fn millis(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Lower-case SHA-256 of `text`.
pub fn hash(text: &str) -> String {
    Sha256::digest(text).iter().map(|b| format!("{b:02x}")).collect()
}

/// Cut to at most `max` characters, marking the cut.
pub fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        None => s.to_owned(),
        Some((at, _)) => format!("{}…", &s[..at]),
    }
}

/// The first characters of a commit id, for people.
pub fn short(sha: &str) -> &str {
    sha.get(..10).unwrap_or(sha)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_numbers_are_read_the_way_people_write_them() {
        assert_eq!(JobId(41).to_string(), "J-00041");
        for text in ["J-00041", "j-41", "41"] {
            assert_eq!(text.parse(), Ok(JobId(41)), "{text}");
        }
        for text in ["", "J-", "0", "-3", "+3", "J-4x", "9999999999999999"] {
            assert_eq!(text.parse::<JobId>(), Err(()), "{text}");
        }
    }

    #[test]
    fn clipping_counts_characters_and_marks_the_cut() {
        assert_eq!(clip("çok uzun", 8), "çok uzun");
        assert_eq!(clip("çok uzun", 3), "çok…");
    }
}
