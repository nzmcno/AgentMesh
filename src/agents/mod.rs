//! The connection to the four agents: one common contract, two protocols.
//!
//! Claude, OpenCode and Antigravity speak the Agent Client Protocol, Codex its
//! own app server protocol. Everything above this module sees only [`Turn`]s
//! and [`AgentEvent`]s.

pub mod acp;
pub mod codex;
pub mod health;
pub mod process;

use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::config::{self, AgentSettings, Config};
use crate::domain::{Access, Agent, clip};
use crate::redact::redact;

pub type TurnId = u64;

/// Reply text kept per turn; the rest is dropped with a marker.
const MAX_REPLY: usize = 256 * 1024;

/// One prompt for one agent session.
pub struct Turn {
    pub id: TurnId,
    pub access: Access,
    /// Runtime session to continue, if there is one.
    pub session: Option<String>,
    pub prompt: String,
    /// Put before the prompt when a new session has to be started.
    pub preamble: String,
    pub cancel: CancellationToken,
}

#[derive(Debug)]
pub enum AgentEvent {
    /// The session in use. `fresh` means earlier context is not in it.
    Session {
        turn: TurnId,
        native_id: String,
        fresh: bool,
    },
    Progress {
        turn: TurnId,
        text: String,
    },
    /// Dropping `reply` counts as a refusal.
    Permission {
        turn: TurnId,
        request: PermissionRequest,
        reply: oneshot::Sender<bool>,
    },
    Finished {
        turn: TurnId,
        result: Result<String, TurnError>,
    },
    /// A worker has ended and its process is gone.
    Stopped {
        worker: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Read,
    Edit,
    Execute,
    /// Deleting, moving, fetching and anything we cannot classify.
    Other,
}

#[derive(Debug, Clone)]
pub struct PermissionRequest {
    pub operation: Operation,
    /// What the owner is shown. Nothing may be left out here that matters.
    pub summary: String,
    /// The complete request; approvals are bound to its hash.
    pub detail: String,
    /// Files it says it will touch. Empty if it did not say.
    pub paths: Vec<PathBuf>,
}

/// Every field of a request that is not `known`, one per line, so that the owner
/// also sees what we do not understand.
fn fields(request: &Value, known: &[&str]) -> String {
    let all = request.as_object().into_iter().flatten();
    let rest = all.filter(|(name, value)| !known.contains(&name.as_str()) && !value.is_null());
    rest.map(|(name, value)| match value {
        Value::String(text) => format!("\n{name}: {text}"),
        value => format!("\n{name}: {value}"),
    })
    .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    NotInstalled,
    Start,
    Auth,
    RateLimit,
    Unsupported,
    Crashed,
    Timeout,
    Cancelled,
    Agent,
}

#[derive(Debug, Clone)]
pub struct TurnError {
    pub kind: ErrorKind,
    pub message: String,
    /// Once the agent has seen the prompt it may have acted on it, so a turn that
    /// writes must not simply be repeated.
    pub prompt_sent: bool,
}

impl TurnError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: clip(&redact(&message.into()), 600), prompt_sent: false }
    }

    pub fn sent(mut self) -> Self {
        self.prompt_sent = true;
        self
    }

    /// Trouble that may be gone in a moment.
    pub fn may_pass(&self) -> bool {
        matches!(self.kind, ErrorKind::Start | ErrorKind::Crashed | ErrorKind::Timeout)
    }
}

impl std::error::Error for TurnError {}

impl std::fmt::Display for TurnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match self.kind {
            ErrorKind::NotInstalled => "not installed",
            ErrorKind::Start => "could not start",
            ErrorKind::Auth => "needs you to sign in on the host",
            ErrorKind::RateLimit => "hit a usage limit",
            ErrorKind::Unsupported => "does not support this",
            ErrorKind::Crashed => "stopped unexpectedly",
            ErrorKind::Timeout => "took too long",
            ErrorKind::Cancelled => "was cancelled",
            ErrorKind::Agent => "reported an error",
        };
        if self.message.is_empty() { f.write_str(what) } else { write!(f, "{what}: {}", self.message) }
    }
}

/// Our own tools, offered to the agent as an MCP server it starts itself.
#[derive(Debug, Clone)]
pub struct ToolServer {
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Name of that server. Agents show our tools as `mcp__clawmesh__…` or similar.
pub const TOOL_SERVER: &str = "clawmesh";

/// Everything a worker needs to know about its agent.
#[derive(Clone)]
pub struct Context {
    pub agent: Agent,
    pub settings: AgentSettings,
    pub workspace: PathBuf,
    pub spec: process::Spec,
    pub tools: Option<ToolServer>,
    pub start_timeout: Duration,
    pub turn_timeout: Duration,
    pub cancel_grace: Duration,
    pub events: mpsc::Sender<AgentEvent>,
}

impl Context {
    /// Resolve the executable and collect the settings for one agent.
    pub fn new(
        cfg: &Config,
        agent: Agent,
        workspace: PathBuf,
        tools: Option<ToolServer>,
        events: mpsc::Sender<AgentEvent>,
    ) -> Result<Self, TurnError> {
        let settings = cfg
            .agents
            .get(&agent)
            .cloned()
            .ok_or_else(|| TurnError::new(ErrorKind::NotInstalled, "this agent is not configured"))?;
        let command = settings.command(agent);
        let program = config::resolve_command(command)
            .ok_or_else(|| TurnError::new(ErrorKind::NotInstalled, format!("{command} was not found")))?;
        let spec = process::Spec {
            program,
            args: settings.args(agent),
            env_pass: settings.env_pass.clone(),
            env: settings.env.clone().into_iter().collect(),
            groups: Some(cfg.groups()),
        };
        Ok(Self {
            agent,
            tools: tools.filter(|_| settings.mcp),
            settings,
            workspace,
            spec,
            start_timeout: cfg.orchestration.start_timeout(),
            turn_timeout: cfg.orchestration.turn_timeout(),
            cancel_grace: cfg.orchestration.cancel_grace(),
            events,
        })
    }

    async fn emit(&self, event: AgentEvent) {
        // Only fails when the coordinator is gone, and then nobody cares.
        let _ = self.events.send(event).await;
    }
}

/// A started agent process speaking one of the protocols.
pub(crate) trait Connection: Sized + Send {
    fn start(cx: &Context, cancel: &CancellationToken) -> impl Future<Output = Result<Self, TurnError>> + Send;
    fn run(&mut self, cx: &Context, turn: &Turn) -> impl Future<Output = Result<String, TurnError>> + Send;
    /// Keeps the connection drained between turns; returns when it has died.
    fn idle(&mut self) -> impl Future<Output = ()> + Send;
    fn shutdown(self, grace: Duration) -> impl Future<Output = ()> + Send;
}

/// Answer turns until the channel closes. The process is only a cache: it is
/// started when there is something to do, and what has to last is stored by the
/// coordinator as soon as it is known.
pub async fn work(cx: Context, mut turns: mpsc::Receiver<Turn>) {
    while let Some(turn) = turns.recv().await {
        match cx.agent {
            Agent::Codex => serve::<codex::Codex>(&cx, turn, &mut turns).await,
            Agent::Claude | Agent::OpenCode | Agent::Agy => serve::<acp::Acp>(&cx, turn, &mut turns).await,
        }
    }
}

/// Start a process for `first` and reuse it until it dies, misbehaves, or the
/// channel closes.
async fn serve<C: Connection>(cx: &Context, first: Turn, turns: &mut mpsc::Receiver<Turn>) {
    let mut connection = match C::start(cx, &first.cancel).await {
        Ok(c) => c,
        Err(e) => return cx.emit(AgentEvent::Finished { turn: first.id, result: Err(e) }).await,
    };
    let mut next = Some(first);
    loop {
        let turn = match next.take() {
            Some(turn) => turn,
            None => tokio::select! {
                biased;
                turn = turns.recv() => match turn { Some(turn) => turn, None => break },
                () = connection.idle() => {
                    tracing::info!(agent = %cx.agent, "idle agent process ended");
                    return connection.shutdown(cx.cancel_grace).await;
                }
            },
        };
        let result = connection.run(cx, &turn).await;
        // After trouble nobody knows what the other side still does, and after
        // a writer commands may still run that it left in the background. They
        // have to be gone before anybody looks at the files.
        if result.is_err() || turn.access == Access::Write {
            connection.shutdown(cx.cancel_grace).await;
            return cx.emit(AgentEvent::Finished { turn: turn.id, result }).await;
        }
        cx.emit(AgentEvent::Finished { turn: turn.id, result }).await;
    }
    connection.shutdown(cx.cancel_grace).await;
}

/// Collects the reply of one turn. Agents narrate between tool calls; only the
/// text after the last tool call is the answer.
#[derive(Default)]
struct ReplyText {
    current: String,
    previous: String,
}

impl ReplyText {
    fn push(&mut self, text: &str) {
        let room = MAX_REPLY.saturating_sub(self.current.len());
        if text.len() <= room {
            self.current.push_str(text);
        } else if !self.current.ends_with("[reply cut]") {
            let cut = (0..=room).rev().find(|i| text.is_char_boundary(*i)).unwrap_or(0);
            self.current.push_str(&text[..cut]);
            self.current.push_str("\n[reply cut]");
        }
    }

    fn tool_started(&mut self) {
        if !self.current.trim().is_empty() {
            self.previous = std::mem::take(&mut self.current);
        }
    }

    fn finish(self) -> String {
        if self.current.trim().is_empty() { self.previous } else { self.current }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answer_is_the_text_after_the_last_tool_call() {
        let mut r = ReplyText::default();
        r.push("Let me look. ");
        r.tool_started();
        r.push("Found ");
        r.push("it.");
        assert_eq!(r.finish(), "Found it.");

        let mut r = ReplyText::default();
        r.push("Done already.");
        r.tool_started();
        r.tool_started();
        assert_eq!(r.finish(), "Done already.");
    }

    #[test]
    fn replies_are_bounded() {
        let mut r = ReplyText::default();
        for _ in 0..2000 {
            r.push(&"é".repeat(200));
        }
        let text = r.finish();
        assert!(text.len() < MAX_REPLY + 32 && text.ends_with("[reply cut]"));
    }
}
