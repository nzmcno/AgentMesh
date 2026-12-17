//! Keeps agent processes: one per job, agent, lane and folder, each owned by
//! one worker task. The coordinator talks to them through channels and never
//! waits for them.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::agents::{self, AgentEvent, Context, ErrorKind, ToolServer, Turn, TurnError};
use crate::config::Config;
use crate::domain::{Agent, JobId, Lane, new_id};

/// What a session belongs to. Two jobs never share one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkerKey {
    pub job: JobId,
    pub agent: Agent,
    pub lane: Lane,
    pub workspace: PathBuf,
}

/// Connections to our tools that one agent process may have at the same time.
const MAX_VISITS: usize = 4;

/// Which worker a secret handed to an agent process stands for. This, and not
/// what the agent says about itself, decides who is calling a tool.
#[derive(Debug, Clone, Default)]
pub struct ToolKeys(Arc<Mutex<HashMap<String, Issued>>>);

#[derive(Debug)]
struct Issued {
    worker: WorkerKey,
    withdrawn: CancellationToken,
    /// One copy of this goes out with every [`Visit`].
    visits: Arc<()>,
}

/// An open connection that came with a valid secret.
#[derive(Debug)]
pub struct Visit {
    pub worker: WorkerKey,
    /// The process behind it is not wanted any more.
    pub withdrawn: CancellationToken,
    _counted: Arc<()>,
}

impl ToolKeys {
    fn map(&self) -> MutexGuard<'_, HashMap<String, Issued>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn issue(&self, key: &WorkerKey) -> String {
        let token = format!("{}{}", new_id(), new_id());
        let issued = Issued { worker: key.clone(), withdrawn: CancellationToken::new(), visits: Arc::default() };
        self.map().insert(token.clone(), issued);
        token
    }

    /// `None` for a secret that nobody has, or one that is used too often.
    pub fn enter(&self, token: &str) -> Option<Visit> {
        let map = self.map();
        let issued = map.get(token).filter(|issued| Arc::strong_count(&issued.visits) <= MAX_VISITS)?;
        let (worker, withdrawn) = (issued.worker.clone(), issued.withdrawn.clone());
        Some(Visit { worker, withdrawn, _counted: issued.visits.clone() })
    }

    pub fn revoke(&self, token: &str) {
        if let Some(issued) = self.map().remove(token) {
            issued.withdrawn.cancel();
        }
    }
}

/// How an agent process reaches our tools.
#[derive(Debug, Clone)]
pub struct ToolAccess {
    /// This program; started with `mcp` it connects the agent to `socket`.
    pub program: PathBuf,
    pub socket: PathBuf,
    pub keys: ToolKeys,
}

pub const SOCKET_ENV: &str = "CLAWMESH_MCP_SOCKET";
pub const TOKEN_ENV: &str = "CLAWMESH_MCP_TOKEN";

struct Worker {
    id: u64,
    turns: mpsc::Sender<Turn>,
    busy: bool,
    last_used: Instant,
    token: Option<String>,
}

/// Owned by the coordinator task, so it needs no locks.
pub struct Supervisor {
    cfg: Arc<Config>,
    tools: Option<ToolAccess>,
    events: mpsc::Sender<AgentEvent>,
    workers: HashMap<WorkerKey, Worker>,
    tasks: JoinSet<()>,
    /// Workers told to stop whose process may still be running.
    stopping: usize,
    next_id: u64,
}

impl Supervisor {
    pub fn new(cfg: Arc<Config>, tools: Option<ToolAccess>, events: mpsc::Sender<AgentEvent>) -> Self {
        Self { cfg, tools, events, workers: HashMap::new(), tasks: JoinSet::new(), stopping: 0, next_id: 1 }
    }

    pub fn active_turns(&self) -> usize {
        self.workers.values().filter(|w| w.busy).count()
    }

    pub fn live(&self) -> usize {
        self.workers.len() + self.stopping
    }

    /// Whether a turn could start now. May close an idle process to make room,
    /// in which case the answer is still no until that process is gone.
    pub fn has_room(&mut self, key: &WorkerKey) -> bool {
        let same_agent = self.workers.iter().filter(|(k, w)| w.busy && k.agent == key.agent).count();
        let per_agent = self.cfg.agents.get(&key.agent).map_or(0, |a| a.max_active_turns);
        let limit = self.cfg.orchestration.max_active_turns;
        if self.active_turns() >= limit || same_agent >= per_agent {
            return false;
        }
        if let Some(worker) = self.workers.get(key) {
            return !worker.busy;
        }
        // As many idle processes as busy ones are kept, for sessions that will
        // be needed again soon.
        if self.live() < limit * 2 {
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
        let token = self.tools.as_ref().map(|t| t.keys.issue(key));
        let tools = self.tools.as_ref().zip(token.clone()).map(|(access, token)| ToolServer {
            command: access.program.clone(),
            args: vec!["mcp".into()],
            env: vec![(SOCKET_ENV.into(), access.socket.to_string_lossy().into_owned()), (TOKEN_ENV.into(), token)],
        });
        let context = Context::new(&self.cfg, key.agent, key.workspace.clone(), tools, self.events.clone());
        let context = context.inspect_err(|_| self.revoke(token.as_deref()))?;
        let id = self.next_id;
        self.next_id += 1;
        let (turns, queue) = mpsc::channel(1);
        self.tasks.spawn(watched(id, self.events.clone(), agents::work(context, queue)));
        Ok(Worker { id, turns, busy: false, last_used: Instant::now(), token })
    }

    fn revoke(&self, token: Option<&str>) {
        if let (Some(access), Some(token)) = (&self.tools, token) {
            access.keys.revoke(token);
        }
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
            tracing::debug!(job = %key.job, agent = %key.agent, worker = worker.id, "closing an idle agent");
            self.revoke(worker.token.as_deref());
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
            Some(key) => {
                let token = self.workers.remove(key).and_then(|w| w.token);
                self.revoke(token.as_deref());
            }
            None => self.stopping = self.stopping.saturating_sub(1),
        }
        failed
    }

    /// The job is over: nobody needs its processes any more.
    pub fn close_job(&mut self, job: JobId) {
        self.stop_all(|key, worker| key.job == job && !worker.busy);
    }

    pub fn close_idle(&mut self, older_than: Duration) {
        self.stop_all(|_, worker| !worker.busy && worker.last_used.elapsed() >= older_than);
    }

    fn stop_all(&mut self, which: impl Fn(&WorkerKey, &Worker) -> bool) {
        let keys: Vec<WorkerKey> = self.workers.iter().filter(|(k, w)| which(k, w)).map(|(k, _)| k.clone()).collect();
        for key in keys {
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

/// Runs `work` as a task of its own and reports its end, even if it panics.
async fn watched(id: u64, events: mpsc::Sender<AgentEvent>, work: impl Future<Output = ()> + Send + 'static) {
    if let Err(e) = tokio::spawn(work).await {
        tracing::error!(worker = id, error = %e, "agent worker failed, this is a bug");
    }
    let _ = events.send(AgentEvent::Stopped { worker: id }).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use crate::domain::Access;
    use tokio_util::sync::CancellationToken;

    fn turn(id: u64) -> Turn {
        Turn {
            id,
            access: Access::ReadOnly,
            session: None,
            prompt: String::new(),
            preamble: String::new(),
            cancel: CancellationToken::new(),
        }
    }

    #[tokio::test]
    async fn a_worker_that_panics_still_reports_its_end() {
        let (events, mut received) = mpsc::channel(1);
        watched(7, events, async { panic!("expected in this test") }).await;
        assert!(matches!(received.recv().await, Some(AgentEvent::Stopped { worker: 7 })));
    }

    #[tokio::test]
    async fn turns_are_limited_per_agent_and_in_total() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config::sample(dir.path(), "");
        cfg.orchestration.max_active_turns = 2;
        let keys = ToolKeys::default();
        let tools = ToolAccess { program: "/bin/cat".into(), socket: "/nowhere".into(), keys: keys.clone() };
        let (events, _received) = mpsc::channel(8);
        let mut supervisor = Supervisor::new(Arc::new(cfg), Some(tools), events);
        let key =
            |job, agent| WorkerKey { job: JobId(job), agent, lane: Lane::Advice, workspace: dir.path().to_owned() };

        supervisor.start(key(1, Agent::Codex), turn(1)).unwrap();
        assert!(!supervisor.has_room(&key(2, Agent::Codex)), "one turn per agent");
        assert!(supervisor.has_room(&key(2, Agent::Claude)));
        supervisor.start(key(2, Agent::Claude), turn(2)).unwrap();
        assert!(!supervisor.has_room(&key(3, Agent::Agy)), "two turns in total");

        assert_eq!(keys.map().len(), 2);
        assert!(keys.map().values().any(|issued| issued.worker == key(1, Agent::Codex)));
        supervisor.finished(&key(1, Agent::Codex));
        supervisor.close_job(JobId(1));
        supervisor.close_job(JobId(2));
        assert!(supervisor.workers.contains_key(&key(2, Agent::Claude)), "a busy one is left alone");
        assert_eq!(keys.map().len(), 1, "its secret ends with the process");
    }
}
