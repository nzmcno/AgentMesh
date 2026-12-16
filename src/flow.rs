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
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::actions::{self, Action, Choice, Reply};
use crate::config::Config;
use crate::council::{self, Ballot, Council, Next, Tally};
use crate::model::{
    Access, COORDINATOR, DecisionStatus, DeliveryState, Kind, Mode, OWNER, Room, TaskState, clip, count, list, new_id,
    now_ms, short,
};
use crate::prompt;
use crate::scheduler::{self, Cron};
use crate::store::{self, Claim, Conversation, Decision, Message, QueuedTurn, Task};
use crate::work::{Step, Work};
use crate::workspace;

mod report;
mod work;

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
    CancelTurns {
        root: String,
    },
    /// For one part of some work, or for the branch that all parts share.
    Git {
        root: String,
        part: Option<String>,
        job: Box<workspace::Job>,
    },
    Paused(bool),
}

/// What the owner asks for with a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Request {
    /// Whatever the mode of the conversation says.
    Talk,
    Debate,
    /// The first agent writes, the others review.
    Implement,
    /// The agents share the work out.
    Work,
}

/// Where a turn takes place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seat<'m> {
    /// The main agent, in the project folder.
    Main,
    /// The helper that does this part, in the part's own folder.
    Helper(&'m str),
    /// Looks at the part in its folder.
    Reviewer(&'m str),
}

fn seat(m: &Message) -> Seat<'_> {
    match (m.subject.as_deref().and_then(|s| s.strip_prefix("part ")), m.kind) {
        (Some(part), Kind::Implement | Kind::Answer) => Seat::Helper(part),
        (Some(part), Kind::ReviewRequest) => Seat::Reviewer(part),
        _ => Seat::Main,
    }
}

/// An owner message as received from Telegram, or from `team say`.
#[derive(Debug, Clone)]
pub struct Inbound {
    pub chat_id: i64,
    pub topic_id: Option<i32>,
    /// Negative for messages that did not come from Telegram.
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

    pub fn trigger(&self) -> &Message {
        &self.messages[self.messages.len() - 1].1
    }

    /// The agent, and for a helper or a reviewer the part it is busy with.
    pub fn label(&self) -> String {
        match seat(self.trigger()) {
            Seat::Main => self.agent.clone(),
            Seat::Helper(part) => format!("{} (part {part})", self.agent),
            Seat::Reviewer(part) => format!("{} (review of part {part})", self.agent),
        }
    }
}

/// Whether the turn this message starts belongs to a helper or a reviewer, not
/// to a main agent.
pub fn is_aside(m: &Message) -> bool {
    !matches!(seat(m), Seat::Main)
}

/// What can go into one turn with `first`: questions and answers that piled up
/// for a busy agent, if they belong to the same session.
pub fn batch(queue: &[(QueuedTurn, PathBuf)], first: &QueuedTurn, folder: &Path) -> Vec<QueuedTurn> {
    let together = |t: &QueuedTurn, its: &Path| {
        t.agent == first.agent
            && t.message.root_id == first.message.root_id
            && its == folder
            && t.message.kind.can_batch()
            && first.message.kind.can_batch()
    };
    let batch = queue.iter().filter(|(t, its)| t.delivery_id == first.delivery_id || together(t, its));
    batch.map(|(t, _)| t.clone()).collect()
}

pub enum Prepared {
    Run(Box<Job>),
    /// Nothing to run any more.
    Gone,
    /// The config does not allow this turn any more.
    Refused(&'static str),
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
    work: Option<Work>,
    /// The plain version of a report, in case its author fails.
    report: Option<String>,
}

pub struct Flow<'a> {
    c: &'a Connection,
    env: &'a Env,
    pub effects: Vec<Effect>,
}

/// How often a turn that only reads may be started again after a restart.
const MAX_REPEATS: i64 = 2;

const HELP: &str = "\
Talk to one agent (@codex …), several, or @all. A message without a name goes to the agent you spoke to last, or is \
added as an instruction to the task that is running.

/mode direct | parallel | auto | council
/debate <question> – proposals, critique and a vote
/work [@agents] <goal> – the agents share it out, their helpers build it on a separate branch
/implement @writer [@reviewer …] <task> – one agent builds it, the others review
/report – what happened since the last report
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

    /// Handle what `team say` left, as if it had been written in the group.
    pub fn read_inbox(&mut self, live: &str) -> Result<()> {
        for (id, topic_id, text) in store::take_inbox(self.c)? {
            let m = Inbound {
                chat_id: self.env.cfg.telegram.chat_id,
                topic_id,
                message_id: -i32::try_from(id).context("too many messages from the command line")?,
                reply_to: None,
                forwarded: false,
                text,
            };
            self.owner_message(&m, live)?;
        }
        Ok(())
    }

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
        if m.message_id < 0 {
            // Nothing starts from the computer without showing up in the chat.
            self.show(&msg, Room::Main)?;
        }
        if !m.forwarded && msg.body.starts_with('/') {
            return self.command(conv, &msg, replied.as_ref(), live);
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
        if targets.is_empty()
            && let Some(root) = replied.and_then(|r| r.root_id.as_deref())
            && let Some(root) = self.running(root)?.filter(|r| r.mode == Mode::Implement)
        {
            return self.add_constraint(&root, msg);
        }
        if targets.is_empty() {
            targets.extend(replied.map(|r| r.sender.clone()).filter(|s| self.env.cfg.agents.contains_key(s)));
        }
        if targets.is_empty() {
            // Work can take hours. Meanwhile the owner talks to the main agents;
            // what is meant for the work is a reply to one of its messages.
            let talk = |r: &Task| r.mode != Mode::Implement;
            if let Some(root) = store::running_roots(self.c, Some(&conv.id))?.into_iter().find(talk) {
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
        self.start(conv, msg, &msg.body, targets, Request::Talk)
    }

    fn add_constraint(&self, root: &Task, msg: &Message) -> Result<()> {
        let mut data = root_data(root)?;
        data.constraints.push(msg.body.clone());
        self.save_data(root, &data)?;
        store::attach_to_root(self.c, &msg.id, &root.id)?;
        let text = "Added to the running task. Agents see it from their next turn on; /stop ends the task.";
        self.notice(&root.conversation_id, Some(&root.id), text)
    }

    /// Create a root task and its first turns. `goal` is what to do, without
    /// the command and the names in front of it.
    fn start(
        &mut self,
        mut conv: Conversation,
        msg: &Message,
        goal: &str,
        mut agents: Vec<String>,
        request: Request,
    ) -> Result<()> {
        let writer = agents.first().cloned().filter(|_| request == Request::Implement);
        let missing: Vec<String> = agents.iter().filter(|a| !self.env.available.contains(a)).cloned().collect();
        if !missing.is_empty() {
            self.notice(
                &conv.id,
                None,
                format!("Not available on this host: {}. See `team doctor`.", missing.join(", ")),
            )?;
            agents.retain(|a| !missing.contains(a));
        }
        // A reviewer must not become the writer because the writer is missing.
        if agents.is_empty() || writer.is_some_and(|w| missing.contains(&w)) {
            return Ok(());
        }
        if store::queued_turns(self.c)? + agents.len() > self.env.cfg.service.queue_capacity {
            return self.notice(&conv.id, None, "The queue is full. Try again later or use /stop.");
        }

        let limits = &self.env.cfg.limits;
        let mode = match request {
            Request::Debate => Mode::Council,
            Request::Implement | Request::Work => Mode::Implement,
            Request::Talk if conv.mode == Mode::Council && agents.len() < 2 => Mode::Direct,
            Request::Talk => conv.mode,
        };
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
            Mode::Implement => match self.new_work(&conv, &agents, goal, request) {
                Ok(work) => data.work = Some(work),
                Err(problem) => return self.notice(&conv.id, None, problem),
            },
            Mode::Direct | Mode::Parallel | Mode::Auto => {}
        }

        let (max_turns, max_minutes) = match mode {
            Mode::Implement => (limits.work_turns, limits.work_minutes),
            _ => (limits.max_turns, limits.max_minutes),
        };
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
            description: goal.into(),
            max_turns,
            turns_used: 0,
            deadline_ms: now_ms() + max_minutes * 60_000,
            data: serde_json::to_value(&data)?,
        };
        store::insert_task(self.c, &root)?;
        store::attach_to_root(self.c, &msg.id, &root.id)?;
        // Who answers when the owner asks how the work is going.
        conv.last_agents = data.work.as_ref().map_or_else(|| agents.clone(), |w| vec![w.lead.clone()]);
        store::save_conversation(self.c, &conv)?;

        match mode {
            Mode::Council => {
                let request = Message::new(&conv.id, OWNER, Kind::ProposalRequest, goal).root(&root.id).to(&agents);
                self.ask_agents(&request, &agents)
            }
            Mode::Implement => self.begin_work(&root, &mut data),
            _ => agents.iter().try_for_each(|a| store::queue_turn(self.c, &msg.id, a)),
        }
    }

    // ---- commands -------------------------------------------------------------

    fn command(&mut self, mut conv: Conversation, msg: &Message, replied: Option<&Message>, live: &str) -> Result<()> {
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
            command @ ("debate" | "implement" | "work") => {
                let request = match command {
                    "debate" => Request::Debate,
                    "implement" => Request::Implement,
                    _ => Request::Work,
                };
                let mut agents = self.mentioned(rest);
                if agents.is_empty() && request != Request::Implement {
                    agents = self.env.available.clone();
                }
                // As a reply to a message, the command is about that message.
                let goal = match (without_names(rest), replied) {
                    ("", Some(m)) => m.body.clone(),
                    (goal, Some(m)) => {
                        format!("{goal}\n\nThis is about the following message of {}:\n{}", m.sender, m.body)
                    }
                    (goal, None) => goal.into(),
                };
                let everyone = rest.contains("@all") && request == Request::Implement;
                if goal.is_empty() || agents.is_empty() || everyone {
                    let usage = "Use /debate <question>, /work <goal>, or /implement @writer [@reviewer …] <task>.";
                    return self.notice(&conv.id, None, usage);
                }
                return self.start(conv, msg, &goal, agents, request);
            }
            "report" => self.report_now()?,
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
            if let Some(work) = root_data(r)?.work {
                text.push_str(&format!("\n{}", work.board()));
            }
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
    fn run_schedules(&mut self, now: i64) -> Result<()> {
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
            self.start(conv, &msg, &s.prompt, targets, Request::Talk)?;
            let root = store::message(self.c, &msg.id)?.and_then(|m| m.root_id);
            store::advance_schedule(self.c, s.id, next, root.as_deref())?;
        }
        Ok(())
    }

    // ---- starting a turn --------------------------------------------------------

    /// Turns that could start now, oldest first, with the folder of each.
    pub fn queue(&self) -> Result<Vec<(QueuedTurn, PathBuf)>> {
        let mut roots: HashMap<String, Task> = HashMap::new();
        let mut out = vec![];
        for turn in store::startable_turns(self.c)? {
            let Some(root) = &turn.message.root_id else { continue };
            if !roots.contains_key(root) {
                let Some(task) = store::task(self.c, root)? else { continue };
                roots.insert(root.clone(), task);
            }
            match self.workspace(&roots[root], &turn.message) {
                Ok(folder) => out.push((turn, folder)),
                // The others go on; this one ends with its time limit.
                Err(e) => tracing::error!(error = format!("{e:#}"), "a turn cannot start"),
            }
        }
        Ok(out)
    }

    /// Take the turn out of the root's budget and build its prompt.
    pub fn prepare(&self, turns: &[QueuedTurn]) -> Result<Prepared> {
        let Some(info) = TurnInfo::from_queue(turns) else { return Ok(Prepared::Gone) };
        if !self.env.available.contains(&info.agent) {
            return Ok(Prepared::Refused("is no longer available"));
        }
        let ids: Vec<i64> = turns.iter().map(|t| t.delivery_id).collect();
        match store::claim_turn(self.c, &info.root_id, &ids)? {
            Claim::Claimed => {}
            Claim::Gone => return Ok(Prepared::Gone),
            Claim::OutOfBudget(why) => return Ok(Prepared::OutOfBudget(why)),
        }
        let root = store::task(self.c, &info.root_id)?.context("claimed a turn of a missing task")?;
        let conv = store::conversation(self.c, &info.conversation)?.context("missing conversation")?;
        let workspace = self.workspace(&root, info.trigger())?;
        let messages: Vec<Message> = info.messages.iter().map(|(_, m)| m.clone()).collect();
        let kind = info.trigger().kind;
        let data = root_data(&root)?;
        let part = match seat(info.trigger()) {
            Seat::Helper(id) => data.work.as_ref().and_then(|w| Some((w, w.part(id)?))),
            _ => None,
        };
        let write = part.is_some_and(|(_, p)| p.write);
        if write && !self.can_write(&root.project, &info.agent) {
            return Ok(Prepared::Refused("may no longer change files"));
        }

        let session = store::session(self.c, &conv.id, &info.agent, &workspace.to_string_lossy())?;
        let (session, seen) = match session {
            Some((id, seen)) => (Some(id), seen.max(conv.context_from)),
            None => (None, conv.context_from),
        };
        // During a council each agent works from the material it is given. The
        // chat would show it the others' proposals early, and who wrote them.
        // Planning gets what the others said as part of the request.
        let closed = matches!(
            kind,
            Kind::ProposalRequest
                | Kind::CritiqueRequest
                | Kind::VoteRequest
                | Kind::SplitRequest
                | Kind::PlanRequest
                | Kind::ReportRequest
        );
        let shareable = |m: &Message| {
            let this_task = m.root_id.as_deref() == Some(root.id.as_str());
            let is_the_request = this_task && m.kind == Kind::User && m.body.ends_with(&root.description);
            !is_the_request && !(closed && this_task) && !messages.iter().any(|b| b.id == m.id)
        };
        let (mut context, mut earlier) = (vec![], vec![]);
        if let Some((_, part)) = part {
            // A helper knows its part and nothing of the chat.
            earlier = store::messages_about(self.c, &root.id, &part.subject(), 24)?;
            earlier.retain(&shareable);
        } else {
            context = store::recent_messages(self.c, &conv.id, seen, 12)?;
            context.retain(|m| shareable(m) && (m.sender != info.agent || session.is_none()));
            if session.is_some() {
                earlier = store::recent_messages(self.c, &conv.id, conv.context_from, 24)?;
                earlier.retain(|m| m.seq <= seen && shareable(m));
            }
        }

        let peers = self.roster(&root.project, self.env.available.iter().filter(|a| **a != info.agent));
        let notes = store::notes(self.c, &root.project, 10)?;
        let helper = part.map(|(work, part)| prompt::Helper {
            write: part.write,
            for_owner: work.is_single() || part.id == crate::work::FINAL,
        });
        let board = if helper.is_some() || closed { String::new() } else { self.board(&conv.id)? };
        let for_owner = self.any_for_owner(&messages)?;
        Ok(Prepared::Run(Box::new(Job {
            access: if write { Access::Write } else { Access::ReadOnly },
            session,
            prompt: prompt::turn(&prompt::TurnPrompt {
                root: &root,
                messages: &messages,
                context: &context,
                notes: &notes,
                constraints: &data.constraints,
                board: &board,
                helper,
                for_owner,
            }),
            preamble: match helper {
                Some(_) => prompt::helper_preamble(&info.agent, &peers, &earlier),
                None => prompt::preamble(&info.agent, &peers, &earlier),
            },
            workspace,
            seen: store::last_seq(self.c)?,
        })))
    }

    /// Folder the turn of this message runs in.
    fn workspace(&self, root: &Task, m: &Message) -> Result<PathBuf> {
        if let Seat::Helper(id) | Seat::Reviewer(id) = seat(m) {
            let work = root_data(root)?.work.context("a part without work")?;
            let tree = work.part(id).and_then(|p| p.tree.clone());
            return Ok(tree.with_context(|| format!("part {id} has no folder"))?.path);
        }
        let project = self.env.cfg.projects.get(&root.project);
        Ok(project.with_context(|| format!("project {} is no longer configured", root.project))?.path.clone())
    }

    /// The agents as the others should know them.
    fn roster<'n>(&self, project: &str, names: impl Iterator<Item = &'n String>) -> Vec<String> {
        let describe = |name: &String| {
            let about = self.env.cfg.agents.get(name).map_or("", |a| a.about.trim());
            let mut facts = vec![];
            if !about.is_empty() {
                facts.push(about);
            }
            if !self.can_write(project, name) {
                facts.push("cannot change files");
            }
            if facts.is_empty() { name.clone() } else { format!("{name} ({})", facts.join("; ")) }
        };
        names.map(describe).collect()
    }

    fn can_write(&self, project: &str, agent: &str) -> bool {
        let cfg = &self.env.cfg;
        cfg.projects.get(project).is_some_and(|p| p.writable) && cfg.agents.get(agent).is_some_and(|a| a.can_write)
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
            self.aside(&root.conversation_id, Some(&root.id), text)?;
        }
        for action in &reply.actions {
            if let Action::Remember { note } = action {
                store::remember(self.c, &root.project, &t.agent, &clip(note, 1_000), &t.trigger().id)?;
            }
        }
        match (seat(t.trigger()), t.trigger().kind) {
            (Seat::Helper(part), _) => self.helper_turn(&root, part, t, reply),
            (Seat::Reviewer(part), _) => self.review_turn(&root, part, t, Some(reply)),
            (_, Kind::ProposalRequest | Kind::CritiqueRequest) => self.council_turn(&root, t, Some(reply)),
            (_, Kind::VoteRequest) => self.vote_turn(&root, t, Some(reply)),
            (_, Kind::SplitRequest) => self.split_turn(&root, t, Some(&reply)),
            (_, Kind::PlanRequest) => self.plan_turn(&root, t, Some(reply)),
            (_, Kind::ReportRequest) => self.report_turn(&root, t, Some(&reply)),
            _ => self.peer_turn(root, t, reply),
        }
    }

    /// `state` records how it ended: failed, cancelled or interrupted.
    pub fn turn_failed(&mut self, t: &TurnInfo, reason: &str, state: DeliveryState) -> Result<()> {
        for (id, _) in &t.messages {
            store::set_delivery(self.c, *id, state, Some(reason))?;
        }
        let Some(root) = self.running(&t.root_id)? else { return Ok(()) };
        let mut text = format!("{} {reason}", t.label());
        if state == DeliveryState::Interrupted && !matches!(seat(t.trigger()), Seat::Helper(_)) {
            text.push_str(". The turn is not repeated, because it may have had effects.");
        }
        self.notice(&root.conversation_id, Some(&root.id), text)?;
        match (seat(t.trigger()), t.trigger().kind) {
            (Seat::Helper(part), _) => self.helper_failed(&root, part, t, reason, state),
            (Seat::Reviewer(part), _) => self.review_turn(&root, part, t, None),
            (_, Kind::ProposalRequest | Kind::CritiqueRequest) => self.council_turn(&root, t, None),
            (_, Kind::VoteRequest) => self.vote_turn(&root, t, None),
            (_, Kind::SplitRequest) => self.split_turn(&root, t, None),
            (_, Kind::PlanRequest) => self.plan_turn(&root, t, None),
            (_, Kind::ReportRequest) => self.report_turn(&root, t, None),
            _ => {
                // Whoever asked must not wait for an answer that never comes.
                for (_, question) in t.messages.iter().filter(|(_, m)| self.is_agent_question(m)) {
                    self.finish_delegation(question, TaskState::Failed, reason)?;
                    let text = format!("{} did not answer: it {reason}", t.agent);
                    let answer = answer_to(question, COORDINATOR, text);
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
        let RootData { work, report, .. } = root_data(&root)?;
        if let Some(plain) = report {
            return self.close_report(&root, COORDINATOR, &plain);
        }
        let state = work.as_ref().map(|w| format!("\n{}", w.board())).unwrap_or_default();
        let branch =
            work.and_then(|w| w.tree).map(|t| format!("\nWork so far: branch {}.", t.branch)).unwrap_or_default();
        let place = if self.env.cfg.telegram.inner.is_some() { "in the inner room" } else { "above" };
        let text = format!(
            "Stopped: {why} reached after {} of {} turns. What was found so far is {place}; your call how to go on.\
             {state}{branch}",
            root.turns_used, root.max_turns
        );
        self.finish(&root, TaskState::Failed, &text)
    }

    /// What depends on the clock rather than on a message. Cheap if there is
    /// nothing to do.
    pub fn tick(&mut self, now: i64) -> Result<()> {
        self.expire_tasks()?;
        self.run_schedules(now)?;
        if store::setting(self.c, "paused")?.as_deref() != Some("1") {
            self.run_reports(now)?;
        }
        self.advance_waiting()
    }

    /// End tasks whose time is up, also if no turn is waiting.
    fn expire_tasks(&mut self) -> Result<()> {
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
        // An agent has one turn at a time in a session, so what it was busy with
        // there was one turn.
        let mut lost: Vec<Vec<QueuedTurn>> = vec![];
        for turn in store::mark_interrupted(self.c)? {
            let key = |t: &QueuedTurn| (t.agent.clone(), t.message.root_id.clone(), t.message.subject.clone());
            let same = |t: &QueuedTurn| key(t) == key(&turn) && seat(&t.message) == seat(&turn.message);
            match lost.iter_mut().find(|l| same(&l[0])) {
                Some(l) => l.push(turn),
                None => lost.push(vec![turn]),
            }
        }
        // Helpers first: they look at their folder before they read an answer.
        lost.sort_by_key(|l| !matches!(seat(&l[0].message), Seat::Helper(_)));
        for turns in lost {
            // These only read, and the work cannot go on without them.
            let kind = turns[0].message.kind;
            let harmless = matches!(kind, Kind::SplitRequest | Kind::PlanRequest | Kind::ReviewRequest);
            if harmless && turns[0].attempts < MAX_REPEATS {
                store::requeue(self.c, turns[0].delivery_id, 0, "interrupted by a restart")?;
            } else if let Some(info) = TurnInfo::from_queue(&turns) {
                self.turn_failed(&info, "was interrupted by a restart", DeliveryState::Interrupted)?;
            }
        }
        for root in store::running_roots(self.c, None)? {
            let data = root_data(&root)?;
            if !self.env.cfg.projects.contains_key(&root.project) {
                self.finish(&root, TaskState::Failed, "Stopped: the project is no longer configured.")?;
                continue;
            }
            if data.work.is_some() && !self.env.cfg.projects[&root.project].writable {
                self.finish(&root, TaskState::Failed, "Stopped: the project is read-only now.")?;
                continue;
            }
            match data.work {
                Some(_) => self.resume_work(&root)?,
                None if root.mode == Mode::Implement => {
                    let text = "Stopped: this was started by an older version. Please send it again.";
                    self.finish(&root, TaskState::Failed, text)?;
                }
                None => self.close_if_done(&root)?,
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
            // An agent that waited for an answer which never came has nothing
            // better to say than what it said before.
            for said in store::unseen_last_words(self.c, &root.id)? {
                if !store::move_post(self.c, &said.id, Room::Main)? {
                    let again = Message::new(&root.conversation_id, &said.sender, Kind::Answer, &said.body);
                    self.post(&again.root(&root.id).to(&[OWNER]), Room::Main)?;
                }
            }
            store::finish_root(self.c, &root.id, TaskState::Completed, "")?;
        }
        Ok(())
    }

    // ---- free conversation ------------------------------------------------------------

    fn peer_turn(&mut self, root: Task, t: &TurnInfo, reply: Reply) -> Result<()> {
        let questions: Vec<&Message> =
            t.messages.iter().map(|(_, m)| m).filter(|m| self.is_agent_question(m)).collect();
        let messages: Vec<Message> = t.messages.iter().map(|(_, m)| m.clone()).collect();
        let for_owner = self.any_for_owner(&messages)?;
        let text = match (reply.text.is_empty(), reply.actions.is_empty()) {
            (false, _) => reply.text.clone(),
            (true, true) => "(no reply)".into(),
            (true, false) if !questions.is_empty() => "(no further comment)".into(),
            (true, false) => String::new(),
        };
        // One copy per question, so every asker gets an answer; posted once.
        for (i, question) in questions.iter().enumerate() {
            self.finish_delegation(question, TaskState::Completed, &text)?;
            let answer = answer_to(question, &t.agent, &text);
            self.deliver(&root, &answer, std::slice::from_ref(&question.sender))?;
            if i == 0 && !for_owner {
                self.show(&answer, Room::Inner)?;
            }
        }
        // Stored before the questions that go with it, so that it is shown first.
        let mut shown = None;
        if (questions.is_empty() || for_owner) && !text.is_empty() {
            let to: &[&str] = if for_owner { &[OWNER] } else { &[] };
            let answer = Message::new(&root.conversation_id, &t.agent, Kind::Answer, &text)
                .root(&root.id)
                .parent(t.trigger())
                .to(to);
            let first = if reply.actions.is_empty() && for_owner { Room::Main } else { Room::Inner };
            self.post(&answer, first)?;
            shown = Some(answer.id);
        }
        let mut more_to_come = false;
        for action in reply.actions {
            more_to_come |= self.peer_action(&root, t, action)?;
        }
        // While it waits for others, its text is no answer yet.
        if let Some(id) = shown.filter(|_| for_owner && !more_to_come) {
            store::move_post(self.c, &id, Room::Main)?;
        }
        self.close_if_done(&root)
    }

    /// Whether the owner waits for the reply to one of these messages.
    fn any_for_owner(&self, messages: &[Message]) -> Result<bool> {
        for m in messages {
            if self.owner_waits(m)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the owner is the one who waits for the reply to `m`. An agent
    /// that was only asked by another agent can have questions of its own, and
    /// the answers to those are not meant for the owner either.
    fn owner_waits(&self, m: &Message) -> Result<bool> {
        let parent = |m: &Message| match &m.parent_id {
            Some(id) => store::message(self.c, id),
            None => Ok(None),
        };
        let mut m = m.clone();
        // From an answer to its question, and from there to what caused it.
        while m.kind == Kind::Answer {
            let Some(question) = parent(&m)? else { return Ok(true) };
            let Some(cause) = parent(&question)? else { return Ok(true) };
            m = cause;
        }
        Ok(!self.is_agent_question(&m))
    }

    /// Returns whether an answer will come back to the agent.
    fn peer_action(&mut self, root: &Task, t: &TurnInfo, action: Action) -> Result<bool> {
        if matches!(action, Action::Remember { .. }) {
            return Ok(false);
        }
        let refuse = |why: &str| self.refuse(root, &t.agent, why);
        if !root.mode.allows_peers() {
            return refuse(&format!("agents do not contact each other in {} mode.", root.mode));
        }
        let others: Vec<String> = self.env.available.iter().filter(|a| **a != t.agent).cloned().collect();
        match action {
            Action::SendMessage { .. } | Action::Broadcast { .. } => self.question(root, t, action),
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
                let sent = self.deliver_once(root, &m, &[to])?;
                if !sent {
                    store::finish_task(self.c, &child.id, TaskState::Cancelled, "not delivered")?;
                }
                Ok(sent)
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
                self.open_vote(decision, t.trigger().generation)?;
                Ok(true)
            }
            _ => refuse("that action does not belong here."),
        }
    }

    fn refuse(&self, root: &Task, agent: &str, why: &str) -> Result<bool> {
        self.aside(&root.conversation_id, Some(&root.id), format!("Not done for {agent}: {why}"))?;
        Ok(false)
    }

    /// Ask other main agents. The answers come back to whoever asked: the main
    /// agent, or the helper of a part.
    fn question(&self, root: &Task, t: &TurnInfo, action: Action) -> Result<bool> {
        let others: Vec<String> = self.env.available.iter().filter(|a| **a != t.agent).cloned().collect();
        let (to, text) = match action {
            Action::SendMessage { to, text } => {
                let mut to: Vec<String> = to.iter().map(|n| n.trim_start_matches('@').to_lowercase()).collect();
                to.sort();
                to.dedup();
                (to, text)
            }
            Action::Broadcast { text } => (others.clone(), text),
            _ => return Ok(false),
        };
        if to.is_empty() || to.iter().any(|n| !others.contains(n)) {
            return self.refuse(root, &t.agent, &format!("cannot send a message to {}.", list(&to)));
        }
        let helper = matches!(seat(t.trigger()), Seat::Helper(_));
        let m = Message::new(&root.conversation_id, &t.agent, Kind::Question, text)
            .root(&root.id)
            .parent(t.trigger())
            .about(t.trigger().subject.clone().filter(|_| helper))
            .to(&to);
        self.deliver_once(root, &m, &to)
    }

    /// Like `deliver`, but the same text to the same agents is sent only once
    /// per task. Also shows the message in the chat.
    fn deliver_once(&self, root: &Task, m: &Message, to: &[String]) -> Result<bool> {
        let words = m.body.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        let key = hex(&Sha256::digest(format!("{}\n{}\n{}\n{words}", root.id, m.sender, to.join(","))));
        if m.generation > self.env.cfg.limits.max_generation {
            self.aside(&root.conversation_id, Some(&root.id), self.too_deep(m))?;
            return Ok(false);
        }
        if !store::insert_message(self.c, m, Some(&key))? {
            let text = format!("Dropped a repeated message from {}.", m.sender);
            self.aside(&root.conversation_id, Some(&root.id), text)?;
            return Ok(false);
        }
        to.iter().try_for_each(|a| store::queue_turn(self.c, &m.id, a))?;
        self.show(m, Room::Inner)?;
        Ok(true)
    }

    /// Store a message and give each recipient a turn, unless the chain of
    /// messages has become too long.
    fn deliver(&self, root: &Task, m: &Message, to: &[String]) -> Result<()> {
        store::insert_message(self.c, m, None)?;
        // A helper cannot finish its part without the answer. Whoever gave the
        // part up must not go on in a folder that belongs to another one now.
        let helper_waits = match seat(m) {
            Seat::Helper(id) => {
                let work = root_data(root)?.work;
                let part = work.as_ref().and_then(|w| w.part(id)).filter(|p| p.step == Step::Working);
                if !part.is_some_and(|p| to.contains(&p.agent)) {
                    return Ok(());
                }
                true
            }
            _ => false,
        };
        if m.generation > self.env.cfg.limits.max_generation && !helper_waits {
            return self.aside(&root.conversation_id, Some(&root.id), self.too_deep(m));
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
                self.post(&Message::new(&root.conversation_id, &t.agent, kind, text).root(&root.id), Room::Inner)?;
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
        self.aside(&root.conversation_id, Some(&root.id), format!("Round {}: critique.", council.round))?;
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
        self.aside(&d.conversation_id, Some(&d.root_id), format!("Vote. {body}"))?;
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
            let vote = Message::new(&root.conversation_id, &t.agent, Kind::Vote, text.trim_end()).root(&root.id);
            self.post(&vote, Room::Inner)?;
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
            text.push_str(&format!("\n\nThe proposal:\n{}", d.proposal));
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

    // ---- helpers -----------------------------------------------------------------------------

    /// Store a request and give each agent a turn. Not shown in the chat.
    fn ask_agents(&self, m: &Message, agents: &[String]) -> Result<()> {
        store::insert_message(self.c, m, None)?;
        agents.iter().try_for_each(|a| store::queue_turn(self.c, &m.id, a))
    }

    /// Store a message and show it.
    fn post(&self, m: &Message, room: Room) -> Result<()> {
        store::insert_message(self.c, m, None)?;
        self.show(m, room)
    }

    /// Show a stored message, through the bot of its sender.
    fn show(&self, m: &Message, room: Room) -> Result<()> {
        let room = if self.env.cfg.telegram.inner.is_some() { room } else { Room::Main };
        store::queue_post(self.c, &m.id, self.bot_for(&m.sender), room)
    }

    /// Tell the owner something.
    pub fn notice(&self, conversation: &str, root: Option<&str>, text: impl Into<String>) -> Result<()> {
        self.remark(conversation, root, text, Room::Main)
    }

    /// Mention something that only matters to those who follow the agents.
    pub fn aside(&self, conversation: &str, root: Option<&str>, text: impl Into<String>) -> Result<()> {
        self.remark(conversation, root, text, Room::Inner)
    }

    fn remark(&self, conversation: &str, root: Option<&str>, text: impl Into<String>, room: Room) -> Result<()> {
        let mut m = Message::new(conversation, COORDINATOR, Kind::Notice, text);
        m.root_id = root.map(str::to_owned);
        self.post(&m, room)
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

fn version_label(d: &Decision) -> String {
    format!("{} v{}", d.id, d.version)
}

/// The answer goes to whoever asked; for a helper that is marked with its part.
fn answer_to(question: &Message, sender: &str, text: impl Into<String>) -> Message {
    let mut answer = Message::new(&question.conversation_id, sender, Kind::Answer, text)
        .parent(question)
        .to(&[&question.sender])
        .about(question.subject.clone().filter(|_| question.kind == Kind::Question));
    answer.root_id = question.root_id.clone();
    answer
}

/// The text after a command, without the names in front.
fn without_names(text: &str) -> &str {
    let mut rest = text.trim_start();
    while rest.starts_with('@') {
        rest = rest.split_once(char::is_whitespace).map_or("", |(_, tail)| tail.trim_start());
    }
    rest.trim_end()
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
#[cfg(test)]
mod work_tests;
