//! The event loop. One task owns all running work; it stores every change
//! through [`Engine`] and never waits for an agent, for Git or for Telegram.

use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{MissedTickBehavior, interval};
use tokio_util::sync::CancellationToken;

use super::actions::{Done, Lane, Order};
use super::{Direct, Effect, Engine, Env, Inbound, Press, Shown, Start};
use crate::agents::{AgentEvent, ErrorKind, PermissionRequest, Turn, TurnError, TurnId};
use crate::domain::{Access, ActionId, JobId, TaskId, now_ms};
use crate::messaging::mcp::ToolCall;
use crate::policy::{self, Verdict};
use crate::sessions::{Supervisor, ToolAccess, WorkerKey};
use crate::skills::Shelf;
use crate::storage::{self, Store};
use crate::workspace;

/// Skills are files that may change. They are read again when they are needed
/// and older than this.
const SKILLS_AGE: Duration = Duration::from_secs(30);

/// Input from Telegram. The sender is answered once the event is stored, so
/// that the offset only moves past handled updates.
pub enum Control {
    Message(Inbound, oneshot::Sender<()>),
    Press(Press, oneshot::Sender<()>),
    /// What follows from something the sender of the outbox has stored.
    Effects(Vec<Effect>),
}

struct ActiveTurn {
    key: WorkerKey,
    task: TaskId,
    access: Access,
    /// For a reader in a folder that shows a commit.
    shows: Option<Shown>,
    label: String,
    chat_id: i64,
    thread_id: Option<i32>,
    had_session: bool,
    cancel: CancellationToken,
    started: Instant,
    started_ms: i64,
    progress: String,
}

/// The end of something that ran beside the loop.
enum Ended {
    Action(Box<Order>, Result<Done, String>),
    /// A reader has finished, and these files are not as they were.
    Reader(Box<ActiveTurn>, Result<String, TurnError>, Vec<String>),
}

pub struct Coordinator {
    env: Arc<Env>,
    store: Store,
    supervisor: Supervisor,
    agent_events: mpsc::Receiver<AgentEvent>,
    tool_calls: mpsc::Receiver<ToolCall>,
    /// Wakes the Telegram sender after new posts were stored.
    outbox: watch::Sender<()>,
    direct: mpsc::Sender<Direct>,
    beside: JoinSet<Ended>,
    actions: HashMap<ActionId, (JobId, CancellationToken)>,
    git: Arc<Mutex<()>>,
    checks: Arc<Semaphore>,
    turns: HashMap<TurnId, ActiveTurn>,
    permissions: HashMap<String, (TurnId, oneshot::Sender<bool>)>,
    skills: (Option<Instant>, Arc<Shelf>),
    next_turn: TurnId,
}

impl Coordinator {
    pub fn new(
        env: Arc<Env>,
        store: Store,
        tools: Option<(ToolAccess, mpsc::Receiver<ToolCall>)>,
        outbox: watch::Sender<()>,
        direct: mpsc::Sender<Direct>,
    ) -> Self {
        let (events, agent_events) = mpsc::channel(256);
        // Without our tools nobody holds the other end, and nothing ever comes.
        let (access, tool_calls) = tools.map_or_else(|| (None, mpsc::channel(1).1), |(a, calls)| (Some(a), calls));
        Self {
            supervisor: Supervisor::new(env.cfg.clone(), access, events),
            env,
            store,
            agent_events,
            tool_calls,
            outbox,
            direct,
            beside: JoinSet::new(),
            actions: HashMap::new(),
            git: Arc::default(),
            checks: Arc::new(Semaphore::new(1)),
            turns: HashMap::new(),
            permissions: HashMap::new(),
            skills: (None, Arc::default()),
            next_turn: 1,
        }
    }

    /// Runs until `shutdown`. Agent processes are gone when this returns.
    pub async fn run(mut self, mut control: mpsc::Receiver<Control>, shutdown: CancellationToken) -> Result<()> {
        self.engine(|e| e.recover()).await?;
        let mut tick = interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut ticks = 0u64;
        let result = loop {
            // In this order, so a flood of agent output cannot delay the owner
            // or the clock.
            let handled = tokio::select! {
                biased;
                () = shutdown.cancelled() => break Ok(()),
                Some(event) = control.recv() => self.control(event).await,
                Some(ended) = self.beside.join_next() => match ended {
                    Ok(ended) => self.ended(ended).await,
                    Err(e) => Err(e.into()),
                },
                _ = tick.tick() => {
                    ticks += 1;
                    self.tick(ticks).await
                }
                Some(call) = self.tool_calls.recv() => self.tool(call).await,
                Some(event) = self.agent_events.recv() => match event {
                    // Frequent and without effect on the queue.
                    AgentEvent::Progress { turn, text } => {
                        if let Some(active) = self.turns.get_mut(&turn) {
                            active.progress = text;
                        }
                        continue;
                    }
                    event => self.agent(event).await,
                },
            };
            let handled = match handled {
                Ok(()) => self.dispatch().await,
                failed => failed,
            };
            if let Err(e) = handled {
                // One bad event must not take the service down, a dead database must.
                tracing::error!(error = format!("{e:#}"), "an event could not be handled");
                if !self.store.is_alive() {
                    break Err(e);
                }
            }
        };
        // Nothing of this is stored as ended: the next start looks at what is
        // really there.
        for turn in self.turns.values() {
            turn.cancel.cancel();
        }
        for (_, cancel) in self.actions.values() {
            cancel.cancel();
        }
        self.permissions.clear();
        self.agent_events.close();
        while self.agent_events.try_recv().is_ok() {}
        self.supervisor.shutdown().await;
        // A Git command that is killed leaves its lock file behind.
        while self.beside.join_next().await.is_some() {}
        result
    }

    /// Run `f` in one transaction, then carry out what it asked for.
    async fn engine<R, F>(&mut self, f: F) -> Result<R>
    where
        R: Send + 'static,
        F: FnOnce(&mut Engine<'_>) -> Result<R> + Send + 'static,
    {
        let (env, live, skills) = (self.env.clone(), self.live(), self.skills.1.clone());
        let (out, effects) = self
            .store
            .tx(move |c| {
                let mut engine = Engine::new(c, &env, &live).with_skills(&skills);
                let out = f(&mut engine)?;
                Ok((out, engine.effects))
            })
            .await?;
        self.outbox.send_replace(());
        self.apply(effects);
        Ok(out)
    }

    fn apply(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::Stop(job) => {
                    for turn in self.turns.values().filter(|t| t.key.job == job) {
                        turn.cancel.cancel();
                    }
                    for (_, cancel) in self.actions.values().filter(|(j, _)| *j == job) {
                        cancel.cancel();
                    }
                }
                Effect::StopTurn(task) => {
                    for turn in self.turns.values().filter(|t| t.task == task) {
                        turn.cancel.cancel();
                    }
                }
                Effect::Close(job) => self.supervisor.close_job(job),
                Effect::Permission { id, allow } => {
                    if let Some((_, reply)) = self.permissions.remove(&id) {
                        let _ = reply.send(allow);
                    }
                }
                Effect::Direct(direct) => {
                    // May be lost without harm, so the loop never waits for it.
                    let _ = self.direct.try_send(direct);
                }
            }
        }
    }

    /// Read the skills again if that was long ago.
    async fn look_at_skills(&mut self) {
        if self.skills.0.is_some_and(|read| read.elapsed() < SKILLS_AGE) {
            return;
        }
        let cfg = self.env.cfg.clone();
        match tokio::task::spawn_blocking(move || Shelf::read(&cfg)).await {
            Ok(shelf) => self.skills = (Some(Instant::now()), Arc::new(shelf)),
            Err(e) => tracing::error!(error = %e, "cannot read the skills"),
        }
    }

    async fn control(&mut self, event: Control) -> Result<()> {
        let (handled, update, ack) = match event {
            Control::Effects(effects) => {
                self.apply(effects);
                return Ok(());
            }
            Control::Message(m, ack) => {
                self.look_at_skills().await;
                let at = (m.update_id, Some((m.chat_id, m.thread_id)));
                (self.engine(move |e| e.message(&m)).await, at, ack)
            }
            Control::Press(p, ack) => {
                self.look_at_skills().await;
                let at = (p.update_id, None);
                (self.engine(move |e| e.press(&p)).await, at, ack)
            }
        };
        let result = match handled {
            // Repeating a message that cannot be handled would block all later
            // ones, so it is stored as failed.
            Err(e) => {
                tracing::error!(error = format!("{e:#}"), "an update could not be handled");
                self.engine(move |e| e.unreadable(update.0, update.1)).await
            }
            ok => ok,
        };
        // Otherwise Telegram has to send it again.
        if result.is_ok() {
            let _ = ack.send(());
        }
        result
    }

    async fn tick(&mut self, ticks: u64) -> Result<()> {
        self.engine(|e| e.read_local()).await?;
        if !ticks.is_multiple_of(5) {
            return Ok(());
        }
        self.engine(|e| {
            e.expire_old()?;
            e.post_status()
        })
        .await?;
        let idle = Duration::from_secs(self.env.cfg.orchestration.idle_session_seconds);
        self.supervisor.close_idle(idle);
        self.show_typing();
        if ticks % 3_600 == 5 {
            self.purge().await?;
        }
        Ok(())
    }

    fn show_typing(&self) {
        let waiting: HashSet<TurnId> = self.permissions.values().map(|(turn, _)| *turn).collect();
        let places: HashSet<(i64, Option<i32>)> =
            self.turns.iter().filter(|(id, _)| !waiting.contains(id)).map(|(_, t)| (t.chat_id, t.thread_id)).collect();
        for (chat_id, thread_id) in places {
            let _ = self.direct.try_send(Direct::Typing { chat_id, thread_id });
        }
    }

    async fn purge(&self) -> Result<()> {
        let storage = &self.env.cfg.storage;
        let days = i64::from(storage.retention_days);
        if days == 0 {
            return Ok(());
        }
        let before = now_ms() - days * 86_400_000;
        for job in self.store.tx(move |c| storage::purge(c, before)).await? {
            tracing::info!(%job, "deleted an old job; its branch and folder stay");
            let _ = tokio::fs::remove_dir_all(storage.artifact_dir.join(job.to_string())).await;
        }
        Ok(())
    }

    /// What runs now, one line each, for people.
    fn live(&self) -> String {
        let mut lines: Vec<String> = self
            .turns
            .iter()
            .map(|(id, t)| {
                let waits = self.permissions.values().any(|(turn, _)| turn == id);
                let what = if waits { "waits for your permission" } else { t.progress.as_str() };
                format!("{}: {} s, {what}", t.label, t.started.elapsed().as_secs())
            })
            .collect();
        lines.sort();
        lines.join("\n")
    }

    // ---- starting things ----------------------------------------------------------

    /// Start every turn and action there is room for.
    async fn dispatch(&mut self) -> Result<()> {
        for start in self.engine(|e| e.candidates()).await? {
            if self.supervisor.has_room(&start.key) {
                self.start(start).await?;
            }
        }
        for order in self.engine(|e| e.orders()).await? {
            self.act(order);
        }
        Ok(())
    }

    async fn start(&mut self, start: Start) -> Result<()> {
        self.look_at_skills().await;
        let Start { key, task, access, shows } = start.clone();
        let prepared = match self.engine(move |e| e.prepare(&start)).await {
            Ok(Some(prepared)) => prepared,
            Ok(None) => return Ok(()),
            Err(e) => {
                tracing::error!(job = %key.job, error = format!("{e:#}"), "cannot prepare a turn");
                let job = key.job;
                return self.engine(move |x| x.broken(job, Some(task), None, &format!("{e:#}"))).await;
            }
        };
        let id = self.next_turn;
        self.next_turn += 1;
        let cancel = CancellationToken::new();
        tracing::info!(turn = id, %task, who = prepared.label, "turn started");
        let active = ActiveTurn {
            key: key.clone(),
            task,
            access,
            shows,
            label: prepared.label,
            chat_id: prepared.chat_id,
            thread_id: prepared.thread_id,
            had_session: prepared.session.is_some(),
            cancel: cancel.clone(),
            started: Instant::now(),
            started_ms: prepared.started_ms,
            progress: "working".into(),
        };
        self.turns.insert(id, active);
        let turn = Turn {
            id,
            access,
            session: prepared.session,
            prompt: prepared.prompt,
            preamble: prepared.preamble,
            cancel,
        };
        if let Err(e) = self.supervisor.start(key, turn) {
            self.finished(id, Err(e)).await?;
        }
        Ok(())
    }

    /// Carry out an action beside the loop.
    fn act(&mut self, order: Order) {
        let cancel = CancellationToken::new();
        self.actions.insert(order.id, (order.job, cancel.clone()));
        let (cfg, git, checks) = (self.env.cfg.clone(), self.git.clone(), self.checks.clone());
        tracing::info!(job = %order.job, action = ?order.action, "action started");
        self.beside.spawn(async move {
            let result = match order.lane() {
                Lane::Git => {
                    let _alone = git.lock().await;
                    order.run(&cfg, &git).await
                }
                Lane::Remote => order.run(&cfg, &git).await,
                Lane::Checks => tokio::select! {
                    result = async {
                        let _alone = checks.acquire().await;
                        order.run(&cfg, &git).await
                    } => result,
                    () = cancel.cancelled() => Err(anyhow::anyhow!("it was stopped")),
                },
            };
            Ended::Action(Box::new(order), result.map_err(|e| format!("{e:#}")))
        });
    }

    async fn ended(&mut self, ended: Ended) -> Result<()> {
        match ended {
            Ended::Action(order, result) => {
                self.actions.remove(&order.id);
                let (job, id) = (order.job, order.id);
                if let Err(e) = &result {
                    tracing::warn!(%job, action = ?order.action, error = e, "action failed");
                }
                let handled = self.engine(move |e| e.action_ended(&order, result)).await;
                self.or_broken(handled, job, None, Some(id)).await
            }
            Ended::Reader(active, result, traces) => self.store_end(*active, result, traces).await,
        }
    }

    /// An error of our own must not leave a job waiting for ever.
    async fn or_broken(
        &mut self,
        handled: Result<()>,
        job: JobId,
        task: Option<TaskId>,
        action: Option<ActionId>,
    ) -> Result<()> {
        let Err(e) = handled else { return Ok(()) };
        tracing::error!(%job, error = format!("{e:#}"), "a job has to stop because of an internal error");
        self.engine(move |x| x.broken(job, task, action, &format!("{e:#}"))).await
    }

    // ---- events of agents -----------------------------------------------------------

    async fn tool(&mut self, call: ToolCall) -> Result<()> {
        let ToolCall { worker, tool, arguments, reply } = call;
        let turn = self.turns.values().find(|t| t.key == worker && !t.cancel.is_cancelled());
        let Some(task) = turn.map(|t| t.task) else {
            let _ = reply.send(Err("you have no running task".into()));
            return Ok(());
        };
        tracing::info!(job = %worker.job, agent = %worker.agent, %task, tool, "tool called");
        self.look_at_skills().await;
        let answer = self.engine(move |e| e.tool(task, &tool, arguments)).await;
        let (answer, result) = match answer {
            Ok(answer) => (answer, Ok(())),
            Err(e) => (Err("an internal error of the runtime".into()), Err(e)),
        };
        let _ = reply.send(answer);
        result
    }

    async fn agent(&mut self, event: AgentEvent) -> Result<()> {
        match event {
            AgentEvent::Session { turn, native_id, fresh } => {
                let Some(active) = self.turns.get(&turn) else { return Ok(()) };
                let (key, lost) = (active.key.clone(), fresh && active.had_session);
                self.engine(
                    move |e| if lost { e.session_lost(&key, &native_id) } else { e.session_is(&key, &native_id) },
                )
                .await
            }
            AgentEvent::Permission { turn, request, reply } => self.permission(turn, request, reply).await,
            AgentEvent::Finished { turn, result } => self.finished(turn, result).await,
            AgentEvent::Stopped { worker } => {
                let Some(key) = self.supervisor.stopped(worker) else { return Ok(()) };
                let lost: Vec<TurnId> = self.turns.iter().filter(|(_, t)| t.key == key).map(|(id, _)| *id).collect();
                for id in lost {
                    let error = TurnError::new(ErrorKind::Crashed, "an internal error, see the log of the service");
                    self.finished(id, Err(error.sent())).await?;
                }
                Ok(())
            }
            AgentEvent::Progress { .. } => Ok(()),
        }
    }

    async fn finished(&mut self, id: TurnId, result: Result<String, TurnError>) -> Result<()> {
        let Some(active) = self.turns.remove(&id) else { return Ok(()) };
        self.supervisor.finished(&active.key);
        let open: Vec<String> =
            self.permissions.iter().filter(|(_, (turn, _))| *turn == id).map(|(id, _)| id.clone()).collect();
        for approval in open {
            self.permissions.remove(&approval); // dropping the answer refuses
            self.engine(move |e| e.forget_permission(&approval)).await?;
        }
        let seconds = active.started.elapsed().as_secs();
        match &result {
            Ok(_) => tracing::info!(turn = id, who = active.label, seconds, "turn finished"),
            Err(e) => tracing::warn!(turn = id, who = active.label, seconds, error = %e, "turn failed"),
        }
        let Some(Shown { project, sha }) = active.shows.clone() else {
            return self.store_end(active, result, vec![]).await;
        };
        // A reader must have left its folder alone. Look before its result counts.
        let folder: PathBuf = active.key.workspace.clone();
        self.beside.spawn(async move {
            let traces = workspace::changes(&project, &folder, &sha).await;
            let traces = traces.unwrap_or_else(|e| vec![format!("the folder cannot be read: {e:#}")]);
            Ended::Reader(Box::new(active), result, traces)
        });
        Ok(())
    }

    async fn store_end(
        &mut self,
        active: ActiveTurn,
        result: Result<String, TurnError>,
        traces: Vec<String>,
    ) -> Result<()> {
        let (job, task) = (active.key.job, active.task);
        let handled = self.engine(move |e| e.turn_ended(task, active.started_ms, result, &traces)).await;
        self.or_broken(handled, job, Some(task), None).await
    }

    async fn permission(
        &mut self,
        turn: TurnId,
        request: PermissionRequest,
        reply: oneshot::Sender<bool>,
    ) -> Result<()> {
        let Some(active) = self.turns.get(&turn).filter(|t| !t.cancel.is_cancelled()) else {
            return Ok(()); // dropping `reply` refuses
        };
        let task = active.task;
        let open = self.permissions.values().filter(|(of, _)| *of == turn).count();
        let verdict = match policy::judge(active.access, &active.key.workspace, &request) {
            Verdict::Ask if open >= policy::MAX_QUESTIONS => Verdict::Refuse,
            verdict => verdict,
        };
        tracing::info!(turn, who = active.label, operation = ?request.operation, ?verdict, "permission requested");
        match verdict {
            Verdict::Allow => {
                let _ = reply.send(true);
            }
            Verdict::Refuse => {
                let _ = reply.send(false);
                if let Some(why) = policy::unshowable(&request.summary) {
                    let text = format!("asked for something that {why}. It was refused.");
                    return self.engine(move |e| e.remark(task, &text)).await;
                }
            }
            Verdict::Ask => {
                let id = self.engine(move |e| e.ask_permission(task, &request.summary, &request.detail)).await?;
                self.permissions.insert(id, (turn, reply));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::health::Health;
    use crate::domain::Agent;
    use crate::storage::{jobs, tasks};

    /// `cat` never answers the handshake, so a turn stays open until its worker
    /// is taken away.
    #[tokio::test]
    async fn a_lost_worker_ends_its_turn() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::sample(dir.path(), "");
        for (agent, settings) in &mut cfg.agents {
            settings.enabled = *agent == Agent::Codex;
            settings.command = Some("/bin/cat".into());
        }
        cfg.projects.clear();
        let env = Env { health: Health::probe(&cfg), cfg: Arc::new(cfg), bot_id: 1, bot_username: "mesh_bot".into() };
        let store = Store::open(&dir.path().join("state.sqlite3")).unwrap();
        let (direct, _calls) = mpsc::channel(8);
        let mut coordinator = Coordinator::new(Arc::new(env), store.clone(), None, watch::channel(()).0, direct);

        let chat_id = coordinator.env.cfg.telegram.allowed_chat_ids[0];
        let ask = Inbound {
            update_id: 1,
            user_id: Some(7),
            chat_id,
            thread_id: None,
            message_id: 10,
            forwarded: false,
            topic_name: None,
            reply_to: None,
            text: "What is this?".into(),
        };
        coordinator.engine(move |e| e.message(&ask)).await.unwrap();
        coordinator.engine(|e| e.topic_created(JobId(1), 77)).await.unwrap();
        coordinator.dispatch().await.unwrap();
        let ended = coordinator.beside.join_next().await.unwrap().unwrap();
        coordinator.ended(ended).await.unwrap();
        coordinator.dispatch().await.unwrap();
        assert_eq!(coordinator.turns.len(), 1);

        coordinator.agent(AgentEvent::Stopped { worker: 1 }).await.unwrap();
        assert!(coordinator.turns.is_empty());
        let task = store.tx(|c| Ok(tasks::of_job(c, jobs::recent(c, 1)?[0].id)?.remove(0))).await.unwrap();
        assert!(task.error.unwrap().contains("internal error"));
        coordinator.supervisor.shutdown().await;
    }
}
