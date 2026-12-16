//! Every routing and task decision, as plain synchronous code over one database
//! transaction. Either all consequences of an event are stored or none are, so
//! a crash can never leave half a decision behind.
//!
//! What cannot happen inside a transaction is returned as an [`Effect`].

use anyhow::{Context as _, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use crate::actions::{self, Action, Choice, Reply, Verdict};
use crate::config::Config;
use crate::council::{self, Ballot, Council, Next, Tally};
use crate::model::{
    Access, COORDINATOR, DecisionStatus, DeliveryState, Kind, Mode, OWNER, TaskState, clip, count, new_id, now_ms,
    short,
};
use crate::prompt;
use crate::scheduler::{self, Cron};
use crate::store::{self, Claim, Conversation, Decision, Message, QueuedTurn, Task};
use crate::workspace::{Commit, Worktree};

/// Facts about this run that are not in the database.
pub struct Env {
    pub cfg: Arc<Config>,
    /// Agents that are enabled and whose program is installed.
    pub available: Vec<String>,
    /// Lower-case Telegram user name of each bot, to agent.
    pub usernames: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub enum Effect {
    CancelTurns { root: String },
    CreateWorktree { root: String, project: String },
    Commit { root: String, tree: Worktree, author: String, subject: String },
    Paused(bool),
}

/// An owner message as received from Telegram.
#[derive(Debug, Clone)]
pub struct Inbound {
    pub chat_id: i64,
    pub topic_id: Option<i32>,
    pub message_id: i32,
    pub reply_to: Option<i32>,
    /// Forwarded text is content, never a command.
    pub forwarded: bool,
    pub text: String,
}

/// A turn that was started, with the deliveries it answers.
#[derive(Debug, Clone)]
pub struct TurnInfo {
    pub agent: String,
    pub root_id: String,
    pub conversation: String,
    pub messages: Vec<(i64, Message)>,
}

impl TurnInfo {
    pub fn from_queue(turns: &[QueuedTurn]) -> Option<Self> {
        let first = turns.first()?;
        Some(Self {
            agent: first.agent.clone(),
            root_id: first.message.root_id.clone()?,
            conversation: first.message.conversation_id.clone(),
            messages: turns.iter().map(|t| (t.delivery_id, t.message.clone())).collect(),
        })
    }

    fn trigger(&self) -> &Message {
        &self.messages[self.messages.len() - 1].1
    }
}

pub enum Prepared {
    Run(Box<Job>),
    /// Nothing to run any more.
    Gone,
    OutOfBudget(&'static str),
}

pub struct Job {
    pub workspace: PathBuf,
    pub access: Access,
    pub session: Option<String>,
    pub prompt: String,
    pub preamble: String,
    /// Newest message this turn has been told about.
    pub seen: i64,
}

/// Stored in the `data` column of a root task.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct RootData {
    constraints: Vec<String>,
    council: Option<Council>,
    implementation: Option<Implementation>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Implementation {
    writer: String,
    reviewers: Vec<String>,
    step: Step,
    round: i64,
    tree: Option<Worktree>,
    /// Finished reviews of this round; `None` is a review without a verdict.
    reviews: BTreeMap<String, Option<(Verdict, String)>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Step {
    Preparing,
    Writing,
    Committing,
    Reviewing,
}

pub struct Flow<'a> {
    c: &'a Connection,
    env: &'a Env,
    pub effects: Vec<Effect>,
}

const HELP: &str = "\
Talk to one agent (@codex …), several, or @all. A message without a name goes to the agent you spoke to last, or is \
added as an instruction to the task that is running.

/mode direct | parallel | auto | council
/debate <question> – proposals, critique and a vote
/implement @writer [@reviewer …] <task> – change code on a separate branch
/status, /stop, /pause, /resume
/new – start fresh sessions
/project [name]
/decisions
/memory [add <note> | forget <number>]
/schedule [add <min hour day month weekday> @agent <task> | remove <number>]";

impl<'a> Flow<'a> {
    pub fn new(c: &'a Connection, env: &'a Env) -> Self {
        Self { c, env, effects: vec![] }
    }

    /// For storing something together with a transition.
    pub fn connection(&self) -> &Connection {
        self.c
    }

    // ---- owner input --------------------------------------------------------

    /// `live` describes running turns, for `/status`.
    pub fn owner_message(&mut self, m: &Inbound, live: &str) -> Result<()> {
        let conv = self.open_conversation(m.chat_id, m.topic_id)?;
        let replied = match m.reply_to {
            Some(id) => store::message_for_post(self.c, m.chat_id, id)?,
            None => None,
        };
        let mut msg = Message::new(&conv.id, OWNER, Kind::User, m.text.trim());
        msg.parent_id = replied.as_ref().map(|r| r.id.clone());
        let key = format!("tg:{}:{}", m.chat_id, m.message_id);
        if msg.body.is_empty() || !store::insert_message(self.c, &msg, Some(&key))? {
            return Ok(());
        }
        if !m.forwarded && msg.body.starts_with('/') {
            return self.command(conv, &msg, live);
        }
        if !m.forwarded {
            let targets = self.mentioned(&msg.body);
            return self.route(conv, &msg, replied.as_ref(), targets);
        }
        self.route(conv, &msg, replied.as_ref(), vec![])
    }

    fn open_conversation(&self, chat_id: i64, topic_id: Option<i32>) -> Result<Conversation> {
        let id = store::conversation_id(chat_id, topic_id);
        if let Some(mut conv) = store::conversation(self.c, &id)? {
            if !self.env.cfg.projects.contains_key(&conv.project) {
                conv.project = self.env.cfg.default_project(topic_id).to_owned();
                store::save_conversation(self.c, &conv)?;
            }
            return Ok(conv);
        }
        let project = self.env.cfg.default_project(topic_id).to_owned();
        let mode = self.env.cfg.projects.get(&project).map_or(Mode::Auto, |p| p.mode);
        let conv = Conversation { id, chat_id, topic_id, project, mode, last_agents: vec![], context_from: 0 };
        store::save_conversation(self.c, &conv)?;
        Ok(conv)
    }

    /// Agents named in the text, in order of appearance.
    fn mentioned(&self, text: &str) -> Vec<String> {
        let mut out: Vec<String> = vec![];
        let mut add = |name: &str| {
            if !out.iter().any(|n| n == name) {
                out.push(name.to_owned());
            }
        };
        for name in at_names(text) {
            if name == "all" {
                self.env.available.iter().for_each(|a| add(a));
            } else if self.env.cfg.agents.contains_key(&name) {
                add(&name);
            } else if let Some(agent) = self.env.usernames.get(&name) {
                add(agent);
            }
        }
        out
    }

    fn route(
        &mut self,
        conv: Conversation,
        msg: &Message,
        replied: Option<&Message>,
        mut targets: Vec<String>,
    ) -> Result<()> {
        if targets.is_empty() {
            targets.extend(replied.map(|r| r.sender.clone()).filter(|s| self.env.cfg.agents.contains_key(s)));
        }
        if targets.is_empty() {
            if let Some(root) = store::running_roots(self.c, Some(&conv.id))?.into_iter().next() {
                return self.add_constraint(&root, msg);
            }
            targets = conv.last_agents.clone();
            targets.retain(|t| self.env.available.contains(t));
        }
        if targets.is_empty() && self.env.available.len() == 1 {
            targets = self.env.available.clone();
        }
        if targets.is_empty() {
            let names: Vec<String> = self.env.available.iter().map(|a| format!("@{a}")).collect();
            return self.notice(&conv.id, None, format!("Who should answer? {} or @all", names.join(", ")));
        }
        self.start(conv, msg, targets, None)
    }

    fn add_constraint(&self, root: &Task, msg: &Message) -> Result<()> {
        let mut data = root_data(root)?;
        data.constraints.push(msg.body.clone());
        self.save_data(root, &data)?;
        store::attach_to_root(self.c, &msg.id, &root.id)?;
        let text = "Added to the running task. Agents see it from their next turn on; /stop ends the task.";
        self.notice(&root.conversation_id, Some(&root.id), text)
    }

    /// Create a root task and its first turns.
    fn start(
        &mut self,
        mut conv: Conversation,
        msg: &Message,
        mut agents: Vec<String>,
        mode: Option<Mode>,
    ) -> Result<()> {
        let missing: Vec<String> = agents.iter().filter(|a| !self.env.available.contains(a)).cloned().collect();
        if !missing.is_empty() {
            self.notice(
                &conv.id,
                None,
                format!("Not available on this host: {}. See `team doctor`.", missing.join(", ")),
            )?;
            agents.retain(|a| !missing.contains(a));
        }
        if agents.is_empty() {
            return Ok(());
        }
        if store::queued_turns(self.c)? + agents.len() > self.env.cfg.service.queue_capacity {
            return self.notice(&conv.id, None, "The queue is full. Try again later or use /stop.");
        }

        let limits = &self.env.cfg.limits;
        let mode =
            mode.unwrap_or(if conv.mode == Mode::Council && agents.len() < 2 { Mode::Direct } else { conv.mode });
        let mut data = RootData::default();
        match mode {
            Mode::Council => {
                let needed = count(&agents) * 3;
                if agents.len() < 2 {
                    return self.notice(&conv.id, None, "A debate needs at least two agents.");
                }
                if limits.max_turns < needed {
                    let text = format!(
                        "A debate of {} needs {needed} turns, the limit is {}.",
                        agents.len(),
                        limits.max_turns
                    );
                    return self.notice(&conv.id, None, text);
                }
                data.council = Some(Council::new(agents.clone()));
            }
            Mode::Implement => {
                let writer = agents[0].clone();
                if let Some(problem) = self.cannot_write(&conv.project, &writer) {
                    return self.notice(&conv.id, None, problem);
                }
                data.implementation = Some(Implementation {
                    writer,
                    reviewers: agents[1..].to_vec(),
                    step: Step::Preparing,
                    round: 1,
                    tree: None,
                    reviews: BTreeMap::new(),
                });
            }
            Mode::Direct | Mode::Parallel | Mode::Auto => {}
        }

        let id = new_id();
        let root = Task {
            id: id.clone(),
            root_id: id,
            parent_id: None,
            conversation_id: conv.id.clone(),
            project: conv.project.clone(),
            mode,
            creator: OWNER.into(),
            assignee: None,
            state: TaskState::Running,
            description: msg.body.clone(),
            max_turns: limits.max_turns,
            turns_used: 0,
            deadline_ms: now_ms() + limits.max_minutes * 60_000,
            data: serde_json::to_value(&data)?,
        };
        store::insert_task(self.c, &root)?;
        store::attach_to_root(self.c, &msg.id, &root.id)?;
        conv.last_agents = agents.clone();
        store::save_conversation(self.c, &conv)?;

        match mode {
            Mode::Council => {
                let request =
                    Message::new(&conv.id, OWNER, Kind::ProposalRequest, &msg.body).root(&root.id).to(&agents);
                self.ask_agents(&request, &agents)
            }
            Mode::Implement => {
                self.effects.push(Effect::CreateWorktree { root: root.id, project: root.project });
                Ok(())
            }
            _ => agents.iter().try_for_each(|a| store::queue_turn(self.c, &msg.id, a)),
        }
    }

    fn cannot_write(&self, project: &str, writer: &str) -> Option<String> {
        let cfg = &self.env.cfg;
        if !cfg.projects.get(project).is_some_and(|p| p.writable) {
            return Some(format!(
                "Project {project} is read-only. Set writable = true in the config to allow /implement."
            ));
        }
        if !cfg.agents.get(writer).is_some_and(|a| a.can_write) {
            return Some(format!("{writer} may not write (can_write = false in the config)."));
        }
        None
    }

    // ---- commands -------------------------------------------------------------

    fn command(&mut self, mut conv: Conversation, msg: &Message, live: &str) -> Result<()> {
        let (head, rest) = msg.body.split_once(char::is_whitespace).unwrap_or((&msg.body, ""));
        let (name, bot) = head[1..].split_once('@').unwrap_or((&head[1..], ""));
        if !bot.is_empty() && !self.env.usernames.contains_key(&bot.to_lowercase()) {
            return Ok(());
        }
        let rest = rest.trim();
        let text = match name.to_lowercase().as_str() {
            "start" | "help" => HELP.to_owned(),
            "mode" => match Mode::parse(rest).filter(|m| *m != Mode::Implement) {
                Some(mode) => {
                    conv.mode = mode;
                    store::save_conversation(self.c, &conv)?;
                    format!("Mode: {mode}.")
                }
                None => format!("Mode: {}. Choose direct, parallel, auto or council.", conv.mode),
            },
            "debate" | "implement" => {
                let implement = name.eq_ignore_ascii_case("implement");
                let mut agents = self.mentioned(rest);
                if agents.is_empty() && !implement {
                    agents = self.env.available.clone();
                }
                if rest.is_empty() || agents.is_empty() || rest.contains("@all") && implement {
                    let usage = "Use /debate <question>, or /implement @writer [@reviewer …] <task>.";
                    return self.notice(&conv.id, None, usage);
                }
                let mode = if implement { Mode::Implement } else { Mode::Council };
                return self.start(conv, msg, agents, Some(mode));
            }
            "project" => {
                if self.env.cfg.projects.contains_key(rest) {
                    conv.project = rest.to_owned();
                    store::save_conversation(self.c, &conv)?;
                    format!("Project: {rest}.")
                } else {
                    let names: Vec<&str> = self.env.cfg.projects.keys().map(String::as_str).collect();
                    format!("Project: {}. Available: {}.", conv.project, names.join(", "))
                }
            }
            "new" => {
                if !store::running_roots(self.c, Some(&conv.id))?.is_empty() {
                    "A task is still running. Use /stop first.".into()
                } else {
                    store::forget_sessions(self.c, &conv.id)?;
                    conv.context_from = store::last_seq(self.c)?;
                    store::save_conversation(self.c, &conv)?;
                    "New sessions. Earlier messages are no longer shared; project notes are kept.".into()
                }
            }
            "status" => self.status(&conv, live)?,
            "pause" | "resume" => {
                let pause = name.eq_ignore_ascii_case("pause");
                store::set_setting(self.c, "paused", if pause { "1" } else { "0" })?;
                self.effects.push(Effect::Paused(pause));
                if pause {
                    "Paused. Running turns finish, nothing new starts. Time limits keep counting.".into()
                } else {
                    "Resumed.".into()
                }
            }
            "stop" => {
                let roots = store::running_roots(self.c, Some(&conv.id))?;
                for root in &roots {
                    store::finish_root(self.c, &root.id, TaskState::Cancelled, "stopped by the owner")?;
                    self.effects.push(Effect::CancelTurns { root: root.id.clone() });
                }
                match roots.len() {
                    0 => "Nothing is running here.".into(),
                    n => format!("Stopped {n} task(s)."),
                }
            }
            "decisions" => self.decisions(&conv.project)?,
            "memory" => self.memory(&conv.project, rest, msg)?,
            "schedule" => self.schedule(&conv, rest)?,
            _ => "Unknown command. See /help.".into(),
        };
        self.notice(&conv.id, None, text)
    }

    fn status(&self, conv: &Conversation, live: &str) -> Result<String> {
        let mut text = format!("Project {}, mode {}.", conv.project, conv.mode);
        if store::setting(self.c, "paused")?.as_deref() == Some("1") {
            text.push_str(" Paused.");
        }
        for (name, _) in self.env.cfg.agents.iter().filter(|(n, _)| !self.env.available.contains(n)) {
            text.push_str(&format!("\n{name}: not available"));
        }
        let roots = store::running_roots(self.c, None)?;
        if roots.is_empty() {
            text.push_str("\nNo tasks.");
        }
        for r in &roots {
            let minutes = (r.deadline_ms - now_ms()).max(0) / 60_000;
            text.push_str(&format!(
                "\n• {} {} – {} of {} turns, {minutes} min left: {}",
                short(&r.id),
                r.mode,
                r.turns_used,
                r.max_turns,
                clip(&r.description, 60)
            ));
        }
        text.push_str(&format!("\nQueued turns: {}.", store::queued_turns(self.c)?));
        if !live.is_empty() {
            text.push_str(&format!("\n{live}"));
        }
        match store::undelivered_posts(self.c)? {
            0 => {}
            n => text.push_str(&format!("\n{n} message(s) may not have reached Telegram.")),
        }
        Ok(text)
    }

    fn decisions(&self, project: &str) -> Result<String> {
        let list = store::list_decisions(self.c, project, 10)?;
        if list.is_empty() {
            return Ok("No decisions yet.".into());
        }
        let mut text = String::new();
        for d in list {
            text.push_str(&format!("{} v{} {}: {}\n", d.id, d.version, d.status, clip(&d.proposal, 200)));
            for (who, ballot) in d.votes.iter().filter(|(_, b)| b.choice != Some(Choice::Approve)) {
                text.push_str(&format!("   {who}: {}\n", describe_ballot(ballot)));
            }
        }
        Ok(text)
    }

    fn memory(&self, project: &str, rest: &str, msg: &Message) -> Result<String> {
        if let Some(note) = rest.strip_prefix("add ").map(str::trim).filter(|n| !n.is_empty()) {
            store::remember(self.c, project, OWNER, &clip(note, 1_000), &msg.id)?;
            return Ok("Saved.".into());
        }
        if let Some(id) = rest.strip_prefix("forget ") {
            let gone = match id.trim().parse() {
                Ok(id) => store::forget_note(self.c, project, id)?,
                Err(_) => false,
            };
            return Ok(if gone { "Deleted." } else { "No such note." }.into());
        }
        let notes = store::notes(self.c, project, 30)?;
        if notes.is_empty() {
            return Ok(format!("No notes for {project}."));
        }
        Ok(notes
            .iter()
            .map(|(id, who, note)| format!("{id}. [{who}] {}", clip(note, 200)))
            .collect::<Vec<_>>()
            .join("\n"))
    }

    // ---- schedules ------------------------------------------------------------

    fn schedule(&self, conv: &Conversation, rest: &str) -> Result<String> {
        const USAGE: &str = "Use /schedule add 0 8 * * 1-5 @codex <task>: minute, hour, day, month and weekday.";
        let tz = self.env.cfg.service.time_zone()?;
        if let Some(new) = rest.strip_prefix("add ") {
            let (mut cron, mut prompt) = (vec![], new.trim());
            while cron.len() < 5
                && let Some((field, tail)) = prompt.split_once(char::is_whitespace)
            {
                cron.push(field);
                prompt = tail.trim_start();
            }
            let cron = cron.join(" ");
            let next = match Cron::parse(&cron) {
                Ok(parsed) => parsed.next(now_ms(), &tz),
                Err(e) => return Ok(format!("{e:#}. {USAGE}")),
            };
            let Some(next) = next else { return Ok("That never happens.".into()) };
            // Later nobody is there to ask who was meant.
            if self.mentioned(prompt).is_empty() {
                return Ok(format!("Name the agents that should do it. {USAGE}"));
            }
            let id = store::add_schedule(self.c, &conv.id, &cron, prompt, next)?;
            return Ok(format!("Schedule {id} added. First run: {}.", scheduler::show(next, &tz)));
        }
        if let Some(id) = rest.strip_prefix("remove ") {
            let gone = match id.trim().parse() {
                Ok(id) => store::remove_schedule(self.c, &conv.id, id)?,
                Err(_) => false,
            };
            return Ok(if gone { "Removed." } else { "No such schedule." }.into());
        }
        let list = store::schedules(self.c, None, Some(&conv.id))?;
        if list.is_empty() {
            return Ok(format!("No schedules. {USAGE}"));
        }
        let line = |s: &store::Schedule| {
            format!("{}. {} – next {}: {}", s.id, s.cron, scheduler::show(s.next_ms, &tz), clip(&s.prompt, 100))
        };
        Ok(list.iter().map(line).collect::<Vec<_>>().join("\n"))
    }

    /// Start what is due. Runs missed while the service was down or paused are
    /// made up for once, not one by one.
    pub fn run_schedules(&mut self, now: i64) -> Result<()> {
        if store::setting(self.c, "paused")?.as_deref() == Some("1") {
            return Ok(());
        }
        for s in store::schedules(self.c, Some(now), None)? {
            let tz = self.env.cfg.service.time_zone()?;
            let Some(next) = Cron::parse(&s.cron)?.next(now, &tz) else {
                store::remove_schedule(self.c, &s.conversation_id, s.id)?;
                continue;
            };
            store::advance_schedule(self.c, s.id, next, None)?;
            let still_running = match &s.last_root {
                Some(root) => self.running(root)?.is_some(),
                None => false,
            };
            if still_running {
                let text = format!("Schedule {} skipped, its previous run has not finished.", s.id);
                self.notice(&s.conversation_id, s.last_root.as_deref(), text)?;
                continue;
            }
            let Some(conv) = store::conversation(self.c, &s.conversation_id)? else { continue };
            self.notice(&conv.id, None, format!("Schedule {}: {}", s.id, clip(&s.prompt, 300)))?;
            let msg = Message::new(&conv.id, OWNER, Kind::User, &s.prompt);
            store::insert_message(self.c, &msg, None)?;
            let targets = self.mentioned(&s.prompt);
            self.start(conv, &msg, targets, None)?;
            let root = store::message(self.c, &msg.id)?.and_then(|m| m.root_id);
            store::advance_schedule(self.c, s.id, next, root.as_deref())?;
        }
        Ok(())
    }

    // ---- starting a turn --------------------------------------------------------

    /// Take the turn out of the root's budget and build its prompt.
    pub fn prepare(&self, turns: &[QueuedTurn]) -> Result<Prepared> {
        let Some(info) = TurnInfo::from_queue(turns) else { return Ok(Prepared::Gone) };
        let ids: Vec<i64> = turns.iter().map(|t| t.delivery_id).collect();
        match store::claim_turn(self.c, &info.root_id, &ids)? {
            Claim::Claimed => {}
            Claim::Gone => return Ok(Prepared::Gone),
            Claim::OutOfBudget(why) => return Ok(Prepared::OutOfBudget(why)),
        }
        let root = store::task(self.c, &info.root_id)?.context("claimed a turn of a missing task")?;
        let conv = store::conversation(self.c, &info.conversation)?.context("missing conversation")?;
        let workspace = self.workspace(&root)?;
        let messages: Vec<Message> = info.messages.iter().map(|(_, m)| m.clone()).collect();
        let kind = info.trigger().kind;

        let session = store::session(self.c, &conv.id, &info.agent, &workspace.to_string_lossy())?;
        let (session, seen) = match session {
            Some((id, seen)) => (Some(id), seen.max(conv.context_from)),
            None => (None, conv.context_from),
        };
        // During a council each agent works from the material it is given. The
        // chat would show it the others' proposals early, and who wrote them.
        let council = matches!(kind, Kind::ProposalRequest | Kind::CritiqueRequest | Kind::VoteRequest);
        let shareable = |m: &Message| {
            let this_task = m.root_id.as_deref() == Some(root.id.as_str());
            let is_the_request = this_task && m.kind == Kind::User && m.body == root.description;
            !is_the_request && !(council && this_task) && !messages.iter().any(|b| b.id == m.id)
        };
        let mut context = store::recent_messages(self.c, &conv.id, seen, 12)?;
        context.retain(|m| shareable(m) && (m.sender != info.agent || session.is_none()));
        let mut earlier = match session {
            Some(_) => store::recent_messages(self.c, &conv.id, conv.context_from, 24)?,
            None => vec![],
        };
        earlier.retain(|m| m.seq <= seen && shareable(m));

        let peers: Vec<String> = self.env.available.iter().filter(|a| **a != info.agent).cloned().collect();
        let notes = store::notes(self.c, &root.project, 10)?;
        let data = root_data(&root)?;
        Ok(Prepared::Run(Box::new(Job {
            access: if kind == Kind::Implement { Access::Write } else { Access::ReadOnly },
            session,
            prompt: prompt::turn(&prompt::TurnPrompt {
                agent: &info.agent,
                root: &root,
                messages: &messages,
                context: &context,
                notes: &notes,
                constraints: &data.constraints,
            }),
            preamble: prompt::preamble(&info.agent, &peers, &earlier),
            workspace,
            seen: store::last_seq(self.c)?,
        })))
    }

    /// Folder the turns of this root run in.
    pub fn workspace(&self, root: &Task) -> Result<PathBuf> {
        if let Some(tree) = root_data(root)?.implementation.and_then(|i| i.tree) {
            return Ok(tree.path);
        }
        let project = self.env.cfg.projects.get(&root.project);
        Ok(project.with_context(|| format!("project {} is no longer configured", root.project))?.path.clone())
    }

    // ---- finished turns -----------------------------------------------------------

    pub fn turn_succeeded(&mut self, t: &TurnInfo, raw: &str) -> Result<()> {
        for (id, _) in &t.messages {
            store::set_delivery(self.c, *id, DeliveryState::Done, None)?;
        }
        // A stopped task stays silent, whatever still arrives.
        let Some(root) = self.running(&t.root_id)? else { return Ok(()) };
        let reply = actions::parse_reply(raw);
        if let Some(problem) = &reply.problem {
            let text = format!("Ignored the action block of {}: {}", t.agent, clip(problem, 200));
            self.notice(&root.conversation_id, Some(&root.id), text)?;
        }
        for action in &reply.actions {
            if let Action::Remember { note } = action {
                store::remember(self.c, &root.project, &t.agent, &clip(note, 1_000), &t.trigger().id)?;
            }
        }
        match t.trigger().kind {
            Kind::ProposalRequest | Kind::CritiqueRequest => self.council_turn(&root, t, Some(reply)),
            Kind::VoteRequest => self.vote_turn(&root, t, Some(reply)),
            Kind::Implement => self.written(root, t, &reply),
            Kind::ReviewRequest => self.reviewed(root, t, Some(reply)),
            _ => self.peer_turn(root, t, reply),
        }
    }

    /// `state` records how it ended: failed, cancelled or interrupted.
    pub fn turn_failed(&mut self, t: &TurnInfo, reason: &str, state: DeliveryState) -> Result<()> {
        for (id, _) in &t.messages {
            store::set_delivery(self.c, *id, state, Some(reason))?;
        }
        let Some(root) = self.running(&t.root_id)? else { return Ok(()) };
        self.notice(&root.conversation_id, Some(&root.id), format!("{} {reason}", t.agent))?;
        match t.trigger().kind {
            Kind::ProposalRequest | Kind::CritiqueRequest => self.council_turn(&root, t, None),
            Kind::VoteRequest => self.vote_turn(&root, t, None),
            Kind::ReviewRequest => self.reviewed(root, t, None),
            Kind::Implement => {
                let kept = match root_data(&root)?.implementation.and_then(|i| i.tree) {
                    Some(tree) => format!("Unfinished work is in {}.", tree.path.display()),
                    None => String::new(),
                };
                self.finish(&root, TaskState::Failed, &format!("Implementation stopped. {kept}"))
            }
            _ => {
                // Whoever asked must not wait for an answer that never comes.
                for (_, question) in t.messages.iter().filter(|(_, m)| self.is_agent_question(m)) {
                    self.finish_delegation(question, TaskState::Failed, reason)?;
                    let text = format!("{} did not answer: it {reason}", t.agent);
                    let answer = Message::new(&root.conversation_id, COORDINATOR, Kind::Answer, text)
                        .root(&root.id)
                        .parent(question)
                        .to(&[&question.sender]);
                    self.deliver(&root, &answer, std::slice::from_ref(&question.sender))?;
                }
                self.close_if_done(&root)
            }
        }
    }

    /// The budget is used up: end the task and say so.
    pub fn out_of_budget(&mut self, root_id: &str, why: &str) -> Result<()> {
        let Some(root) = self.running(root_id)? else { return Ok(()) };
        self.effects.push(Effect::CancelTurns { root: root.id.clone() });
        let tree = root_data(&root)?.implementation.and_then(|i| i.tree);
        let branch = tree.map(|t| format!(" Work so far is on branch {}.", t.branch)).unwrap_or_default();
        let text = format!(
            "Stopped: {why} reached after {} of {} turns. The findings so far are above; your call how to go on.{branch}",
            root.turns_used, root.max_turns
        );
        self.finish(&root, TaskState::Failed, &text)
    }

    /// End tasks whose time is up, also if no turn is waiting.
    pub fn expire_tasks(&mut self) -> Result<()> {
        for root in store::running_roots(self.c, None)? {
            if now_ms() >= root.deadline_ms {
                self.out_of_budget(&root.id, "time limit")?;
            }
        }
        Ok(())
    }

    /// Clean up after the previous run of the service.
    pub fn recover(&mut self) -> Result<()> {
        let paused = store::setting(self.c, "paused")?.as_deref() == Some("1");
        self.effects.push(Effect::Paused(paused));
        for turn in store::mark_interrupted(self.c)? {
            if let Some(info) = TurnInfo::from_queue(&[turn]) {
                let reason = "was interrupted by a restart. The turn is not repeated, because it may have had effects.";
                self.turn_failed(&info, reason, DeliveryState::Interrupted)?;
            }
        }
        for root in store::running_roots(self.c, None)? {
            let data = root_data(&root)?;
            if !self.env.cfg.projects.contains_key(&root.project) {
                self.finish(&root, TaskState::Failed, "Stopped: the project is no longer configured.")?;
                continue;
            }
            match data.implementation {
                Some(i) if i.step == Step::Preparing => {
                    self.finish(
                        &root,
                        TaskState::Failed,
                        "The restart interrupted the preparation. Please send /implement again.",
                    )?;
                }
                Some(Implementation { step: Step::Committing, tree: Some(tree), writer, .. }) => {
                    let subject = root.description.clone();
                    self.effects.push(Effect::Commit { root: root.id, tree, author: writer, subject });
                }
                _ => self.close_if_done(&root)?,
            }
        }
        Ok(())
    }

    fn running(&self, root_id: &str) -> Result<Option<Task>> {
        Ok(store::task(self.c, root_id)?.filter(|t| t.state == TaskState::Running))
    }

    fn finish(&self, root: &Task, state: TaskState, text: &str) -> Result<()> {
        if store::finish_root(self.c, &root.id, state, text)? {
            self.notice(&root.conversation_id, Some(&root.id), text)?;
        }
        Ok(())
    }

    /// Conversations without a fixed procedure end when nobody has a turn left.
    fn close_if_done(&self, root: &Task) -> Result<()> {
        let open_ended = matches!(root.mode, Mode::Direct | Mode::Parallel | Mode::Auto);
        if open_ended && store::open_turns(self.c, &root.id)? == 0 {
            store::finish_root(self.c, &root.id, TaskState::Completed, "")?;
        }
        Ok(())
    }

    // ---- free conversation ------------------------------------------------------------

    fn peer_turn(&mut self, root: Task, t: &TurnInfo, reply: Reply) -> Result<()> {
        let questions: Vec<&Message> =
            t.messages.iter().map(|(_, m)| m).filter(|m| self.is_agent_question(m)).collect();
        let text = match (reply.text.is_empty(), reply.actions.is_empty()) {
            (false, _) => reply.text.clone(),
            (true, true) => "(no reply)".into(),
            (true, false) if !questions.is_empty() => "(no further comment)".into(),
            (true, false) => String::new(),
        };
        // One copy per question, so every asker gets an answer; posted once.
        for (i, question) in questions.iter().enumerate() {
            self.finish_delegation(question, TaskState::Completed, &text)?;
            let answer = Message::new(&root.conversation_id, &t.agent, Kind::Answer, &text)
                .root(&root.id)
                .parent(question)
                .to(&[&question.sender]);
            self.deliver(&root, &answer, std::slice::from_ref(&question.sender))?;
            if i == 0 {
                store::queue_post(self.c, &answer.id, &t.agent)?;
            }
        }
        if questions.is_empty() && !text.is_empty() {
            let answer = Message::new(&root.conversation_id, &t.agent, Kind::Answer, &text)
                .root(&root.id)
                .parent(t.trigger())
                .to(&[OWNER]);
            self.post(&answer)?;
        }
        for action in reply.actions {
            self.peer_action(&root, t, action)?;
        }
        self.close_if_done(&root)
    }

    fn peer_action(&mut self, root: &Task, t: &TurnInfo, action: Action) -> Result<()> {
        if matches!(action, Action::Remember { .. }) {
            return Ok(());
        }
        let refuse =
            |why: &str| self.notice(&root.conversation_id, Some(&root.id), format!("Not done for {}: {why}", t.agent));
        if !root.mode.allows_peers() {
            return refuse(&format!("agents do not contact each other in {} mode.", root.mode));
        }
        let others: Vec<String> = self.env.available.iter().filter(|a| **a != t.agent).cloned().collect();
        match action {
            Action::SendMessage { to, text } => {
                let mut to: Vec<String> = to.iter().map(|n| n.trim_start_matches('@').to_lowercase()).collect();
                to.sort();
                to.dedup();
                if to.is_empty() || to.iter().any(|n| !others.contains(n)) {
                    return refuse(&format!("cannot send a message to {}.", to.join(", ")));
                }
                self.question(root, t, &to, text)
            }
            Action::Broadcast { text } if !others.is_empty() => self.question(root, t, &others, text),
            Action::DelegateTask { to, description } => {
                let to = to.trim_start_matches('@').to_lowercase();
                if !others.contains(&to) {
                    return refuse(&format!("cannot delegate to {to}."));
                }
                if store::count_children(self.c, &root.id)? >= self.env.cfg.limits.max_delegations {
                    return refuse("the delegation limit of this task is reached.");
                }
                let child = Task {
                    id: new_id(),
                    root_id: root.id.clone(),
                    parent_id: Some(t.trigger().subject.clone().unwrap_or_else(|| root.id.clone())),
                    creator: t.agent.clone(),
                    assignee: Some(to.clone()),
                    description: description.clone(),
                    // The budget stays with the root.
                    max_turns: 0,
                    turns_used: 0,
                    deadline_ms: 0,
                    data: serde_json::json!({}),
                    ..root.clone()
                };
                let mut m = Message::new(&root.conversation_id, &t.agent, Kind::Delegation, description)
                    .root(&root.id)
                    .parent(t.trigger())
                    .to(&[&to]);
                m.subject = Some(child.id.clone());
                store::insert_task(self.c, &child)?;
                if !self.deliver_once(root, &m, &[to])? {
                    store::finish_task(self.c, &child.id, TaskState::Cancelled, "not delivered")?;
                }
                Ok(())
            }
            Action::ProposeDecision { proposal, rationale } => {
                let (id, version) = match store::open_decision(self.c, &root.id)? {
                    Some(d) if d.proposer != t.agent => {
                        return refuse(&format!("{} is still being voted on.", d.id));
                    }
                    Some(d) => (d.id, d.version + 1),
                    None => (store::next_decision_id(self.c)?, 1),
                };
                if others.is_empty() {
                    return refuse("there is nobody to vote.");
                }
                let own = Ballot { choice: Some(Choice::Approve), rationale: "proposed it".into() };
                let decision = Decision {
                    id,
                    version,
                    root_id: root.id.clone(),
                    conversation_id: root.conversation_id.clone(),
                    project: root.project.clone(),
                    proposer: t.agent.clone(),
                    proposal,
                    rationale,
                    voters: self.env.available.clone(),
                    votes: [(t.agent.clone(), own)].into(),
                    status: DecisionStatus::Voting,
                };
                self.open_vote(decision, t.trigger().generation)
            }
            _ => refuse("that action does not belong here."),
        }
    }

    fn question(&self, root: &Task, t: &TurnInfo, to: &[String], text: String) -> Result<()> {
        let m = Message::new(&root.conversation_id, &t.agent, Kind::Question, text)
            .root(&root.id)
            .parent(t.trigger())
            .to(to);
        self.deliver_once(root, &m, to).map(|_| ())
    }

    /// Like `deliver`, but the same text to the same agents is sent only once
    /// per task. Also shows the message in the chat.
    fn deliver_once(&self, root: &Task, m: &Message, to: &[String]) -> Result<bool> {
        let words = m.body.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        let key = hex(&Sha256::digest(format!("{}\n{}\n{}\n{words}", root.id, m.sender, to.join(","))));
        if m.generation > self.env.cfg.limits.max_generation {
            self.notice(&root.conversation_id, Some(&root.id), self.too_deep(m))?;
            return Ok(false);
        }
        if !store::insert_message(self.c, m, Some(&key))? {
            let text = format!("Dropped a repeated message from {}.", m.sender);
            self.notice(&root.conversation_id, Some(&root.id), text)?;
            return Ok(false);
        }
        to.iter().try_for_each(|a| store::queue_turn(self.c, &m.id, a))?;
        store::queue_post(self.c, &m.id, self.bot_for(&m.sender))?;
        Ok(true)
    }

    /// Store a message and give each recipient a turn, unless the chain of
    /// messages has become too long.
    fn deliver(&self, root: &Task, m: &Message, to: &[String]) -> Result<()> {
        store::insert_message(self.c, m, None)?;
        if m.generation > self.env.cfg.limits.max_generation {
            return self.notice(&root.conversation_id, Some(&root.id), self.too_deep(m));
        }
        to.iter().try_for_each(|a| store::queue_turn(self.c, &m.id, a))
    }

    fn too_deep(&self, m: &Message) -> String {
        format!(
            "Message from {} not passed on: the exchange is {} steps deep, the limit is {}.",
            m.sender, m.generation, self.env.cfg.limits.max_generation
        )
    }

    fn is_agent_question(&self, m: &Message) -> bool {
        m.kind.expects_answer() && self.env.cfg.agents.contains_key(&m.sender)
    }

    fn finish_delegation(&self, m: &Message, state: TaskState, result: &str) -> Result<()> {
        if let (Kind::Delegation, Some(task)) = (m.kind, &m.subject) {
            store::finish_task(self.c, task, state, &clip(result, 4_000))?;
        }
        Ok(())
    }

    // ---- council ------------------------------------------------------------------------

    fn council_turn(&mut self, root: &Task, t: &TurnInfo, reply: Option<Reply>) -> Result<()> {
        let mut data = root_data(root)?;
        let Some(council) = data.council.as_mut() else { return Ok(()) };
        let labels = council.labelled(&root.id);
        let critique = t.trigger().kind == Kind::CritiqueRequest;
        if let Some(reply) = reply.filter(|r| !r.text.is_empty() || !r.actions.is_empty()) {
            let mut text = reply.text.clone();
            if critique {
                council.critiques.insert(t.agent.clone(), clip(&text, 3_000));
                for action in reply.actions {
                    match action {
                        Action::Prefer { option } => {
                            let option = option.trim().to_uppercase();
                            if let Some((_, author)) = labels.iter().find(|(label, _)| *label == option) {
                                council.preferences.insert(t.agent.clone(), author.clone());
                                text.push_str(&format!("\n\nPrefers the proposal of {author}."));
                            }
                        }
                        Action::ProposeDecision { proposal, .. } => {
                            text.push_str(&format!("\n\nRevised proposal:\n{proposal}"));
                            council.proposals.insert(t.agent.clone(), proposal);
                        }
                        _ => {}
                    }
                }
            } else if !text.is_empty() {
                council.proposals.insert(t.agent.clone(), text.clone());
            }
            let kind = if critique { Kind::Critique } else { Kind::Proposal };
            if !text.is_empty() {
                self.post(&Message::new(&root.conversation_id, &t.agent, kind, text).root(&root.id))?;
            }
        }

        // Leave enough turns for the vote.
        let size = count(&council.participants);
        let left = root.max_turns - root.turns_used;
        let rounds = if left < 2 * size { council.round } else { self.env.cfg.limits.council_rounds };
        let next = council.done(&t.agent, &root.id, rounds);
        let council = council.clone();
        self.save_data(root, &data)?;
        match next {
            Next::Wait => Ok(()),
            Next::NoProposals => self.finish(root, TaskState::Failed, "The debate ended without a proposal."),
            Next::Critique => self.request_critique(root, &council),
            Next::Vote { author } => {
                let proposal = council.proposals.get(&author).cloned().unwrap_or_default();
                let decision = Decision {
                    id: store::next_decision_id(self.c)?,
                    version: 1,
                    root_id: root.id.clone(),
                    conversation_id: root.conversation_id.clone(),
                    project: root.project.clone(),
                    proposer: author,
                    proposal,
                    rationale: String::new(),
                    voters: council.participants,
                    votes: BTreeMap::new(),
                    status: DecisionStatus::Voting,
                };
                self.open_vote(decision, t.trigger().generation)
            }
        }
    }

    fn request_critique(&self, root: &Task, council: &Council) -> Result<()> {
        self.notice(&root.conversation_id, Some(&root.id), format!("Round {}: critique.", council.round))?;
        for agent in &council.participants {
            let mut body = String::from("Proposals:\n");
            for (label, author) in council.labelled(&root.id) {
                let own = if author == *agent { " (yours)" } else { "" };
                body.push_str(&format!("\n--- Proposal {label}{own}\n{}\n", clip(&council.proposals[&author], 4_000)));
            }
            let others = council.critiques.iter().filter(|(who, _)| *who != agent);
            for (i, (_, text)) in others.enumerate() {
                body.push_str(&format!("\n--- Critique {} from the last round\n{text}\n", i + 1));
            }
            let m = Message::new(&root.conversation_id, COORDINATOR, Kind::CritiqueRequest, body)
                .root(&root.id)
                .to(&[agent]);
            self.ask_agents(&m, std::slice::from_ref(agent))?;
        }
        Ok(())
    }

    /// Ask for votes on one exact text. Votes on earlier versions stop counting.
    fn open_vote(&self, decision: Decision, generation: i64) -> Result<()> {
        let d = &decision;
        store::cancel_vote_requests(self.c, &d.root_id)?;
        store::insert_decision(self.c, d)?;
        let mut body = format!("Decision {}, version {}:\n\n{}", d.id, d.version, d.proposal);
        if !d.rationale.is_empty() {
            body.push_str(&format!("\n\nReason given: {}", d.rationale));
        }
        self.notice(&d.conversation_id, Some(&d.root_id), format!("Vote. {body}"))?;
        let voters: Vec<String> = d.voters.iter().filter(|v| !d.votes.contains_key(*v)).cloned().collect();
        let mut m = Message::new(&d.conversation_id, COORDINATOR, Kind::VoteRequest, body).root(&d.root_id).to(&voters);
        m.generation = generation;
        m.subject = Some(version_label(d));
        self.ask_agents(&m, &voters)
    }

    fn vote_turn(&mut self, root: &Task, t: &TurnInfo, reply: Option<Reply>) -> Result<()> {
        let current = store::open_decision(self.c, &root.id)?;
        let Some(mut d) = current.filter(|d| t.trigger().subject == Some(version_label(d))) else {
            return self.close_if_done(root); // voted on a text that has been replaced
        };
        let mut ballot = Ballot { choice: None, rationale: "no valid vote".into() };
        if let Some(reply) = reply {
            let mut counter = None;
            for action in reply.actions {
                match action {
                    Action::Vote { decision_id, version, choice, rationale }
                        if decision_id == d.id && version == d.version =>
                    {
                        ballot = Ballot { choice: Some(choice), rationale: clip(&rationale, 1_000) };
                    }
                    Action::ProposeDecision { proposal, .. } => counter = Some(proposal),
                    _ => {}
                }
            }
            let text = format!("{}: {}\n{}", version_label(&d), describe_ballot(&ballot), reply.text);
            self.post(&Message::new(&root.conversation_id, &t.agent, Kind::Vote, text.trim_end()).root(&root.id))?;
            if let Some(text) = counter.filter(|_| ballot.choice == Some(Choice::Object)) {
                let mut data = root_data(root)?;
                if let Some(council) = data.council.as_mut() {
                    council.counter.get_or_insert((t.agent.clone(), text));
                    self.save_data(root, &data)?;
                }
            }
        }
        d.votes.insert(t.agent.clone(), ballot);
        match council::tally(&d.voters, &d.votes) {
            None => store::save_votes(self.c, &d),
            Some(tally) => self.conclude(root, t, d, &tally),
        }
    }

    fn conclude(&mut self, root: &Task, t: &TurnInfo, mut d: Decision, tally: &Tally) -> Result<()> {
        d.status = if tally.approved() { DecisionStatus::Approved } else { DecisionStatus::Unresolved };
        store::save_votes(self.c, &d)?;

        // One corrected version may be voted on if an objector supplied it.
        let mut data = root_data(store::task(self.c, &root.id)?.as_ref().unwrap_or(root))?;
        if let Some((author, text)) = data.council.as_mut().and_then(|c| c.counter.take())
            && !tally.approved()
            && d.version == 1
            && root.max_turns - root.turns_used >= count(&d.voters)
        {
            self.save_data(root, &data)?;
            let revised = Decision {
                version: d.version + 1,
                proposer: author,
                proposal: text,
                rationale: String::new(),
                votes: BTreeMap::new(),
                status: DecisionStatus::Voting,
                ..d
            };
            return self.open_vote(revised, t.trigger().generation);
        }

        let mut text = if tally.approved() {
            format!("{} approved by {}.\n\n{}", version_label(&d), tally.approvals.join(", "), d.proposal)
        } else {
            let mut text =
                format!("No agreement on {}. Your call.\nFor: {}", version_label(&d), list(&tally.approvals));
            for who in [&tally.objections, &tally.abstentions, &tally.missing].into_iter().flatten() {
                text.push_str(&format!("\n{who}: {}", d.votes.get(who).map(describe_ballot).unwrap_or_default()));
            }
            text
        };
        if root.mode == Mode::Council {
            let state = if tally.approved() { TaskState::Completed } else { TaskState::Failed };
            if tally.approved() {
                text.push_str("\n\nNothing has been changed yet. Use /implement to have it built.");
            }
            return self.finish(root, state, &text);
        }
        self.notice(&root.conversation_id, Some(&root.id), &text)?;
        let result = Message::new(&root.conversation_id, COORDINATOR, Kind::Answer, text)
            .root(&root.id)
            .parent(t.trigger())
            .to(&[&d.proposer]);
        self.deliver(root, &result, std::slice::from_ref(&d.proposer))?;
        self.close_if_done(root)
    }

    // ---- implementation -------------------------------------------------------------------

    pub fn worktree_ready(&mut self, root_id: &str, result: Result<Worktree, String>) -> Result<()> {
        let Some(root) = self.running(root_id)? else { return Ok(()) };
        let mut data = root_data(&root)?;
        let Some(i) = data.implementation.as_mut() else { return Ok(()) };
        let tree = match result {
            Ok(tree) => tree,
            Err(e) => return self.finish(&root, TaskState::Failed, &format!("Cannot prepare the worktree: {e}")),
        };
        let dirty = if tree.owner_had_changes { " Your uncommitted changes are not included." } else { "" };
        let text = format!("{} works on branch {}, from {}.{dirty}", i.writer, tree.branch, short(&tree.base));
        i.step = Step::Writing;
        i.tree = Some(tree);
        let writer = i.writer.clone();
        self.save_data(&root, &data)?;
        self.notice(&root.conversation_id, Some(&root.id), text)?;
        let m = Message::new(&root.conversation_id, OWNER, Kind::Implement, &root.description)
            .root(&root.id)
            .to(&[&writer]);
        self.ask_agents(&m, &[writer])
    }

    fn written(&mut self, root: Task, t: &TurnInfo, reply: &Reply) -> Result<()> {
        let mut data = root_data(&root)?;
        let Some(i) = data.implementation.as_mut() else { return Ok(()) };
        let Some(tree) = i.tree.clone() else { return Ok(()) };
        i.step = Step::Committing;
        self.save_data(&root, &data)?;
        let text = if reply.text.is_empty() { "(no reply)" } else { &reply.text };
        self.post(&Message::new(&root.conversation_id, &t.agent, Kind::Answer, text).root(&root.id))?;
        let subject = root.description.replace('\n', " ");
        self.effects.push(Effect::Commit { root: root.id, tree, author: t.agent.clone(), subject });
        Ok(())
    }

    pub fn committed(&mut self, root_id: &str, result: Result<Commit, String>) -> Result<()> {
        let Some(root) = self.running(root_id)? else { return Ok(()) };
        let mut data = root_data(&root)?;
        let Some(i) = data.implementation.as_mut() else { return Ok(()) };
        let Some(tree) = i.tree.clone() else { return Ok(()) };
        let commit = match result {
            Ok(commit) => commit,
            Err(e) => {
                let text = format!("Cannot commit the work: {e}\nIt is still in {}.", tree.path.display());
                return self.finish(&root, TaskState::Failed, &text);
            }
        };
        let Some(head) = commit.head else {
            return self.finish(&root, TaskState::Completed, "Finished without changing any files.");
        };
        let change = format!("Branch {}, {}..{}\n{}", tree.branch, short(&tree.base), short(&head), commit.stat);
        if i.reviewers.is_empty() {
            return self.finish(
                &root,
                TaskState::Completed,
                &format!("Done, not reviewed.\n{change}\n{}", merge_hint(&tree)),
            );
        }
        i.step = Step::Reviewing;
        i.reviews.clear();
        let reviewers = i.reviewers.clone();
        self.save_data(&root, &data)?;
        self.notice(&root.conversation_id, Some(&root.id), format!("{change}\nReview by {}.", reviewers.join(", ")))?;
        let body = format!(
            "Review the change of {} on {change}\n\nSee it with: git diff {}..{head}",
            data_writer(&data),
            tree.base
        );
        let m =
            Message::new(&root.conversation_id, COORDINATOR, Kind::ReviewRequest, body).root(&root.id).to(&reviewers);
        self.ask_agents(&m, &reviewers)
    }

    fn reviewed(&mut self, root: Task, t: &TurnInfo, reply: Option<Reply>) -> Result<()> {
        let mut data = root_data(&root)?;
        let Some(i) = data.implementation.as_mut() else { return Ok(()) };
        let Some(tree) = i.tree.clone() else { return Ok(()) };
        let mut verdict = None;
        if let Some(reply) = reply {
            for action in reply.actions {
                if let Action::Review { verdict: v, comments } = action {
                    let detail = if comments.trim().is_empty() { reply.text.clone() } else { comments };
                    verdict = Some((v, clip(&detail, 4_000)));
                }
            }
            let label = match &verdict {
                Some((Verdict::Approve, _)) => "Review: approved",
                Some((Verdict::Changes, _)) => "Review: changes needed",
                None => "Review without a verdict",
            };
            let shown = match &verdict {
                Some((_, detail)) if reply.text.is_empty() => detail.clone(),
                _ => reply.text,
            };
            self.post(
                &Message::new(&root.conversation_id, &t.agent, Kind::Review, format!("{label}\n{shown}"))
                    .root(&root.id),
            )?;
        }
        i.reviews.insert(t.agent.clone(), verdict);
        if i.reviews.len() < i.reviewers.len() {
            return self.save_data(&root, &data);
        }

        let findings: Vec<String> = i
            .reviews
            .iter()
            .filter_map(|(who, v)| {
                v.as_ref().filter(|(v, _)| *v == Verdict::Changes).map(|(_, text)| format!("{who}: {text}"))
            })
            .collect();
        let silent: Vec<String> = i.reviews.iter().filter(|(_, v)| v.is_none()).map(|(who, _)| who.clone()).collect();
        if !findings.is_empty() && i.round < self.env.cfg.limits.review_rounds {
            i.round += 1;
            i.step = Step::Writing;
            let writer = i.writer.clone();
            self.save_data(&root, &data)?;
            let body = format!(
                "The reviewers want changes. Fix what is right and explain what is not.\n\n{}",
                findings.join("\n\n")
            );
            let m =
                Message::new(&root.conversation_id, COORDINATOR, Kind::Implement, body).root(&root.id).to(&[&writer]);
            return self.ask_agents(&m, &[writer]);
        }
        self.save_data(&root, &data)?;
        let (state, outcome) = if !findings.is_empty() {
            (TaskState::Failed, "Stopped with open review findings.".to_owned())
        } else if !silent.is_empty() {
            (TaskState::Failed, format!("Not fully reviewed: no verdict from {}.", silent.join(", ")))
        } else {
            (TaskState::Completed, "Done and approved by all reviewers.".to_owned())
        };
        self.finish(&root, state, &format!("{outcome}\nBranch {}.\n{}", tree.branch, merge_hint(&tree)))
    }

    // ---- helpers -----------------------------------------------------------------------------

    /// Store a request and give each agent a turn. Not shown in the chat.
    fn ask_agents(&self, m: &Message, agents: &[String]) -> Result<()> {
        store::insert_message(self.c, m, None)?;
        agents.iter().try_for_each(|a| store::queue_turn(self.c, &m.id, a))
    }

    /// Store a message and show it in the chat.
    fn post(&self, m: &Message) -> Result<()> {
        store::insert_message(self.c, m, None)?;
        store::queue_post(self.c, &m.id, self.bot_for(&m.sender))
    }

    pub fn notice(&self, conversation: &str, root: Option<&str>, text: impl Into<String>) -> Result<()> {
        let mut m = Message::new(conversation, COORDINATOR, Kind::Notice, text);
        m.root_id = root.map(str::to_owned);
        self.post(&m)
    }

    fn bot_for<'b>(&'b self, sender: &'b str) -> &'b str {
        if self.env.cfg.agents.contains_key(sender) { sender } else { &self.env.cfg.telegram.receiver }
    }

    fn save_data(&self, root: &Task, data: &RootData) -> Result<()> {
        store::set_task_data(self.c, &root.id, &serde_json::to_value(data)?)
    }
}

fn root_data(root: &Task) -> Result<RootData> {
    serde_json::from_value(root.data.clone()).with_context(|| format!("task {} has unreadable data", root.id))
}

fn data_writer(data: &RootData) -> &str {
    data.implementation.as_ref().map_or("", |i| i.writer.as_str())
}

fn version_label(d: &Decision) -> String {
    format!("{} v{}", d.id, d.version)
}

fn merge_hint(tree: &Worktree) -> String {
    format!("Nothing was merged or pushed. To merge it yourself: git merge {}", tree.branch)
}

fn describe_ballot(b: &Ballot) -> String {
    let choice = match b.choice {
        Some(Choice::Approve) => "approve",
        Some(Choice::Object) => "object",
        Some(Choice::Abstain) => "abstain",
        None => "no vote",
    };
    if b.rationale.is_empty() { choice.into() } else { format!("{choice} – {}", b.rationale) }
}

fn list(names: &[String]) -> String {
    if names.is_empty() { "nobody".into() } else { names.join(", ") }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Lower-case names written as `@name`, as whole words.
fn at_names(text: &str) -> Vec<String> {
    let mut out = vec![];
    for (at, _) in text.match_indices('@') {
        let before = text[..at].chars().next_back();
        if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
            continue; // an e-mail address
        }
        let name: String = text[at + 1..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
        if !name.is_empty() {
            out.push(name.to_lowercase());
        }
    }
    out
}

#[cfg(test)]
#[path = "flow_tests.rs"]
mod tests;
