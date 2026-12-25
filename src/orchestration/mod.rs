//! Moves jobs forward. Every function here runs inside one database
//! transaction and never waits; what has to happen outside is written down as
//! an action, a task or a post, or returned as an [`Effect`].

pub mod actions;
mod advance;
mod calls;
pub mod coordinator;
mod gates;
mod owner;
pub mod prompts;
mod quality;
#[cfg(test)]
mod tests;
mod turns;
mod views;

pub use turns::{Prepared, Shown, Start};

use anyhow::Result;
use rusqlite::Connection;
use std::sync::Arc;

use self::actions::Action;
use crate::agents::health::Health;
use crate::config::{Config, Project};
use crate::domain::{
    Access, ActionId, ActionState, Agent, Gate, GateState, JobId, JobState, Role, TaskId, TaskState, clip, new_id,
};
use crate::policy;
use crate::skills::Shelf;
use crate::storage::jobs::{self, Job, Topic};
use crate::storage::outbox::{self, Button, Kind, NewPost, To};
use crate::storage::records;
use crate::storage::tasks::{self, NewMessage, Origin, Task};

static NO_SKILLS: Shelf = Shelf::empty();

/// Text of one agent shown in a topic. The whole text stays in the database.
const SHOWN: usize = 3_500;

pub struct Env {
    pub cfg: Arc<Config>,
    pub health: Health,
    pub bot_id: i64,
    pub bot_username: String,
}

/// A text message of a verified owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inbound {
    pub update_id: i64,
    /// Who wrote it in Telegram. `None` if it was written on this computer,
    /// where the agents run under the same account, so it can approve nothing.
    pub user_id: Option<u64>,
    pub chat_id: i64,
    /// `None` is General.
    pub thread_id: Option<i32>,
    pub message_id: i32,
    /// Somebody else's words: never a command and never a new job.
    pub forwarded: bool,
    /// Name of the topic as our bot created it, if the message still says so.
    pub topic_name: Option<String>,
    /// The agent whose words this replies to, and these words.
    pub reply_to: Option<(Agent, String)>,
    pub text: String,
}

/// A tap on one of our buttons, by a verified owner in an allowed group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Press {
    pub update_id: i64,
    pub query_id: String,
    pub user_id: u64,
    pub chat_id: i64,
    pub message_id: i32,
    pub data: String,
}

/// Telegram calls that may be lost without harm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Direct {
    Typing {
        chat_id: i64,
        thread_id: Option<i32>,
    },
    AnswerPress {
        query_id: String,
        text: String,
    },
    /// Replace a question, which removes its buttons.
    Settle {
        chat_id: i64,
        message_id: i32,
        text: String,
    },
}

/// What the coordinator has to do after the transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Stop everything that runs for this job.
    Stop(JobId),
    /// Stop the turn of this task, whose result is not wanted any more.
    StopTurn(TaskId),
    /// Its idle agent processes are not needed any more.
    Close(JobId),
    /// An agent may, or may not, do what it asked for.
    Permission {
        id: String,
        allow: bool,
    },
    Direct(Direct),
}

pub struct Engine<'a> {
    c: &'a Connection,
    env: &'a Env,
    /// What runs right now, for people.
    live: &'a str,
    skills: &'a Shelf,
    pub effects: Vec<Effect>,
}

impl<'a> Engine<'a> {
    pub fn new(c: &'a Connection, env: &'a Env, live: &'a str) -> Self {
        Self { c, env, live, skills: &NO_SKILLS, effects: vec![] }
    }

    /// Needed wherever a turn is prepared or an agent asks for a skill.
    pub fn with_skills(mut self, skills: &'a Shelf) -> Self {
        self.skills = skills;
        self
    }

    fn cfg(&self) -> &'a Config {
        &self.env.cfg
    }

    /// The project of a job, if it has one and it is still configured.
    fn project(&self, job: &Job) -> Option<&'a Project> {
        self.cfg().projects.get(job.project.as_ref()?)
    }

    // ---- telling people -------------------------------------------------------

    fn post(&self, job: Option<&Job>, chat_id: i64, to: To, text: &str, buttons: &[Button]) -> Result<()> {
        let key = new_id();
        self.post_as(&key, job, chat_id, to, text, buttons)
    }

    fn post_as(
        &self,
        key: &str,
        job: Option<&Job>,
        chat_id: i64,
        to: To,
        text: &str,
        buttons: &[Button],
    ) -> Result<()> {
        let job = job.map(|j| j.id);
        let post = NewPost { key, job, kind: Kind::Message, chat_id, to, body: text, buttons, silent: false };
        outbox::add(self.c, &post)
    }

    /// A message of the runtime in the topic of the job, or in General as long
    /// as there is none.
    fn say(&self, job: &Job, text: &str) -> Result<()> {
        if job.thread_id.is_none() || job.topic == Topic::Lost {
            return self.post(None, job.chat_id, To::General, &format!("⚙️ {}: {text}", job.id), &[]);
        }
        self.post(Some(job), job.chat_id, To::Job, &format!("⚙️ {text}"), &[])
    }

    /// Something happened that must not. The job stops here and can go on later.
    pub fn broken(&mut self, job: JobId, task: Option<TaskId>, action: Option<ActionId>, why: &str) -> Result<()> {
        let mut job = jobs::load(self.c, job)?;
        let why = format!("an internal error, see the log of the service: {}", clip(why, 300));
        if let Some(task) = task {
            // What a writer left behind is looked at before anybody goes on.
            let is_writer = tasks::load(self.c, task)?.access == Access::Write && !job.state.is_final();
            let state = if is_writer { TaskState::Waiting } else { TaskState::Failed };
            tasks::set_state(self.c, task, state, Some(&why))?;
        }
        if let Some(action) = action {
            records::action_ended(self.c, action, false, &why)?;
        }
        self.block(&mut job, &why)?;
        self.settle_cancel(&mut job)
    }

    /// Do something for one job. If that fails, nothing of it stays and this job
    /// stops, so that the others go on.
    fn apart<T>(
        &mut self,
        job: JobId,
        action: Option<ActionId>,
        work: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<Option<T>> {
        match self.attempt(work)? {
            Ok(value) => Ok(Some(value)),
            Err(e) => {
                tracing::error!(%job, error = format!("{e:#}"), "a job has to stop because of an internal error");
                self.broken(job, None, action, &format!("{e:#}"))?;
                Ok(None)
            }
        }
    }

    /// The inner error is that of `work`, of which nothing stays then.
    fn attempt<T>(&mut self, work: impl FnOnce(&mut Self) -> Result<T>) -> Result<Result<T>> {
        let effects = self.effects.len();
        self.c.execute_batch("SAVEPOINT attempt")?;
        let result = work(self);
        if result.is_err() {
            self.c.execute_batch("ROLLBACK TO attempt")?;
            self.effects.truncate(effects);
        }
        self.c.execute_batch("RELEASE attempt")?;
        Ok(result)
    }

    /// What an agent says to the owner.
    fn speak(&self, job: &Job, who: &str, text: &str) -> Result<()> {
        self.speak_in_full(job, who, &clip(text.trim(), SHOWN))
    }

    /// The same for what the owner decides about.
    fn speak_in_full(&self, job: &Job, who: &str, text: &str) -> Result<()> {
        if text.trim().is_empty() {
            return Ok(());
        }
        self.post(Some(job), job.chat_id, To::Job, &format!("[{who}]\n{}", policy::visible(text.trim())), &[])
    }

    /// What agents say to each other, for a topic nobody has to read.
    fn overhear(&self, job: &Job, text: &str) -> Result<()> {
        let Some(thread) = self.cfg().telegram.audit_thread_id else { return Ok(()) };
        let body = format!("{} {}", job.id, clip(text, SHOWN));
        let post = NewPost {
            key: &new_id(),
            job: None,
            kind: Kind::Message,
            chat_id: self.cfg().telegram.allowed_chat_ids[0],
            to: To::Thread(thread),
            body: &body,
            buttons: &[],
            silent: true,
        };
        outbox::add(self.c, &post)
    }

    /// A message for whoever leads the job, read in its next turn.
    fn tell_lead(&self, job: &Job, source: &str, key: &str, body: &str) -> Result<bool> {
        tasks::send(self.c, &NewMessage { job: job.id, source, target: tasks::LEAD, task: None, key, body })
    }

    /// A message for one task only.
    fn tell_task(&self, task: &Task, source: &str, key: &str, body: &str) -> Result<bool> {
        let target = if task.role == Role::Lead { tasks::LEAD } else { task.agent.as_str() };
        tasks::send(self.c, &NewMessage { job: task.job, source, target, task: Some(task.id), key, body })
    }

    // ---- who is there ---------------------------------------------------------

    fn is_allowed(&self, job: &Job, agent: Agent) -> bool {
        self.project(job).is_none_or(|p| p.allowed_agents.contains(&agent))
    }

    /// Usable right now, in the order of `priority`.
    fn eligible(&self, job: &Job, priority: &[Agent]) -> Vec<Agent> {
        let rest = Agent::ALL.iter().filter(|a| !priority.contains(a));
        let all = priority.iter().chain(rest).copied();
        all.filter(|a| self.is_allowed(job, *a) && self.env.health.is_ready(*a)).collect()
    }

    fn writers(&self, job: &Job) -> Vec<Agent> {
        let can_write = |a: &Agent| self.cfg().agents.get(a).is_some_and(|s| s.can_write);
        self.eligible(job, &self.cfg().orchestration.implementer_priority).into_iter().filter(can_write).collect()
    }

    /// Why nobody can work, for people.
    fn availability(&self, job: &Job) -> String {
        let lines = Agent::ALL.iter().filter(|a| self.is_allowed(job, **a));
        lines.map(|a| format!("- {}: {}", a.label(), self.env.health.describe(*a))).collect::<Vec<_>>().join("\n")
    }

    // ---- small changes to a job -------------------------------------------------

    fn save(&self, job: &mut Job) -> Result<()> {
        jobs::save(self.c, job)
    }

    fn note(&self, job: &Job, kind: &str, detail: &str) -> Result<()> {
        jobs::note(self.c, job.id, kind, detail)
    }

    /// Nothing that was planned for the job is started any more. What runs is
    /// left to end, and so is a writer whose files are not committed yet. An
    /// agent that the owner has asked something still answers; the lead reads
    /// its messages in its next turn anyway.
    fn drop_planned(&self, job: &Job, state: TaskState) -> Result<()> {
        let open = tasks::open(self.c, job.id)?;
        let mut asked = vec![];
        for task in open.iter().filter(|t| t.access == Access::ReadOnly) {
            let (origin, role) = self.first_of(task)?;
            if origin == Origin::Owner && role != Role::Lead {
                asked.push(task.id);
            }
        }
        let stays = |t: &Task| {
            t.state == TaskState::Running || (t.access == Access::Write && t.turns > 0) || asked.contains(&t.id)
        };
        for task in open.iter().filter(|t| !stays(t)) {
            tasks::set_state(self.c, task.id, state, None)?;
            if let Some(parent) = open.iter().find(|t| Some(t.id) == task.parent && stays(t)) {
                let text = format!(
                    "{} was called off, so there will be no result. Do not give out more work. Leave your files in a \
                     state that can be committed, and end your turn.",
                    task.id
                );
                self.tell_task(parent, tasks::CONTROLLER, &format!("result:{}", task.id), &text)?;
            }
        }
        Ok(())
    }

    /// Nothing starts any more, except for a last look at a push or a merge of
    /// which nobody knows how it ended.
    fn drop_all(&self, job: &Job, state: TaskState) -> Result<()> {
        for task in tasks::open(self.c, job.id)? {
            if task.state != TaskState::Running {
                tasks::set_state(self.c, task.id, state, None)?;
            }
        }
        let is_unclear = self.has_unclear_end(job)?;
        records::drop_queued_actions(self.c, job.id)?;
        if is_unclear { self.intend(job, &Action::LookUp, 0) } else { Ok(()) }
    }

    /// Whether something was pushed or merged, perhaps, and GitHub has told
    /// nothing since. What runs right now is asked when it is over.
    fn has_unclear_end(&self, job: &Job) -> Result<bool> {
        for row in records::actions_of(self.c, job.id)?.iter().rev() {
            let Ok(action) = serde_json::from_str::<Action>(&row.target) else { continue };
            match (row.state, action) {
                (ActionState::Queued, Action::LookUp) => return Ok(true),
                (ActionState::Queued | ActionState::Failed, a) if a.publishes() && row.attempts > 0 => {
                    return Ok(a != Action::LookUp);
                }
                (ActionState::Done, a) if a.is_remote() => return Ok(false),
                _ => {}
            }
        }
        Ok(false)
    }

    /// Nothing but talking happens until the owner has decided. A paused job
    /// stays paused, and waits when it goes on.
    fn await_owner(&self, job: &mut Job) -> Result<()> {
        if job.state == JobState::Paused {
            job.resume_state = Some(JobState::WaitingApproval);
        } else {
            job.state = JobState::WaitingApproval;
        }
        self.save(job)
    }

    /// Stop here until the owner has done something about it.
    fn block(&self, job: &mut Job, reason: &str) -> Result<()> {
        if job.state.is_final() || job.state == JobState::Cancelling {
            return Ok(());
        }
        self.drop_planned(job, TaskState::Stale)?;
        self.drop_actions(job)?;
        let reason = clip(reason, 2_500);
        // A paused job stays paused, and is blocked when it goes on.
        if job.state == JobState::Paused {
            job.resume_state = Some(JobState::Blocked);
        } else {
            job.state = JobState::Blocked;
        }
        job.reason = Some(reason.clone());
        self.save(job)?;
        self.note(job, "blocked", &reason)?;
        self.say(
            job,
            // The reason can quote what agents found, which must not hide anything.
            &format!(
                "⛔ Blocked at {}: {}\n\nWrite here what to do, or use /retry or /cancel.",
                job.stage,
                policy::visible(&reason)
            ),
        )
    }

    fn close_gates(&mut self, job: &Job, gates: &[Gate]) -> Result<()> {
        for open in records::pending(self.c, job.id)?.iter().filter(|a| gates.contains(&a.gate)) {
            if records::decide(self.c, &open.id, GateState::Superseded, None, None)? {
                self.settle(&open.id, "No longer open.")?;
                if open.gate == Gate::Permission {
                    self.effects.push(Effect::Permission { id: open.id.clone(), allow: false });
                }
            }
        }
        Ok(())
    }

    /// Show below a question how it ended, and take its buttons away.
    fn settle(&mut self, approval: &str, result: &str) -> Result<()> {
        let key = gates::post_key(approval);
        if let (Some((chat_id, message_id)), Some(body)) =
            (outbox::message_of(self.c, &key)?, outbox::body_of(self.c, &key)?)
        {
            let text = format!("{body}\n\n{result}");
            self.effects.push(Effect::Direct(Direct::Settle { chat_id, message_id, text }));
        }
        Ok(())
    }
}

/// Where a task of this kind works: writers in the folder of the branch, all
/// others in the one that shows a commit.
fn folder(job: &Job, access: Access) -> Option<std::path::PathBuf> {
    let folders = job.folders()?;
    Some(match access {
        _ if job.base_sha.is_none() => folders.scratch,
        Access::Write => folders.work,
        Access::ReadOnly => folders.view,
    })
}
