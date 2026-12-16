//! Agent runtimes. Each live subprocess is owned by exactly one worker task;
//! the coordinator talks to workers through channels and never waits for them.
//!
//! A process is only a cache: it is started for the first turn, kept while it
//! is useful, and the durable part (the runtime's own session id) is stored by
//! the coordinator as soon as it is known.

pub mod acp;
pub mod codex;
pub mod process;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::config::{self, Config, Protocol};
use crate::model::{Access, clip};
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
pub enum RuntimeEvent {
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
    /// What the owner is shown.
    pub summary: String,
    /// The complete request; approvals are bound to its hash.
    pub detail: String,
    /// Files it says it will touch. Empty if it did not say.
    pub paths: Vec<PathBuf>,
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
    /// Once the agent has seen the prompt it may have acted on it, so the turn
    /// must not be repeated.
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

    pub fn can_retry(&self) -> bool {
        !self.prompt_sent && matches!(self.kind, ErrorKind::Start | ErrorKind::Crashed | ErrorKind::Timeout)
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

/// Everything a worker needs to know about its agent.
#[derive(Clone)]
pub struct Context {
    pub agent: String,
    pub settings: config::Agent,
    pub workspace: PathBuf,
    pub spec: process::Spec,
    pub start_timeout: Duration,
    pub read_timeout: Duration,
    pub write_timeout: Duration,
    pub cancel_grace: Duration,
    pub events: mpsc::Sender<RuntimeEvent>,
}

impl Context {
    fn turn_timeout(&self, access: Access) -> Duration {
        match access {
            Access::ReadOnly => self.read_timeout,
            Access::Write => self.write_timeout,
        }
    }

    async fn emit(&self, event: RuntimeEvent) {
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

/// Runs `work` as a task of its own and reports its end, even if it panics.
async fn watched(id: u64, events: mpsc::Sender<RuntimeEvent>, work: impl Future<Output = ()> + Send + 'static) {
    if let Err(e) = tokio::spawn(work).await {
        tracing::error!(worker = id, error = %e, "agent worker failed, this is a bug");
    }
    let _ = events.send(RuntimeEvent::Stopped { worker: id }).await;
}

async fn worker(cx: Context, mut turns: mpsc::Receiver<Turn>) {
    while let Some(turn) = turns.recv().await {
        match cx.settings.protocol {
            Protocol::Acp => serve::<acp::Acp>(&cx, turn, &mut turns).await,
            Protocol::CodexAppServer => serve::<codex::Codex>(&cx, turn, &mut turns).await,
        }
    }
}

/// Start a process for `first` and reuse it until it dies, misbehaves, or the
/// channel closes.
async fn serve<C: Connection>(cx: &Context, first: Turn, turns: &mut mpsc::Receiver<Turn>) {
    let mut connection = match C::start(cx, &first.cancel).await {
        Ok(c) => c,
        Err(e) => return cx.emit(RuntimeEvent::Finished { turn: first.id, result: Err(e) }).await,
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
        // After these the state on the other side is unknown. After a
        // cancellation, commands it started may still be running in its group.
        let broken = matches!(&result, Err(e) if matches!(
            e.kind, ErrorKind::Crashed | ErrorKind::Timeout | ErrorKind::Start | ErrorKind::Cancelled
        ));
        cx.emit(RuntimeEvent::Finished { turn: turn.id, result }).await;
        if broken {
            break;
        }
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

// ---- supervisor -------------------------------------------------------------

/// Workers are per conversation, agent and workspace: one runtime session each.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkerKey {
    pub conversation: String,
    pub agent: String,
    pub workspace: PathBuf,
}

struct Worker {
    id: u64,
    turns: mpsc::Sender<Turn>,
    busy: bool,
    last_used: Instant,
}

/// Owned by the coordinator task, so it needs no locks.
pub struct Supervisor {
    cfg: Arc<Config>,
    events: mpsc::Sender<RuntimeEvent>,
    workers: HashMap<WorkerKey, Worker>,
    tasks: JoinSet<()>,
    /// Workers told to stop whose process may still be running.
    stopping: usize,
    next_id: u64,
}

impl Supervisor {
    pub fn new(cfg: Arc<Config>, events: mpsc::Sender<RuntimeEvent>) -> Self {
        Self { cfg, events, workers: HashMap::new(), tasks: JoinSet::new(), stopping: 0, next_id: 1 }
    }

    pub fn active_turns(&self) -> usize {
        self.workers.values().filter(|w| w.busy).count()
    }

    pub fn live(&self) -> usize {
        self.workers.len() + self.stopping
    }

    /// Whether a turn could start now. May close an idle process to make room,
    /// in which case the answer is still no until that process is gone.
    ///
    /// `helper` turns can take an hour, so they leave one place free for the
    /// main agents, if there is more than one.
    pub fn has_room(&mut self, key: &WorkerKey, helper: bool) -> bool {
        let service = &self.cfg.service;
        let same_agent = self.workers.iter().filter(|(k, w)| w.busy && k.agent == key.agent).count();
        let limit = |max: usize| if helper { max.saturating_sub(1).max(1) } else { max };
        if self.active_turns() >= limit(service.max_active_turns) || same_agent >= limit(service.max_turns_per_agent) {
            return false;
        }
        if let Some(worker) = self.workers.get(key) {
            return !worker.busy;
        }
        if self.live() < service.max_live_processes {
            return true;
        }
        if self.stopping == 0 {
            let oldest =
                self.workers.iter().filter(|(_, w)| !w.busy).min_by_key(|(_, w)| w.last_used).map(|(k, _)| k.clone());
            if let Some(oldest) = oldest {
                self.stop(&oldest);
            }
        }
        false
    }

    /// Hand a turn to its worker, creating the worker if needed.
    pub fn start(&mut self, key: WorkerKey, turn: Turn) -> Result<(), TurnError> {
        if !self.workers.contains_key(&key) {
            let worker = self.spawn_worker(&key)?;
            self.workers.insert(key.clone(), worker);
        }
        let Some(worker) = self.workers.get_mut(&key) else {
            return Err(TurnError::new(ErrorKind::Start, "no worker"));
        };
        worker
            .turns
            .try_send(turn)
            .map_err(|_| TurnError::new(ErrorKind::Start, "the agent worker is not accepting turns"))?;
        worker.busy = true;
        worker.last_used = Instant::now();
        Ok(())
    }

    fn spawn_worker(&mut self, key: &WorkerKey) -> Result<Worker, TurnError> {
        let settings = self
            .cfg
            .agents
            .get(&key.agent)
            .cloned()
            .ok_or_else(|| TurnError::new(ErrorKind::NotInstalled, "this agent is not configured"))?;
        let context = context(&self.cfg, &key.agent, settings, key.workspace.clone(), self.events.clone())?;
        let id = self.next_id;
        self.next_id += 1;
        let (turns, queue) = mpsc::channel(1);
        self.tasks.spawn(watched(id, self.events.clone(), worker(context, queue)));
        Ok(Worker { id, turns, busy: false, last_used: Instant::now() })
    }

    pub fn finished(&mut self, key: &WorkerKey) {
        if let Some(worker) = self.workers.get_mut(key) {
            worker.busy = false;
            worker.last_used = Instant::now();
        }
    }

    fn stop(&mut self, key: &WorkerKey) {
        if let Some(worker) = self.workers.remove(key) {
            // Dropping the sender ends the worker, which then stops its process.
            tracing::debug!(agent = %key.agent, worker = worker.id, "closing idle agent");
            self.stopping += 1;
        }
    }

    /// Returns the key of a worker that ended without being told to. Its turn
    /// will not report back any more.
    pub fn stopped(&mut self, worker: u64) -> Option<WorkerKey> {
        tracing::debug!(worker, "agent worker ended");
        while self.tasks.try_join_next().is_some() {}
        let failed = self.workers.iter().find(|(_, w)| w.id == worker).map(|(key, _)| key.clone());
        match &failed {
            Some(key) => drop(self.workers.remove(key)),
            None => self.stopping = self.stopping.saturating_sub(1),
        }
        failed
    }

    /// Nobody needs this folder any more.
    pub fn close_folder(&mut self, folder: &Path) {
        let idle: Vec<WorkerKey> =
            self.workers.iter().filter(|(k, w)| !w.busy && k.workspace == folder).map(|(k, _)| k.clone()).collect();
        for key in idle {
            self.stop(&key);
        }
    }

    pub fn close_idle(&mut self, older_than: Duration) {
        let idle: Vec<WorkerKey> = self
            .workers
            .iter()
            .filter(|(_, w)| !w.busy && w.last_used.elapsed() >= older_than)
            .map(|(k, _)| k.clone())
            .collect();
        for key in idle {
            self.stop(&key);
        }
    }

    /// Stop every worker and wait until their processes are gone. The caller
    /// cancels running turns first.
    pub async fn shutdown(mut self) {
        self.workers.clear();
        while self.tasks.join_next().await.is_some() {}
    }
}

/// Resolve the executable and collect the settings for one agent.
pub fn context(
    cfg: &Config,
    agent: &str,
    settings: config::Agent,
    workspace: PathBuf,
    events: mpsc::Sender<RuntimeEvent>,
) -> Result<Context, TurnError> {
    let program = config::resolve_command(&settings.command)
        .ok_or_else(|| TurnError::new(ErrorKind::NotInstalled, format!("{} was not found", settings.command)))?;
    let spec = process::Spec {
        program,
        args: settings.args.clone(),
        env_pass: settings.env_pass.clone(),
        env: settings.env.clone().into_iter().collect(),
    };
    Ok(Context {
        agent: agent.to_owned(),
        settings,
        workspace,
        spec,
        start_timeout: cfg.service.start_timeout(),
        read_timeout: Duration::from_secs(cfg.service.turn_timeout_secs),
        write_timeout: Duration::from_secs(cfg.service.write_timeout_secs),
        cancel_grace: cfg.service.cancel_grace(),
        events,
    })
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

    #[tokio::test]
    async fn a_worker_that_panics_still_reports_its_end() {
        let (events, mut received) = mpsc::channel(1);
        watched(7, events, async { panic!("expected in this test") }).await;
        assert!(matches!(received.recv().await, Some(RuntimeEvent::Stopped { worker: 7 })));
    }

    #[tokio::test]
    async fn helpers_leave_a_place_for_the_main_agents() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("demo")).unwrap();
        let agent = |name: &str| {
            format!("[agents.{name}]\ncommand = \"/bin/cat\"\nprotocol = \"acp\"\nbot_token_env = \"{name}_T\"\n")
        };
        let text = format!(
            "[service]\nmax_active_turns = 3\n[telegram]\nchat_id = -1001234567890\nowner_ids = [1]\nreceiver = \"a\"\n\
             {}[projects.demo]\npath = \"demo\"\n",
            ["a", "b", "c"].map(agent).concat()
        );
        let cfg = Arc::new(Config::parse(&text, dir.path()).unwrap());
        let (events, _received) = mpsc::channel(8);
        let mut supervisor = Supervisor::new(cfg, events);
        let key = |agent: &str, folder: &str| WorkerKey {
            conversation: "c".into(),
            agent: agent.into(),
            workspace: dir.path().join(folder),
        };
        let turn = |id| Turn {
            id,
            access: Access::Write,
            session: None,
            prompt: String::new(),
            preamble: String::new(),
            cancel: CancellationToken::new(),
        };
        assert!(supervisor.has_room(&key("a", "1"), true));
        supervisor.start(key("a", "1"), turn(1)).unwrap();
        assert!(!supervisor.has_room(&key("a", "2"), true), "a second helper of the same agent");
        assert!(supervisor.has_room(&key("a", "demo"), false), "its main session");
        supervisor.start(key("b", "2"), turn(2)).unwrap();
        assert!(!supervisor.has_room(&key("c", "3"), true), "the last place is not for a helper");
        assert!(supervisor.has_room(&key("c", "demo"), false));

        supervisor.finished(&key("a", "1"));
        supervisor.close_folder(&dir.path().join("1"));
        supervisor.close_folder(&dir.path().join("2"));
        assert!(supervisor.workers.contains_key(&key("b", "2")), "a busy one is left alone");
        assert!(!supervisor.workers.contains_key(&key("a", "1")));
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
