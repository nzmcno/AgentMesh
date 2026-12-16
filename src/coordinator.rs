//! The event loop. One task owns all running work; it stores every change
//! through [`Flow`] and never waits for an agent or for Telegram.

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::{JoinError, JoinSet};
use tokio::time::{MissedTickBehavior, interval};
use tokio_util::sync::CancellationToken;

use crate::flow::{Effect, Env, Flow, Inbound, Prepared, TurnInfo, hex};
use crate::model::{Access, ApprovalStatus, COORDINATOR, DeliveryState, Kind, clip, millis, new_id, now_ms};
use crate::runtime::{
    ErrorKind, Operation, PermissionRequest, RuntimeEvent, Supervisor, Turn, TurnError, TurnId, WorkerKey,
};
use crate::store::{self, Approval, Message, QueuedTurn, Store};
use crate::workspace::{self, Commit, Worktree};

/// Start attempts for a turn whose prompt has not been sent yet.
const MAX_ATTEMPTS: i64 = 3;
/// An approval text longer than this cannot be shown completely, and nobody
/// should approve what they cannot see.
const MAX_APPROVAL_TEXT: usize = 3_000;
const HASH_PREFIX: usize = 16;

/// Owner input. The sender is answered once the event is stored, so that the
/// Telegram offset only moves past handled updates.
pub enum Control {
    Message(Inbound, oneshot::Sender<()>),
    Press(Press, oneshot::Sender<()>),
}

/// A tap on an approval button, by a verified owner in the right chat.
#[derive(Debug, Clone)]
pub struct Press {
    pub bot: String,
    pub query_id: String,
    pub user_id: u64,
    pub chat_id: i64,
    pub tg_message_id: i32,
    pub data: String,
}

/// Telegram calls that may be lost without harm.
#[derive(Debug)]
pub enum Direct {
    Typing {
        bot: String,
        chat_id: i64,
        topic_id: Option<i32>,
    },
    AnswerPress {
        bot: String,
        query_id: String,
        text: String,
    },
    /// Replace an approval message, which removes its buttons.
    Settle {
        chat_id: i64,
        tg_message_id: i32,
        text: String,
    },
}

/// Lets the Telegram receiver stop running turns at once, without waiting for
/// the coordinator or the database. The stored state follows when the
/// coordinator handles the message.
#[derive(Clone, Default)]
pub struct StopSwitch(Arc<Mutex<StopState>>);

#[derive(Default)]
struct StopState {
    turns: HashMap<TurnId, (String, CancellationToken)>,
    /// Conversations with a `/stop` on its way; no turn may start there.
    halted: HashMap<String, usize>,
}

impl StopSwitch {
    fn state(&self) -> MutexGuard<'_, StopState> {
        // Ignoring a panic elsewhere is deliberate: `/stop` has to work always.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn halt(&self, conversation: &str) {
        let mut state = self.state();
        *state.halted.entry(conversation.to_owned()).or_default() += 1;
        for (_, token) in state.turns.values().filter(|(c, _)| c == conversation) {
            token.cancel();
        }
    }

    pub fn release(&self, conversation: &str) {
        let mut state = self.state();
        if let Some(n) = state.halted.get_mut(conversation) {
            *n -= 1;
            if *n == 0 {
                state.halted.remove(conversation);
            }
        }
    }

    fn register(&self, turn: TurnId, conversation: &str, token: CancellationToken) {
        let mut state = self.state();
        if state.halted.contains_key(conversation) {
            token.cancel();
        }
        state.turns.insert(turn, (conversation.to_owned(), token));
    }

    fn forget(&self, turn: TurnId) {
        self.state().turns.remove(&turn);
    }

    fn is_halted(&self, conversation: &str) -> bool {
        self.state().halted.contains_key(conversation)
    }
}

/// `/stop`, or `/stop@bot` for one of our bots, recognised before anything
/// else happens.
pub fn is_stop_command(m: &Inbound, usernames: &HashMap<String, String>) -> bool {
    let first = m.text.split_whitespace().next().unwrap_or_default();
    let (command, bot) = first.split_once('@').unwrap_or((first, ""));
    !m.forwarded
        && command.eq_ignore_ascii_case("/stop")
        && (bot.is_empty() || usernames.contains_key(&bot.to_lowercase()))
}

struct ActiveTurn {
    info: TurnInfo,
    key: WorkerKey,
    access: Access,
    attempts: i64,
    seen: i64,
    had_session: bool,
    cancel: CancellationToken,
    started: Instant,
    progress: String,
}

struct PendingApproval {
    turn: TurnId,
    reply: oneshot::Sender<bool>,
    hash: String,
    message_id: String,
    text: String,
    expires_ms: i64,
}

/// What a Git job returns.
enum Internal {
    Worktree { root: String, result: Result<Worktree, String> },
    Commit { root: String, result: Result<Commit, String> },
}

pub struct Coordinator {
    env: Arc<Env>,
    store: Store,
    supervisor: Supervisor,
    stop: StopSwitch,
    /// Wakes the Telegram sender after new posts were stored.
    outbox: Arc<Notify>,
    direct: mpsc::Sender<Direct>,
    /// Git commands, which may take too long for the event loop.
    jobs: JoinSet<Internal>,
    runtime_events: mpsc::Receiver<RuntimeEvent>,
    turns: HashMap<TurnId, ActiveTurn>,
    approvals: HashMap<String, PendingApproval>,
    paused: bool,
    next_turn: TurnId,
}

impl Coordinator {
    pub fn new(
        env: Arc<Env>,
        store: Store,
        stop: StopSwitch,
        outbox: Arc<Notify>,
        direct: mpsc::Sender<Direct>,
    ) -> Self {
        let (events, runtime_events) = mpsc::channel(env.cfg.service.queue_capacity);
        Self {
            supervisor: Supervisor::new(env.cfg.clone(), events),
            env,
            store,
            stop,
            outbox,
            direct,
            jobs: JoinSet::new(),
            runtime_events,
            turns: HashMap::new(),
            approvals: HashMap::new(),
            paused: false,
            next_turn: 1,
        }
    }

    /// Runs until `shutdown`. Agent processes are gone when this returns.
    pub async fn run(mut self, mut control: mpsc::Receiver<Control>, shutdown: CancellationToken) -> Result<()> {
        self.flow(|f| f.recover()).await?;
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
                Some(done) = self.jobs.join_next() => self.internal(done).await,
                _ = tick.tick() => {
                    ticks += 1;
                    self.tick(ticks).await
                }
                Some(event) = self.runtime_events.recv() => match event {
                    // Frequent and without effect on the queue.
                    RuntimeEvent::Progress { turn, text } => {
                        if let Some(active) = self.turns.get_mut(&turn) {
                            active.progress = text;
                        }
                        continue;
                    }
                    event => self.runtime(event).await,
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
        // Turns stay marked as active: the next start reports them as interrupted.
        for turn in self.turns.values() {
            turn.cancel.cancel();
        }
        self.approvals.clear();
        self.runtime_events.close();
        while self.runtime_events.try_recv().is_ok() {}
        self.supervisor.shutdown().await;
        // A Git command that is killed leaves its lock file behind. The results
        // are not needed: the next start looks at the repository again.
        while self.jobs.join_next().await.is_some() {}
        result
    }

    /// Run `f` in one transaction, then carry out what it asked for.
    async fn flow<R, F>(&mut self, f: F) -> Result<R>
    where
        R: Send + 'static,
        F: FnOnce(&mut Flow<'_>) -> Result<R> + Send + 'static,
    {
        let env = self.env.clone();
        let (out, effects) = self
            .store
            .tx(move |c| {
                let mut flow = Flow::new(c, &env);
                let out = f(&mut flow)?;
                Ok((out, flow.effects))
            })
            .await?;
        self.outbox.notify_one();
        for effect in effects {
            self.apply(effect).await;
        }
        Ok(out)
    }

    async fn apply(&mut self, effect: Effect) {
        match effect {
            Effect::Paused(paused) => self.paused = paused,
            Effect::CancelTurns { root } => {
                let hit: Vec<TurnId> =
                    self.turns.iter().filter(|(_, t)| t.info.root_id == root).map(|(id, _)| *id).collect();
                for id in hit {
                    self.turns[&id].cancel.cancel();
                    self.settle_approvals(ApprovalStatus::Cancelled, |p| p.turn == id).await;
                }
            }
            Effect::CreateWorktree { root, project } => {
                let path = self.env.cfg.projects.get(&project).map(|p| p.path.clone()).unwrap_or_default();
                let state_dir = self.env.cfg.service.state_dir.clone();
                self.jobs.spawn(async move {
                    let result = workspace::create(&path, &state_dir, &project, &root).await;
                    Internal::Worktree { root, result: result.map_err(|e| format!("{e:#}")) }
                });
            }
            Effect::Commit { root, tree, author, subject } => {
                self.jobs.spawn(async move {
                    let result = workspace::commit(&tree, &author, &subject).await;
                    Internal::Commit { root, result: result.map_err(|e| format!("{e:#}")) }
                });
            }
        }
    }

    async fn control(&mut self, event: Control) -> Result<()> {
        match event {
            Control::Message(m, ack) => {
                let stop =
                    is_stop_command(&m, &self.env.usernames).then(|| store::conversation_id(m.chat_id, m.topic_id));
                let live = self.live();
                let result = self.flow(move |f| f.owner_message(&m, &live)).await;
                if let Some(conversation) = stop {
                    self.stop.release(&conversation);
                }
                // Also after an error: repeating a message that cannot be
                // handled would block all later ones.
                let _ = ack.send(());
                result
            }
            Control::Press(press, ack) => {
                let result = self.press(press).await;
                let _ = ack.send(());
                result
            }
        }
    }

    async fn internal(&mut self, done: Result<Internal, JoinError>) -> Result<()> {
        match done.context("a Git job failed, this is a bug")? {
            Internal::Worktree { root, result } => self.flow(move |f| f.worktree_ready(&root, result)).await,
            Internal::Commit { root, result } => self.flow(move |f| f.committed(&root, result)).await,
        }
    }

    async fn tick(&mut self, ticks: u64) -> Result<()> {
        let now = now_ms();
        self.settle_approvals(ApprovalStatus::Expired, |p| p.expires_ms <= now).await;
        self.supervisor.close_idle(Duration::from_secs(self.env.cfg.service.idle_timeout_secs));
        let days = i64::from(self.env.cfg.service.retention_days);
        if days > 0 && ticks % 3_600 == 1 {
            let deleted = self.store.tx(move |c| store::purge(c, now - days * 86_400_000)).await?;
            if deleted > 0 {
                tracing::info!(deleted, "removed old messages");
            }
        }
        if ticks.is_multiple_of(5) {
            self.flow(move |f| {
                f.expire_tasks()?;
                f.run_schedules(now)
            })
            .await?;
            let waiting: HashSet<TurnId> = self.approvals.values().map(|p| p.turn).collect();
            for (id, turn) in self.turns.iter().filter(|(id, _)| !waiting.contains(id)) {
                let Some((chat_id, topic)) = turn.info.conversation.rsplit_once(':') else { continue };
                let (Ok(chat_id), Ok(topic)) = (chat_id.parse(), topic.parse::<i32>()) else { continue };
                tracing::trace!(turn = id, "still working");
                let _ = self.direct.try_send(Direct::Typing {
                    bot: turn.info.agent.clone(),
                    chat_id,
                    topic_id: (topic != 0).then_some(topic),
                });
            }
        }
        Ok(())
    }

    fn live(&self) -> String {
        let mut lines: Vec<String> = self
            .turns
            .iter()
            .map(|(id, t)| {
                let waiting = self.approvals.values().any(|p| p.turn == *id);
                let what = if waiting { "waits for your approval" } else { t.progress.as_str() };
                format!("{}: {}s {what}", t.info.agent, t.started.elapsed().as_secs())
            })
            .collect();
        lines.sort();
        lines.push(format!("Agent processes: {}.", self.supervisor.live()));
        lines.join("\n")
    }

    // ---- turns --------------------------------------------------------------

    /// Start every waiting turn there is room for, oldest first.
    async fn dispatch(&mut self) -> Result<()> {
        if self.paused {
            return Ok(());
        }
        let env = self.env.clone();
        let queue: Vec<(QueuedTurn, PathBuf)> = self
            .store
            .tx(move |c| {
                let flow = Flow::new(c, &env);
                let mut folders: HashMap<String, PathBuf> = HashMap::new();
                let mut out = vec![];
                for turn in store::startable_turns(c)? {
                    let Some(root) = &turn.message.root_id else { continue };
                    if !folders.contains_key(root) {
                        let Some(task) = store::task(c, root)? else { continue };
                        folders.insert(root.clone(), flow.workspace(&task)?);
                    }
                    let folder = folders[root].clone();
                    out.push((turn, folder));
                }
                Ok(out)
            })
            .await?;

        let mut taken: HashSet<i64> = HashSet::new();
        for (first, workspace) in &queue {
            if taken.contains(&first.delivery_id) || self.stop.is_halted(&first.message.conversation_id) {
                continue;
            }
            let key = WorkerKey {
                conversation: first.message.conversation_id.clone(),
                agent: first.agent.clone(),
                workspace: workspace.clone(),
            };
            if !self.supervisor.has_room(&key) {
                continue;
            }
            // Questions and answers that piled up for a busy agent share a turn.
            let batch: Vec<QueuedTurn> = queue
                .iter()
                .map(|(turn, _)| turn)
                .filter(|t| {
                    t.delivery_id == first.delivery_id
                        || t.agent == first.agent
                            && t.message.root_id == first.message.root_id
                            && t.message.kind.can_batch()
                            && first.message.kind.can_batch()
                })
                .cloned()
                .collect();
            taken.extend(batch.iter().map(|t| t.delivery_id));
            self.start(key, batch).await?;
        }
        Ok(())
    }

    async fn start(&mut self, key: WorkerKey, batch: Vec<QueuedTurn>) -> Result<()> {
        let Some(info) = TurnInfo::from_queue(&batch) else { return Ok(()) };
        let attempts = batch.iter().map(|t| t.attempts).max().unwrap_or(0);
        let job = match self.flow(move |f| f.prepare(&batch)).await? {
            Prepared::Run(job) => job,
            Prepared::Gone => return Ok(()),
            Prepared::OutOfBudget(why) => {
                let root = info.root_id;
                return self.flow(move |f| f.out_of_budget(&root, why)).await;
            }
        };
        let id = self.next_turn;
        self.next_turn += 1;
        let cancel = CancellationToken::new();
        self.stop.register(id, &info.conversation, cancel.clone());
        let turn = Turn {
            id,
            access: job.access,
            session: job.session.clone(),
            prompt: job.prompt,
            preamble: job.preamble,
            cancel: cancel.clone(),
        };
        tracing::info!(turn = id, agent = %info.agent, kind = %info.messages[0].1.kind, "turn started");
        let active = ActiveTurn {
            info,
            key: key.clone(),
            access: job.access,
            attempts,
            seen: job.seen,
            had_session: job.session.is_some(),
            cancel,
            started: Instant::now(),
            progress: "working".into(),
        };
        self.turns.insert(id, active);
        if let Err(e) = self.supervisor.start(key, turn) {
            self.finished(id, Err(e)).await?;
        }
        Ok(())
    }

    async fn runtime(&mut self, event: RuntimeEvent) -> Result<()> {
        match event {
            RuntimeEvent::Session { turn, native_id, fresh } => {
                let Some(active) = self.turns.get(&turn) else { return Ok(()) };
                let WorkerKey { conversation, agent, workspace } = active.key.clone();
                let lost = fresh && active.had_session;
                let root = active.info.root_id.clone();
                self.flow(move |f| {
                    store::save_session(
                        f.connection(),
                        &conversation,
                        &agent,
                        &workspace.to_string_lossy(),
                        &native_id,
                    )?;
                    if lost {
                        let text = format!(
                            "{agent} could not continue its earlier session and got a summary of the chat instead."
                        );
                        f.notice(&conversation, Some(&root), text)?;
                    }
                    Ok(())
                })
                .await
            }
            RuntimeEvent::Permission { turn, request, reply } => self.permission(turn, request, reply).await,
            RuntimeEvent::Finished { turn, result } => self.finished(turn, result).await,
            RuntimeEvent::Stopped { worker } => {
                let Some(key) = self.supervisor.stopped(worker) else { return Ok(()) };
                let lost: Vec<TurnId> = self.turns.iter().filter(|(_, t)| t.key == key).map(|(id, _)| *id).collect();
                for id in lost {
                    let error = TurnError::new(ErrorKind::Crashed, "an internal error, see the log of the service");
                    self.finished(id, Err(error.sent())).await?;
                }
                Ok(())
            }
            RuntimeEvent::Progress { .. } => Ok(()),
        }
    }

    async fn finished(&mut self, id: TurnId, result: Result<String, TurnError>) -> Result<()> {
        let Some(active) = self.turns.remove(&id) else { return Ok(()) };
        self.stop.forget(id);
        self.supervisor.finished(&active.key);
        self.settle_approvals(ApprovalStatus::Cancelled, |p| p.turn == id).await;
        let seconds = active.started.elapsed().as_secs();
        let ActiveTurn { info, key, attempts, seen, .. } = active;
        match result {
            Ok(text) => {
                tracing::info!(turn = id, agent = %info.agent, seconds, "turn finished");
                self.flow(move |f| {
                    let folder = key.workspace.to_string_lossy();
                    store::set_seen(f.connection(), &key.conversation, &key.agent, &folder, seen)?;
                    f.turn_succeeded(&info, &text)
                })
                .await
            }
            Err(e) if e.can_retry() && attempts + 1 < MAX_ATTEMPTS => {
                tracing::warn!(turn = id, agent = %info.agent, error = %e, "turn will be tried again");
                self.flow(move |f| {
                    for (delivery, _) in &info.messages {
                        store::requeue(f.connection(), *delivery, 2_000 << attempts, &e.message)?;
                    }
                    store::refund_turn(f.connection(), &info.root_id)
                })
                .await
            }
            Err(e) => {
                tracing::warn!(turn = id, agent = %info.agent, seconds, error = %e, "turn failed");
                let state = match e.kind {
                    ErrorKind::Cancelled => DeliveryState::Cancelled,
                    _ => DeliveryState::Failed,
                };
                self.flow(move |f| f.turn_failed(&info, &e.to_string(), state)).await
            }
        }
    }

    // ---- approvals ------------------------------------------------------------

    async fn permission(
        &mut self,
        turn: TurnId,
        request: PermissionRequest,
        reply: oneshot::Sender<bool>,
    ) -> Result<()> {
        let Some(active) = self.turns.get(&turn).filter(|t| !t.cancel.is_cancelled()) else {
            return Ok(()); // dropping `reply` refuses
        };
        let agent = active.info.agent.clone();
        let verdict = judge(active.access, &active.key.workspace, &request);
        tracing::info!(turn, %agent, operation = ?request.operation, ?verdict, "permission requested");
        let too_long = request.summary.chars().count() > MAX_APPROVAL_TEXT;
        match verdict {
            Verdict::Allow => {
                let _ = reply.send(true);
                return Ok(());
            }
            Verdict::Ask if !too_long => {}
            Verdict::Ask | Verdict::Refuse => {
                let _ = reply.send(false);
                if too_long {
                    let (conversation, root) = (active.info.conversation.clone(), active.info.root_id.clone());
                    let text = format!("Refused a request of {agent}: it is too long to show you completely.");
                    return self.flow(move |f| f.notice(&conversation, Some(&root), text)).await;
                }
                return Ok(());
            }
        }

        let seconds = self.env.cfg.service.approval_timeout_secs;
        let text = format!("{agent} asks for permission:\n\n{}", request.summary);
        let expires_ms = now_ms().saturating_add(millis(Duration::from_secs(seconds)));
        let mut m = Message::new(&active.info.conversation, COORDINATOR, Kind::ApprovalRequest, &text);
        m.root_id = Some(active.info.root_id.clone());
        m.body.push_str(&format!("\n\nOnly for this one request. Expires in {} min.", seconds.div_ceil(60)));
        let approval = Approval {
            id: new_id(),
            root_id: active.info.root_id.clone(),
            message_id: m.id.clone(),
            agent,
            action_hash: hex(&Sha256::digest(format!("{turn}\n{}\n{}", request.summary, request.detail))),
            expires_ms,
        };
        let pending = PendingApproval {
            turn,
            reply,
            hash: approval.action_hash.clone(),
            message_id: m.id.clone(),
            text,
            expires_ms,
        };
        let id = approval.id.clone();
        let receiver = self.env.cfg.telegram.receiver.clone();
        self.flow(move |f| {
            store::insert_message(f.connection(), &m, None)?;
            store::insert_approval(f.connection(), &approval)?;
            // Button presses only reach the bot that posted them.
            store::queue_post(f.connection(), &m.id, &receiver)
        })
        .await?;
        self.approvals.insert(id, pending);
        Ok(())
    }

    async fn press(&mut self, press: Press) -> Result<()> {
        let answer = self.decide(&press).await?;
        let _ =
            self.direct.try_send(Direct::AnswerPress { bot: press.bot, query_id: press.query_id, text: answer.into() });
        Ok(())
    }

    async fn decide(&mut self, press: &Press) -> Result<&'static str> {
        const STALE: &str = "This request is no longer open.";
        let Some((id, hash, allow)) = parse_button(&press.data) else { return Ok(STALE) };
        let Some(pending) = self.approvals.get(id) else { return Ok(STALE) };
        // The button must sit on the very message that described the request.
        let (message_id, chat, tg_id) = (pending.message_id.clone(), press.chat_id, press.tg_message_id);
        let (key, prefix, user) = (id.to_owned(), hash.to_owned(), press.user_id);
        let status = if allow { ApprovalStatus::Approved } else { ApprovalStatus::Denied };
        let accepted = self
            .store
            .tx(move |c| {
                let on_message = store::message_for_post(c, chat, tg_id)?.is_some_and(|m| m.id == message_id);
                Ok(on_message && store::decide_approval(c, &key, &prefix, status, Some(user))?)
            })
            .await?;
        if !accepted {
            return Ok(STALE);
        }
        if let Some(pending) = self.approvals.remove(id) {
            let _ = pending.reply.send(allow);
            let text = format!("{}\n\n{}", pending.text, if allow { "✅ Approved" } else { "❌ Denied" });
            let _ = self.direct.try_send(Direct::Settle {
                chat_id: press.chat_id,
                tg_message_id: press.tg_message_id,
                text,
            });
        }
        tracing::info!(approval = id, %status, by = press.user_id, "approval decided");
        Ok(if allow { "Approved" } else { "Denied" })
    }

    /// Close approvals nobody decided. Their requests are refused.
    async fn settle_approvals(&mut self, status: ApprovalStatus, which: impl Fn(&PendingApproval) -> bool) {
        let ids: Vec<String> = self.approvals.iter().filter(|(_, p)| which(p)).map(|(id, _)| id.clone()).collect();
        for id in ids {
            let Some(pending) = self.approvals.remove(&id) else { continue };
            let PendingApproval { reply, hash, message_id, text, .. } = pending;
            let _ = reply.send(false);
            let posts = self
                .store
                .tx(move |c| {
                    store::decide_approval(c, &id, &hash, status, None)?;
                    store::posts_of(c, &message_id)
                })
                .await;
            match posts {
                Ok(posts) => {
                    for (chat_id, tg_message_id) in posts {
                        let text = format!("{text}\n\nNo longer open ({status}).");
                        let _ = self.direct.try_send(Direct::Settle { chat_id, tg_message_id, text });
                    }
                }
                Err(e) => tracing::error!(error = format!("{e:#}"), "cannot close an approval"),
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Allow,
    Refuse,
    Ask,
}

/// The standing permission policy. Anything not clearly harmless is asked.
fn judge(access: Access, workspace: &Path, r: &PermissionRequest) -> Verdict {
    let inside = !r.paths.is_empty() && r.paths.iter().all(|p| workspace::contains(workspace, p));
    match (r.operation, access) {
        (Operation::Read, _) if inside => Verdict::Allow,
        (Operation::Edit, Access::Write) if inside => Verdict::Allow,
        (Operation::Edit, Access::ReadOnly) => Verdict::Refuse,
        _ => Verdict::Ask,
    }
}

/// Button data, at most 64 bytes: `ap:<id>:<hash prefix>:<y|n>`.
pub fn button(id: &str, hash: &str, allow: bool) -> String {
    format!("ap:{id}:{}:{}", &hash[..HASH_PREFIX], if allow { 'y' } else { 'n' })
}

fn parse_button(data: &str) -> Option<(&str, &str, bool)> {
    let mut parts = data.strip_prefix("ap:")?.split(':');
    let (id, hash, choice) = (parts.next()?, parts.next()?, parts.next()?);
    let allow = match choice {
        "y" => true,
        "n" => false,
        _ => return None,
    };
    (parts.next().is_none() && hash.len() == HASH_PREFIX).then_some((id, hash, allow))
}

/// Create the state folder, readable by this user only.
pub fn prepare_state_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let mode = std::fs::metadata(dir)?.permissions().mode();
    ensure!(mode & 0o077 == 0, "{} is accessible to other users ({})", dir.display(), clip(&format!("{mode:o}"), 8));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_harmless_requests_pass_without_the_owner() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let check = |operation, access, path: &str| {
            let paths = if path.is_empty() { vec![] } else { vec![root.join(path)] };
            judge(access, root, &PermissionRequest { operation, summary: String::new(), detail: String::new(), paths })
        };
        use {Access::*, Operation::*};
        assert_eq!(check(Read, ReadOnly, "a.rs"), Verdict::Allow);
        assert_eq!(check(Edit, Write, "a.rs"), Verdict::Allow);
        assert_eq!(check(Edit, ReadOnly, "a.rs"), Verdict::Refuse);
        assert_eq!(check(Edit, Write, "../other/a.rs"), Verdict::Ask);
        assert_eq!(check(Edit, Write, ".git/config"), Verdict::Ask);
        assert_eq!(check(Edit, Write, ""), Verdict::Ask, "unknown target");
        assert_eq!(check(Read, ReadOnly, "/etc/passwd"), Verdict::Ask);
        for access in [ReadOnly, Write] {
            assert_eq!(check(Execute, access, "a.rs"), Verdict::Ask);
            assert_eq!(check(Other, access, "a.rs"), Verdict::Ask);
        }
    }

    #[tokio::test]
    async fn a_lost_worker_ends_its_turn() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("demo")).unwrap();
        // `cat` never answers the handshake, so the turn stays open.
        let cfg = crate::config::Config::parse(
            "[telegram]\nchat_id = -1001234567890\nowner_ids = [1]\nreceiver = \"codex\"\n\
             [agents.codex]\ncommand = \"/bin/cat\"\nprotocol = \"codex_app_server\"\nbot_token_env = \"T\"\n\
             [projects.demo]\npath = \"demo\"\n",
            dir.path(),
        )
        .unwrap();
        let env = Env { cfg: Arc::new(cfg), available: vec!["codex".into()], usernames: HashMap::new() };
        let store = Store::open(&dir.path().join("team.db")).unwrap();
        let (direct, _calls) = mpsc::channel(8);
        let mut coordinator =
            Coordinator::new(Arc::new(env), store, StopSwitch::default(), Arc::new(Notify::new()), direct);

        let ask = Inbound {
            chat_id: -1_001_234_567_890,
            topic_id: None,
            message_id: 1,
            reply_to: None,
            forwarded: false,
            text: "@codex hi".into(),
        };
        let (ack, _) = oneshot::channel();
        coordinator.control(Control::Message(ask, ack)).await.unwrap();
        coordinator.dispatch().await.unwrap();
        assert_eq!((coordinator.turns.len(), coordinator.supervisor.live()), (1, 1));

        coordinator.runtime(RuntimeEvent::Stopped { worker: 1 }).await.unwrap();
        assert_eq!((coordinator.turns.len(), coordinator.supervisor.live()), (0, 0));
        let told = coordinator.store.tx(|c| Ok(store::next_post(c, &[])?.map(|p| p.body))).await.unwrap();
        assert!(told.is_some_and(|text| text.contains("internal error")));
    }

    proptest::proptest! {
        #[test]
        fn no_button_data_is_a_problem(data in "(ap:)?\\PC{0,64}") {
            parse_button(&data);
        }
    }

    #[test]
    fn buttons_fit_telegram_and_survive_a_round_trip() {
        let (id, hash) = (new_id(), "ab".repeat(32));
        let data = button(&id, &hash, true);
        assert!(data.len() <= 64, "{}", data.len());
        assert_eq!(parse_button(&data), Some((id.as_str(), &hash[..16], true)));
        for bad in ["", "ap:x", "ap:x:short:y", "ap:x:0123456789abcdef:maybe", "ap:x:0123456789abcdef:y:z"] {
            assert_eq!(parse_button(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_halt_cancels_running_turns_and_blocks_new_ones() {
        let stop = StopSwitch::default();
        let (a, b, late) = (CancellationToken::new(), CancellationToken::new(), CancellationToken::new());
        stop.register(1, "here", a.clone());
        stop.register(2, "elsewhere", b.clone());
        stop.halt("here");
        assert!(a.is_cancelled() && !b.is_cancelled() && stop.is_halted("here"));
        stop.register(3, "here", late.clone());
        assert!(late.is_cancelled());
        stop.release("here");
        assert!(!stop.is_halted("here"));
    }

    #[test]
    fn stop_is_recognised_with_and_without_a_bot_name() {
        let ours = HashMap::from([("my_bot".to_string(), "codex".to_string())]);
        let check = |text: &str, forwarded| {
            let m =
                Inbound { chat_id: -1, topic_id: None, message_id: 1, reply_to: None, forwarded, text: text.into() };
            is_stop_command(&m, &ours)
        };
        assert!(check("/stop", false) && check(" /STOP@My_Bot now", false));
        assert!(!check("/stop@their_bot", false) && !check("/stopwatch", false) && !check("please /stop", false));
        assert!(!check("/stop", true), "forwarded text is not a command");
    }
}
