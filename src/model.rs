//! Small shared vocabulary: message kinds, modes, access levels.

use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Sender name of the person who owns the group.
pub const OWNER: &str = "owner";
/// Sender name of notices written by this program.
pub const COORDINATOR: &str = "coordinator";

macro_rules! text_enum {
    ($(#[$m:meta])* $name:ident { $($variant:ident = $text:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum $name { $(#[serde(rename = $text)] $variant),+ }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
            pub fn parse(s: &str) -> Option<Self> {
                match s { $($text => Some(Self::$variant),)+ _ => None }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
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

text_enum!(
    /// What a message is for. The kind, not the text, decides who runs next.
    Kind {
        User = "user",
        Question = "question",
        Answer = "answer",
        Delegation = "delegation",
        ProposalRequest = "proposal_request",
        Proposal = "proposal",
        CritiqueRequest = "critique_request",
        Critique = "critique",
        VoteRequest = "vote_request",
        Vote = "vote",
        SplitRequest = "split_request",
        Split = "split",
        PlanRequest = "plan_request",
        Plan = "plan",
        Implement = "implement",
        ReviewRequest = "review_request",
        Review = "review",
        ReportRequest = "report_request",
        Report = "report",
        ApprovalRequest = "approval_request",
        Notice = "notice",
    }
);

impl Kind {
    /// A finished turn on this kind sends its text back to the asking agent.
    pub fn expects_answer(self) -> bool {
        matches!(self, Kind::Question | Kind::Delegation)
    }

    /// Queued messages of this kind for one agent may share a single turn.
    pub fn can_batch(self) -> bool {
        matches!(self, Kind::Question | Kind::Answer)
    }
}

text_enum!(
    /// How an owner message is handled.
    Mode {
        Direct = "direct",
        Parallel = "parallel",
        Auto = "auto",
        Council = "council",
        Implement = "implement",
    }
);

impl Mode {
    /// Whether agents may message and delegate to each other under this root.
    pub fn allows_peers(self) -> bool {
        matches!(self, Mode::Auto)
    }
}

text_enum!(
    /// Where a message is shown: the owner's chat, or the one for what the
    /// agents say to each other.
    Room {
        Main = "main",
        Inner = "inner",
    }
);

text_enum!(TaskState {
    Running = "running",
    Completed = "completed",
    Failed = "failed",
    Cancelled = "cancelled",
});

text_enum!(
    /// `Uncertain` and `Interrupted` are never retried automatically: the side
    /// effect may already have happened.
    DeliveryState {
        Queued = "queued",
        Active = "active",
        Done = "done",
        Failed = "failed",
        Cancelled = "cancelled",
        Interrupted = "interrupted",
        Uncertain = "uncertain",
    }
);

text_enum!(DecisionStatus {
    Voting = "voting",
    Approved = "approved",
    Unresolved = "unresolved",
    Superseded = "superseded",
});

text_enum!(ApprovalStatus {
    Pending = "pending",
    Approved = "approved",
    Denied = "denied",
    Expired = "expired",
    Cancelled = "cancelled",
});

/// What a turn may change. Enforced by the runtime's own sandbox or permission
/// requests, not by the prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Access {
    ReadOnly,
    Write,
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, millis)
}

/// As stored in the database. A duration too long to store becomes the longest.
pub fn millis(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// A length in the signed type used for budgets and database counts.
pub fn count<T>(items: &[T]) -> i64 {
    i64::try_from(items.len()).unwrap_or(i64::MAX)
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Short form of an id for people.
pub fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// Cut to at most `max` characters, marking the cut.
pub fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        None => s.to_owned(),
        Some((at, _)) => format!("{}…", &s[..at]),
    }
}

/// Names for people: `a, b` or `nobody`.
pub fn list(names: &[String]) -> String {
    if names.is_empty() { "nobody".into() } else { names.join(", ") }
}
