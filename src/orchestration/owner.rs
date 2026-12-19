//! What the owner writes: new jobs in General, everything else in the topic of
//! its job. Also what becomes of the topics themselves.

use anyhow::Result;
use serde_json::json;
use std::fmt::Write;

use super::{Direct, Effect, Engine, Inbound, Press, calls::first_line, prompts};
use crate::domain::{
    Access, Agent, Completion, Gate, JobId, JobState, Mode, Role, Stage, TaskState, clip, hash, new_id, now_ms,
};
use crate::policy::{self, NO, YES};
use crate::skills::{Found, Skill, Source};
use crate::storage::jobs::{self, Job, NewJob, Topic};
use crate::storage::outbox::{self, Kind, NewPost, Post, To};
use crate::storage::records;
use crate::storage::tasks::{self, NewTask, Origin, Task};
use crate::storage::{self, LocalInput};

/// The choice that stands for no project.
const NO_PROJECT: &str = "No project (research only)";

/// `/name args`, for us or for nobody in particular.
#[derive(Debug, PartialEq, Eq)]
struct Command<'t> {
    name: String,
    args: &'t str,
}

/// `None` if it is no command, or one for another bot.
fn command<'t>(text: &'t str, username: &str) -> Option<Command<'t>> {
    let rest = text.trim_start().strip_prefix('/')?;
    let (word, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let (name, bot) = word.split_once('@').unwrap_or((word, ""));
    let for_us = bot.is_empty() || bot.eq_ignore_ascii_case(username);
    let is_name = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    (for_us && is_name).then(|| Command { name: name.to_lowercase(), args: args.trim() })
}

fn split_word(text: &str) -> (&str, &str) {
    let text = text.trim();
    let (word, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    (word, rest.trim())
}

fn agent_named(word: &str) -> Option<Agent> {
    Agent::parse(&word.trim_start_matches('@').trim_end_matches([':', ',']).to_lowercase())
}

/// Take `--quick` and the like from the beginning.
fn take_mode(text: &str) -> (Option<Mode>, &str) {
    let (word, rest) = split_word(text);
    match word.strip_prefix("--").and_then(Mode::parse) {
        Some(mode) => (Some(mode), rest),
        None => (None, text.trim()),
    }
}

/// What a person cannot see of a long skill, and where to read it.
fn unseen(skill: &Skill) -> String {
    let missing = skill.body.chars().count().saturating_sub(3_000);
    let Some(path) = skill.path.as_ref().filter(|_| missing > 0) else { return String::new() };
    format!("\n\n⚠️ {missing} more characters are not shown here. Read them in {} first.", path.display())
}

/// A link that members of a private group can follow. Their ids start with -100.
fn topic_link(chat_id: i64, thread: i32) -> String {
    chat_id.to_string().strip_prefix("-100").map_or_else(String::new, |chat| format!("https://t.me/c/{chat}/{thread}"))
}

impl Engine<'_> {
    /// A message of the owner. The same update is handled once.
    pub fn message(&mut self, m: &Inbound) -> Result<()> {
        if !storage::first_time(self.c, self.env.bot_id, m.update_id, Some(m.message_id))? {
            return Ok(());
        }
        let job = m.thread_id.map(|t| jobs::by_topic(self.c, m.chat_id, t)).transpose()?.flatten();
        let id = job.as_ref().map(|j| j.id);
        self.read(m, job)?;
        storage::dispose(self.c, self.env.bot_id, m.update_id, id, "handled")
    }

    /// An update that is nothing for us, so that it is not fetched again.
    pub fn skip(&self, update: i64) -> Result<()> {
        if storage::first_time(self.c, self.env.bot_id, update, None)? {
            storage::dispose(self.c, self.env.bot_id, update, None, "ignored")?;
        }
        Ok(())
    }

    /// An update that led to an error of ours. It is not tried again.
    pub fn unreadable(&mut self, update: i64, at: Option<(i64, Option<i32>)>) -> Result<()> {
        if !storage::first_time(self.c, self.env.bot_id, update, None)? {
            return Ok(());
        }
        storage::dispose(self.c, self.env.bot_id, update, None, "failed")?;
        let Some((chat_id, thread)) = at else { return Ok(()) };
        let to = thread.map_or(To::General, To::Thread);
        self.post(
            None,
            chat_id,
            to,
            "⚙️ That led to an internal error and was not done. See the log of the service.",
            &[],
        )
    }

    /// Take everything written on the computer with `clawmesh say`.
    pub fn read_local(&mut self) -> Result<()> {
        while let Some(input) = storage::take_local_input(self.c)? {
            // It is gone in any case, or it would block all later ones.
            if let Err(e) = self.attempt(|engine| engine.local(&input))? {
                tracing::error!(error = format!("{e:#}"), "something from this computer could not be handled");
            }
        }
        Ok(())
    }

    fn local(&mut self, input: &LocalInput) -> Result<()> {
        let job = input.job.map(|id| jobs::find(self.c, id)).transpose()?.flatten();
        let chat_id = job.as_ref().map_or(self.cfg().telegram.allowed_chat_ids[0], |j| j.chat_id);
        let m = Inbound {
            update_id: 0,
            user_id: None,
            chat_id,
            thread_id: job.as_ref().and_then(|j| j.thread_id),
            message_id: 0,
            forwarded: false,
            topic_name: None,
            reply_to: None,
            text: input.text.clone(),
        };
        let to = if job.is_some() { To::Job } else { To::General };
        self.post(job.as_ref(), chat_id, to, &format!("⌨️ From your computer:\n{}", input.text), &[])?;
        self.read(&m, job)
    }

    fn read(&mut self, m: &Inbound, job: Option<Job>) -> Result<()> {
        let found = if m.forwarded { None } else { command(&m.text, &self.env.bot_username) };
        match (found, job) {
            (Some(cmd), job) => {
                // In General a job is named by its number.
                let (word, rest) = split_word(cmd.args);
                let named = if job.is_none() && word.len() > 2 { self.find_job(word)? } else { None };
                let in_general = job.is_none();
                match job.or(named) {
                    Some(mut job) if !is_general(&cmd.name) => {
                        let args = if in_general { rest } else { cmd.args };
                        let answer = self.job_command(&mut job, &cmd.name, args, m)?;
                        self.answer(m, (!in_general).then_some(&job), &answer)
                    }
                    job => {
                        let answer = self.general_command(m, &cmd, job.as_ref())?;
                        self.answer(m, job.as_ref().filter(|_| !in_general), &answer)
                    }
                }
            }
            (None, _) if !m.forwarded && m.text.trim_start().starts_with('/') => Ok(()), // for another bot
            (None, Some(mut job)) => self.talk(&mut job, m),
            (None, None) => self.talk_outside(m),
        }
    }

    /// Answer where the question was asked.
    fn answer(&mut self, m: &Inbound, job: Option<&Job>, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let to = m.thread_id.map_or(To::General, To::Thread);
        self.post(job, m.chat_id, to, &format!("⚙️ {text}"), &[])
    }

    // ---- General ---------------------------------------------------------------------

    fn talk_outside(&mut self, m: &Inbound) -> Result<()> {
        if let Some(thread) = m.thread_id {
            return self.talk_in_unknown_topic(m, thread);
        }
        if m.forwarded || !self.cfg().telegram.new_job_from_general {
            return self.answer(m, None, "Use /new with what you want done to start a job.");
        }
        let text = m.text.clone();
        self.start_job(m, &text)
    }

    /// Perhaps the topic of a job whose creation was interrupted: our own bot
    /// named it after the job.
    fn talk_in_unknown_topic(&mut self, m: &Inbound, thread: i32) -> Result<()> {
        let t = &self.cfg().telegram;
        if [t.audit_thread_id, t.status_thread_id].contains(&Some(thread)) {
            return Ok(());
        }
        let name = m.topic_name.as_deref().and_then(|name| name.split_once(" | ")).map(|(id, _)| id);
        let Some(mut job) = name.map(|id| self.find_job(id)).transpose()?.flatten() else { return Ok(()) };
        if job.chat_id != m.chat_id || job.thread_id.is_some() || job.topic != Topic::Unknown {
            return Ok(());
        }
        self.topic_is(&mut job, thread)?;
        self.talk(&mut job, m)
    }

    fn general_command(&mut self, m: &Inbound, cmd: &Command<'_>, job: Option<&Job>) -> Result<String> {
        Ok(match cmd.name.as_str() {
            "new" => {
                self.start_job(m, cmd.args)?;
                String::new()
            }
            "projects" => self.projects_text(m.chat_id)?,
            "project" => self.choose_project(m.chat_id, cmd.args)?,
            "agents" | "health" => {
                self.env.health.look(self.cfg());
                self.agents_text()
            }
            "jobs" => self.jobs_text()?,
            "status" if cmd.args.is_empty() => self.jobs_text()?,
            "skills" => self.skills_text(m, job)?,
            "skill" => self.show_skill(m, None, cmd.args)?,
            "bind" => self.bind(m, cmd.args)?,
            "help" | "start" => Self::help(job).into(),
            name if is_for_job(name) => format!("Which job? Use /{name} in its topic, or /{name} J-5 here."),
            name => format!("There is no /{name}. /help shows all commands."),
        })
    }

    fn projects_text(&self, chat_id: i64) -> Result<String> {
        let chosen = self.default_project(chat_id)?;
        let lines = self.cfg().projects.iter().map(|(name, p)| {
            let mark = if chosen.as_deref() == Some(name) { " (for new jobs)" } else { "" };
            let checks = if p.required_checks.is_empty() { "none".into() } else { p.required_checks.join(", ") };
            format!("{name}{mark}: from {}, goal: {}, checks: {checks}", p.base_branch, p.completion.goal())
        });
        let lines: Vec<String> = lines.collect();
        Ok(if lines.is_empty() {
            "No project is configured, so only research is possible. Add one to the configuration file.".into()
        } else {
            lines.join("\n")
        })
    }

    fn default_project(&self, chat_id: i64) -> Result<Option<String>> {
        let name = storage::setting(self.c, &format!("project:{chat_id}"))?;
        Ok(name.filter(|n| self.cfg().projects.contains_key(n)))
    }

    /// What a new job is about if it does not say so.
    fn usual_project(&self, chat_id: i64) -> Result<Option<String>> {
        let projects = &self.cfg().projects;
        let only = projects.keys().next().filter(|_| projects.len() == 1);
        Ok(self.default_project(chat_id)?.or(only.cloned()))
    }

    fn choose_project(&self, chat_id: i64, name: &str) -> Result<String> {
        let name = name.to_lowercase();
        if !self.cfg().projects.contains_key(&name) {
            return Ok(format!("There is no project {name:?}.\n{}", self.projects_text(chat_id)?));
        }
        storage::set_setting(self.c, &format!("project:{chat_id}"), &name)?;
        Ok(format!("New jobs are about {name} now, unless you name another project."))
    }

    /// `[project] [--mode] text`, in any order of the first two.
    fn start_job(&mut self, m: &Inbound, text: &str) -> Result<()> {
        let projects = &self.cfg().projects;
        let (mut mode, mut text) = take_mode(text);
        let (word, rest) = split_word(text);
        let mut project = Some(word.trim_end_matches(':').to_lowercase()).filter(|w| projects.contains_key(w));
        if project.is_some() {
            text = rest;
        }
        if mode.is_none() {
            (mode, text) = take_mode(text);
        }
        if text.is_empty() {
            return self.answer(m, None, "What should be done? For example: /new api Fix the double payments");
        }
        if project.is_none() {
            project = self.usual_project(m.chat_id)?;
        }
        if project.is_some() || projects.is_empty() {
            return self.new_job(m.chat_id, project.as_deref(), mode, text);
        }
        let mut options: Vec<&str> = projects.keys().take(20).map(String::as_str).collect();
        options.push(NO_PROJECT);
        let target = json!({ "options": options, "text": text, "mode": mode });
        let numbers: Vec<String> = (0..options.len()).map(|i| i.to_string()).collect();
        let choices: Vec<(&str, &str)> = numbers.iter().map(String::as_str).zip(options.iter().copied()).collect();
        let question = format!("Which project is this about?\n\n{}", clip(text, 300));
        self.question_in((m.chat_id, m.thread_id), Gate::Project, &target, &question, &choices)
    }

    /// Store a job and ask for its topic. No agent starts before that exists.
    pub(super) fn new_job(
        &mut self,
        chat_id: i64,
        project: Option<&str>,
        mode: Option<Mode>,
        text: &str,
    ) -> Result<()> {
        let project = project.filter(|p| *p != NO_PROJECT);
        let settings = project.and_then(|p| self.cfg().projects.get(p));
        let usual = settings.and_then(|p| p.default_mode).unwrap_or(self.cfg().orchestration.default_mode);
        let mode = mode.unwrap_or(usual);
        let mode = if settings.is_none() { Mode::Research } else { mode };
        let completion = settings.filter(|_| mode != Mode::Research).map_or(Completion::LocalOnly, |p| p.completion);
        let job = jobs::create(
            self.c,
            &NewJob {
                project: project.filter(|_| settings.is_some()),
                chat_id,
                title: &clip(&first_line(text), 80),
                brief: text.trim(),
                mode,
                completion,
                turn_limit: self.cfg().orchestration.max_job_turns,
            },
        )?;
        self.note(&job, "created", &format!("{mode} {completion}"))?;
        self.want_topic(&job)
    }

    // ---- topics ------------------------------------------------------------------------

    pub(super) fn want_topic(&self, job: &Job) -> Result<()> {
        self.topic_post(job, Kind::CreateTopic, &job.topic_name())
    }

    /// Telegram has created the topic.
    pub fn topic_created(&mut self, id: JobId, thread: i32) -> Result<()> {
        let mut job = jobs::load(self.c, id)?;
        if job.thread_id.is_some() {
            return Ok(());
        }
        self.topic_is(&mut job, thread)
    }

    /// From now on this topic belongs to the job, and its work can go on.
    fn topic_is(&mut self, job: &mut Job, thread: i32) -> Result<()> {
        job.thread_id = Some(thread);
        job.topic = Topic::Open;
        self.close_gates(job, &[Gate::Topic])?;
        let is_new = job.work_dir.is_none() && !job.state.is_final();
        // Whatever kept it from beginning, it can be tried again now.
        match job.state {
            JobState::CreatingTopic | JobState::Blocked if is_new => job.state = JobState::Queued,
            JobState::Paused if is_new => job.resume_state = Some(JobState::Queued),
            _ => {}
        }
        if is_new {
            job.reason = None;
        }
        self.save(job)?;
        outbox::release(self.c, job.id)?;
        self.note(job, "topic", &thread.to_string())?;
        if is_new {
            let text = format!("⚙️ Created {}\n{}", job.topic_name(), topic_link(job.chat_id, thread));
            self.post(None, job.chat_id, To::General, &text, &[])?;
            return self.begin(job);
        }
        self.say(job, "This topic belongs to the job now.")?;
        // Open questions were asked in the old one.
        for open in records::pending(self.c, job.id)? {
            outbox::repeat(self.c, &super::gates::post_key(&open.id))?;
        }
        if job.state == JobState::Running { self.advance(job) } else { Ok(()) }
    }

    fn begin(&mut self, job: &mut Job) -> Result<()> {
        let Some(lead) = self.leader(job)? else { return Ok(()) };
        let s = &self.cfg().security;
        let mut text = format!("{}\n\nLead: {}\nMode: {}", clip(job.brief.trim(), 2_500), lead.label(), job.mode);
        match &job.project {
            None => text.push_str("\nNo project, so nothing is changed"),
            Some(project) => {
                let asks = [
                    (self.asks_about_plan(job), "the plan"),
                    (s.require_push_approval && job.completion != Completion::LocalOnly, "the push"),
                    (job.completion == Completion::ManualMerge, "the merge"),
                ];
                let asks: Vec<&str> = asks.iter().filter(|(needed, _)| *needed).map(|(_, what)| *what).collect();
                let asks = if asks.is_empty() { "nothing".into() } else { asks.join(", ") };
                let branch = job.branch();
                let _ = write!(
                    text,
                    "\nProject: {project}, branch {branch}\nGoal: {}\nYou approve: {asks}",
                    job.completion.goal()
                );
            }
        }
        self.say(job, &text)?;
        self.advance(job)
    }

    /// Nobody can say whether the topic exists. It is not created again without
    /// asking, or there might be two.
    pub fn topic_unknown(&mut self, id: JobId) -> Result<()> {
        let mut job = jobs::load(self.c, id)?;
        if job.thread_id.is_some() || job.state.is_final() {
            return Ok(());
        }
        job.topic = Topic::Unknown;
        self.save(&mut job)?;
        self.note(&job, "topic", "unknown")?;
        let text = format!(
            "Telegram did not say whether it created the topic \"{}\". If you see it, write anything there. Otherwise \
             let me create another one.",
            job.topic_name()
        );
        self.question(&job, Gate::Topic, &json!({ "job": job.id }), &text, policy::choices(Gate::Topic))?;
        Ok(())
    }

    pub fn topic_refused(&mut self, id: JobId, why: &str) -> Result<()> {
        let mut job = jobs::load(self.c, id)?;
        let text = format!(
            "Telegram did not create its topic: {why}. The group needs topics, and the bot the right to manage them. \
             Then use /retry {id}, or write /bind {id} in a topic of your choice"
        );
        self.stays_without_topic(&mut job, &text)
    }

    /// Only a new job is blocked. Another one just stands still and goes on
    /// where it was as soon as it has a topic.
    pub(super) fn stays_without_topic(&mut self, job: &mut Job, why: &str) -> Result<()> {
        if job.thread_id.is_some() || job.state.is_final() {
            return Ok(());
        }
        if job.work_dir.is_none() {
            return self.block(job, why);
        }
        job.topic = Topic::Lost;
        self.save(job)?;
        self.say(job, why)
    }

    /// Telegram did not take a post because its topic is not there.
    pub fn no_topic(&mut self, id: JobId, post: &Post, why: &str) -> Result<()> {
        let job = jobs::load(self.c, id)?;
        if post.kind != Kind::Message {
            outbox::refused(self.c, post.id, why)?;
            if job.state.is_final() {
                return Ok(()); // it was to be closed, so this is as good
            }
        } else if job.thread_id.is_some_and(|now| post.thread_id != Some(now)) {
            // It was on its way to the topic that the job had before.
            return outbox::later(self.c, post.id, now_ms(), why);
        }
        self.topic_lost(id, post.id, why)
    }

    /// The topic was deleted, or the bot may not write there any more.
    pub fn topic_lost(&mut self, id: JobId, post: i64, why: &str) -> Result<()> {
        let mut job = jobs::load(self.c, id)?;
        outbox::hold(self.c, id, post)?;
        if job.topic == Topic::Lost {
            return Ok(());
        }
        job.topic = Topic::Lost;
        job.thread_id = None;
        self.save(&mut job)?;
        self.note(&job, "topic", &format!("lost: {why}"))?;
        let text = format!(
            "Its topic is gone ({why}). Nothing is lost, but nothing new starts until the job has another one. You can \
             also write /bind {id} in a topic of your choice."
        );
        self.question(&job, Gate::Topic, &json!({ "job": job.id }), &text, policy::choices(Gate::Topic))?;
        Ok(())
    }

    fn bind(&mut self, m: &Inbound, args: &str) -> Result<String> {
        let Some(thread) = m.thread_id else {
            return Ok("Write /bind J-5 in the topic that the job should get.".into());
        };
        let Some(mut job) = self.find_job(args)? else { return Ok("Which job? For example /bind J-5".into()) };
        if let Some(other) = jobs::by_topic(self.c, m.chat_id, thread)? {
            return Ok(format!("This topic belongs to {} already.", other.id));
        }
        let t = &self.cfg().telegram;
        if [t.audit_thread_id, t.status_thread_id].contains(&Some(thread)) {
            return Ok("This topic only shows things.".into());
        }
        if job.chat_id != m.chat_id || job.thread_id.is_some() {
            return Ok(format!("{} has a topic already.", job.id));
        }
        self.topic_is(&mut job, thread)?;
        Ok(format!("This is the topic of {} now.", job.id))
    }

    // ---- in the topic of a job ------------------------------------------------------------

    fn talk(&mut self, job: &mut Job, m: &Inbound) -> Result<()> {
        let text = m.text.trim();
        if text.is_empty() {
            return Ok(());
        }
        if m.forwarded {
            let body = format!(
                "The owner forwards this, written by somebody else:\n{}",
                prompts::data("a forwarded message", text)
            );
            return self.pass_on(job, &body);
        }
        if job.state.is_final() {
            return self.ask_to_reopen(job, text);
        }
        if let Some(agent) = text.strip_prefix('@').and_then(|rest| agent_named(split_word(rest).0)) {
            let words = split_word(text).1.to_owned();
            let answer = self.ask_agent(job, agent, &words)?;
            return self.answer(m, Some(job), &answer);
        }
        // Without the words it refers to, an answer says little.
        let quoted = m.reply_to.as_ref().map(|(agent, said)| {
            let said = prompts::data(agent.as_str(), &clip(said, 1_500));
            (*agent, format!("{text}\n\nThis is a reply to:\n{said}"))
        });
        if let Some((agent, words)) = quoted.as_ref().filter(|(agent, _)| Some(*agent) != job.lead) {
            let answer = self.ask_agent(job, *agent, words)?;
            return self.answer(m, Some(job), &answer);
        }
        if self.wish(job, text)? {
            return Ok(());
        }
        // An open question of the lead is answered by what is written next.
        // What comes from this computer may have been written by an agent.
        let open = records::pending(self.c, job.id)?.into_iter().find(|a| a.gate == Gate::Decision);
        if let Some(open) = open.filter(|_| m.user_id.is_some())
            && let Some(task) = open.target["task"].as_i64()
        {
            records::decide(self.c, &open.id, crate::domain::GateState::Approved, Some("text"), m.user_id)?;
            self.settle(&open.id, "Answered in writing.")?;
            let question = open.target["question"].as_str().unwrap_or_default();
            let question = prompts::data("the lead", question);
            let body = format!("The question:\n{question}\nThe owner answers: {text}");
            self.tell_lead(job, tasks::OWNER, &open.id, &body)?;
            let task = tasks::load(self.c, crate::domain::TaskId(task))?;
            return if task.state == TaskState::Waiting { self.wake_if_free(&task) } else { self.heed(job) };
        }
        self.pass_on(job, quoted.as_ref().map_or(text, |(_, words)| words))
    }

    fn pass_on(&mut self, job: &mut Job, text: &str) -> Result<()> {
        self.tell_lead(job, tasks::OWNER, &new_id(), text)?;
        if job.state == JobState::Paused {
            return self.say(job, "This job is paused. The lead reads your message after /resume.");
        }
        self.heed(job)?;
        if job.turns >= job.turn_limit {
            let used = job.turn_limit;
            return self
                .say(job, &format!("This job has used its {used} agent turns. The lead reads it after /retry."));
        }
        Ok(())
    }

    /// A question for one agent, next to the course of the job.
    fn ask_agent(&mut self, job: &mut Job, agent: Agent, words: &str) -> Result<String> {
        if words.is_empty() {
            return Ok(format!("What should {} do?", agent.label()));
        }
        if job.state.is_final() {
            return Ok("This job is over. Write here what is missing to open it again, or use /new.".into());
        }
        if job.lead == Some(agent) {
            self.pass_on(job, words)?;
            return Ok(String::new());
        }
        if !self.is_allowed(job, agent) || !self.env.health.is_ready(agent) {
            return Ok(format!("{} cannot answer: {}", agent.label(), self.env.health.describe(agent)));
        }
        let new = NewTask {
            job: job.id,
            parent: None,
            origin: Origin::Owner,
            key: &format!("owner:{}", new_id()),
            role: Role::Advisor,
            agent,
            access: Access::ReadOnly,
            stage: job.stage,
            epoch: job.lead_epoch,
            revision: job.visible_sha().unwrap_or("nothing"),
            depth: 0,
            instructions: words,
            criteria: &[],
            inputs: &[],
            needs: &[],
        };
        tasks::create(self.c, &new)?;
        Ok(if job.state == JobState::Paused {
            "It answers after /resume.".into()
        } else if job.turns >= job.turn_limit {
            format!("This job has used its {} agent turns. It answers after /retry.", job.turn_limit)
        } else {
            String::new()
        })
    }

    fn ask_to_reopen(&mut self, job: &Job, text: &str) -> Result<()> {
        if job.merge_sha.is_some() {
            return self.say(job, "This job is merged and over. Use /new for what is missing.");
        }
        self.close_gates(job, &[Gate::Reopen])?;
        let question = format!("This job is over. Open it again for this?\n\n{}", clip(text, 500));
        self.question(job, Gate::Reopen, &json!({ "text": text }), &question, policy::choices(Gate::Reopen))?;
        Ok(())
    }

    pub(super) fn reopen(&mut self, job: &mut Job, text: &str) -> Result<()> {
        if !job.state.is_final() {
            return Ok(());
        }
        if job.topic == Topic::Closed {
            self.topic_post(job, Kind::ReopenTopic, "")?;
            job.topic = Topic::Open;
        }
        if let Some(project) = self.project(job).filter(|_| job.mode != Mode::Research) {
            job.completion = project.completion;
        }
        job.state = JobState::Running;
        (job.outcome, job.reason) = (None, None);
        job.turn_limit = job.turns + self.cfg().orchestration.max_job_turns;
        job.plan_rounds = 0;
        self.tell_lead(job, tasks::OWNER, &new_id(), text)?;
        if job.plan_rev > 0 {
            job.replan = Some(format!("The owner opened the finished job again:\n{text}"));
        }
        self.save(job)?;
        self.note(job, "reopened", "")?;
        self.advance(job)
    }

    fn job_command(&mut self, job: &mut Job, name: &str, args: &str, m: &Inbound) -> Result<String> {
        let decide = |engine: &mut Self, job: JobId, choice| match m.user_id {
            Some(user) => engine.decide_by_code(job, args, choice, user),
            None => Ok("Questions can be answered only in Telegram.".into()),
        };
        Ok(match name {
            "status" => self.job_text(job)?,
            "plan" => self.plan_text(job)?,
            "diff" => self.diff_text(job)?,
            "tests" => self.tests_text(job)?,
            "review" => self.review_text(job)?,
            "audit" => self.audit_text(job)?,
            "findings" => self.findings_text(job)?,
            "approve" => decide(self, job.id, YES)?,
            "reject" => decide(self, job.id, NO)?,
            "ask" => {
                let (word, words) = split_word(args);
                match agent_named(word) {
                    Some(agent) => self.ask_agent(job, agent, words)?,
                    None => "Whom? For example: /ask codex Is this safe?".into(),
                }
            }
            "lead" => self.want_lead(job, args)?,
            "mode" => self.change_mode(job, args)?,
            "skill" if !args.is_empty() => self.use_skill(job, m, args)?,
            "pause" => self.pause(job)?,
            "resume" if job.topic == Topic::Closed => {
                self.topic_post(job, Kind::ReopenTopic, "")?;
                job.topic = Topic::Open;
                self.save(job)?;
                "The topic is open again. The job itself is over; write here what is missing to go on with it.".into()
            }
            "resume" => self.resume(job)?,
            "cancel" => {
                if job.state.is_final() {
                    return Ok("This job is over already.".into());
                }
                self.cancel(job)?;
                if job.state == JobState::Cancelling { "Stopping…".into() } else { String::new() }
            }
            "retry" => {
                let wants_topic = matches!(job.topic, Topic::Lost | Topic::Unknown) && !job.state.is_final();
                if wants_topic && job.state != JobState::Blocked {
                    job.topic = Topic::Pending;
                    self.save(job)?;
                    self.want_topic(job)?;
                    return Ok("Creating another topic.".into());
                }
                if job.state != JobState::Blocked {
                    return Ok(format!("{} is {}, not blocked.", job.id, job.state));
                }
                self.retry(job)?;
                "Trying again.".into()
            }
            "close" => {
                if !job.state.is_final() {
                    return Ok("Only the topic of a finished job can be closed. /cancel ends this one.".into());
                }
                if job.topic == Topic::Open {
                    self.close_topic(job)?;
                }
                String::new()
            }
            name => format!("There is no /{name} here. /help shows all commands."),
        })
    }

    fn pause(&mut self, job: &mut Job) -> Result<String> {
        if job.state.is_final() || matches!(job.state, JobState::Paused | JobState::Cancelling) {
            return Ok(format!("{} is {} already.", job.id, job.state));
        }
        job.resume_state = Some(job.state);
        job.state = JobState::Paused;
        self.save(job)?;
        self.note(job, "paused", "")?;
        let runs = tasks::open(self.c, job.id)?.iter().any(|t| t.state == TaskState::Running);
        let more = if runs { " The turn that is running may end; /cancel stops at once." } else { "" };
        Ok(format!("Paused. Nothing new starts until /resume.{more}"))
    }

    fn resume(&mut self, job: &mut Job) -> Result<String> {
        if job.state != JobState::Paused {
            return Ok(format!("{} is not paused.", job.id));
        }
        if job.topic == Topic::Lost {
            return Ok(format!("First give it a topic: write /bind {} in one.", job.id));
        }
        job.state = match job.resume_state.take() {
            // The question is asked again only if it is still the right one.
            None | Some(JobState::WaitingApproval) => JobState::Running,
            Some(state) => state,
        };
        let target = self.target(job, Gate::Review)?.map(|t| hash(&t.to_string()));
        let still_open = |a: &records::Approval| {
            a.gate == Gate::Interrupted || (a.gate == Gate::Review && Some(&a.hash) == target.as_ref())
        };
        if job.state == JobState::Running && records::pending(self.c, job.id)?.iter().any(still_open) {
            job.state = JobState::WaitingApproval;
        }
        self.save(job)?;
        self.note(job, "resumed", "")?;
        self.wake_all(job)?;
        self.heed(job)?;
        self.advance(job)?;
        Ok(format!("{} goes on, {}.", job.id, job.state))
    }

    /// The owner lets a job go on that had stopped. Every limit it has reached
    /// is raised by one more round, not lifted.
    pub(super) fn retry(&mut self, job: &mut Job) -> Result<()> {
        self.env.health.forget_trouble();
        self.env.health.look(self.cfg());
        self.note(job, "retry", job.reason.as_deref().unwrap_or_default())?;
        let o = &self.cfg().orchestration;
        if job.turns >= job.turn_limit {
            job.turn_limit = job.turns + (o.max_job_turns / 2).max(5);
        }
        // Below zero if no repair is allowed at all, so that one round follows:
        // a blocking audit cannot be accepted, and the job must not stay stuck.
        job.repairs = job.repairs.min(o.max_repair_rounds - 1);
        job.plan_rounds = job.plan_rounds.min(o.max_plan_rounds - 1);
        tasks::forget_attempts(self.c, job.id)?;
        self.unblock(job);
        if job.thread_id.is_none() {
            let is_new = job.work_dir.is_none();
            if is_new {
                job.state = JobState::CreatingTopic;
            }
            job.topic = Topic::Pending;
            self.save(job)?;
            self.want_topic(job)?;
            if is_new {
                return Ok(());
            }
        }
        // Parts of the plan that were not done are done again as they are.
        let has_gap = job.stage == Stage::Implement && tasks::has_gap(self.c, job.id, &job.round())?;
        if matches!(job.stage, Stage::Implement | Stage::Repair)
            && job.head_round < job.work_round
            && !has_gap
            && !tasks::open(self.c, job.id)?.iter().any(|t| t.access == Access::Write)
        {
            // The last round came to nothing. The next one starts from its files.
            let problem = records::latest(self.c, job.id, records::PROBLEM, Some(&job.round()))?;
            job.work_round += 1;
            if let Some(problem) = problem {
                self.keep(job, records::PROBLEM, &job.round(), &problem.creator, &problem.body)?;
            }
        }
        if job.stage == Stage::Ci {
            job.ci = None; // perhaps it was repaired there
        }
        self.save(job)?;
        self.wake_all(job)?;
        // A review by the author's own agent is asked for again, perhaps from
        // somebody else this time, unless one is already under way.
        let facts = self.facts(job)?;
        let weak = crate::domain::workflow::Reviewed::WeakPass;
        if self.is_busy(job)? {
            return self.advance(job);
        }
        match job.stage {
            Stage::PlanReview if facts.plan_review == weak => self.review_work(job, &job.plan_subject()),
            Stage::CodeReview if facts.code_review == weak => {
                let sha = job.head_sha.clone().unwrap_or_default();
                self.review_work(job, &sha)
            }
            Stage::QualityAudit if facts.audit == weak => self.audit_work(job),
            _ => self.advance(job),
        }
    }

    fn want_lead(&mut self, job: &mut Job, args: &str) -> Result<String> {
        let Some(agent) = agent_named(args) else {
            let lead = job.lead.map_or("Nobody", Agent::label);
            return Ok(format!("{lead} leads. Change it with, for example, /lead codex"));
        };
        if job.state.is_final() {
            return Ok("This job is over.".into());
        }
        if job.lead == Some(agent) {
            return Ok(format!("{} leads already.", agent.label()));
        }
        if !self.is_allowed(job, agent) || !self.env.health.is_ready(agent) {
            return Ok(format!("{} cannot lead: {}", agent.label(), self.env.health.describe(agent)));
        }
        job.next_lead = Some(agent);
        self.save(job)?;
        self.heed(job)?;
        Ok(if job.next_lead.is_some() {
            format!("{} leads as soon as the current turn of the lead is over.", agent.label())
        } else {
            String::new()
        })
    }

    fn change_mode(&mut self, job: &mut Job, args: &str) -> Result<String> {
        let Some(mode) = Mode::parse(&args.to_lowercase()) else {
            return Ok(format!("The mode is {}. Others: quick, full, council, research, supervised.", job.mode));
        };
        if job.state.is_final() || job.work_round > 0 {
            return Ok("The mode can only be changed before anything is implemented.".into());
        }
        if mode == job.mode {
            return Ok(format!("The mode is {mode} already."));
        }
        let Some(project) = self.project(job).filter(|_| mode != Mode::Research || job.project.is_some()) else {
            return Ok("Without a project only research is possible.".into());
        };
        let completion = if mode == Mode::Research { Completion::LocalOnly } else { project.completion };
        let same_kind = (mode == Mode::Research) == (job.mode == Mode::Research);
        (job.mode, job.completion) = (mode, completion);
        self.close_gates(job, &[Gate::Plan, Gate::Review])?;
        if !same_kind || mode == Mode::Council {
            // What the lead is making is not what is wanted now. Its next turn
            // gets what this one has read.
            let is_plan = |t: &Task| t.role == Role::Lead && t.origin == Origin::Workflow && t.stage == Stage::Plan;
            for task in tasks::open(self.c, job.id)?.iter().filter(|t| t.state == TaskState::Running && is_plan(t)) {
                tasks::set_state(self.c, task.id, TaskState::Stale, None)?;
                tasks::unread_again(self.c, task.id, 0)?;
                self.effects.push(Effect::StopTurn(task.id));
            }
        }
        self.drop_planned(job, TaskState::Stale)?;
        job.stage = Stage::Plan;
        if !same_kind || mode == Mode::Council {
            job.plan_rev = records::latest(self.c, job.id, job.plan_kind(), None)?.map_or(0, |a| a.revision);
            job.plan_wanted = job.plan_rev + 1;
        }
        job.plan_rounds = 1;
        job.forget_open_wishes();
        if matches!(job.state, JobState::WaitingApproval | JobState::Blocked) {
            self.unblock(job);
        }
        self.save(job)?;
        self.note(job, "mode", mode.as_str())?;
        self.advance(job)?;
        Ok(format!("The mode is {mode} now."))
    }

    // ---- skills ---------------------------------------------------------------------------

    /// The skills at hand and the project they belong to: that of the job, or
    /// the one for new jobs.
    fn skills_at(&self, m: &Inbound, job: Option<&Job>) -> Result<(&Found, String)> {
        let project = match job {
            Some(job) => job.project.clone(),
            None => self.usual_project(m.chat_id)?,
        };
        Ok((self.skills.of(project.as_deref()), project.unwrap_or_default()))
    }

    fn skills_text(&self, m: &Inbound, job: Option<&Job>) -> Result<String> {
        let (found, project) = self.skills_at(m, job)?;
        let mut waiting: Vec<&str> = vec![];
        for skill in found.skills.iter().filter(|s| s.source == Source::Project) {
            if !records::is_trusted_skill(self.c, &project, &skill.name, &skill.hash)? {
                waiting.push(&skill.hash);
            }
        }
        let used = found.choose(|s| !waiting.contains(&s.hash.as_str()));
        let mut lines: Vec<String> = vec![];
        for skill in &found.skills {
            let state = if skill.source == Source::Project && waiting.contains(&skill.hash.as_str()) {
                format!("not approved, see /skill {}", skill.name)
            } else if let Some(other) = used.get(skill.name.as_str()).filter(|s| s.source != skill.source) {
                let by = if other.source == Source::User { "yours" } else { "the one of the project" };
                format!("{}, replaced by {by}", skill.source.label())
            } else {
                skill.source.label().into()
            };
            lines.push(format!("{}, {state}\n  {}", skill.name, clip(&skill.description, 150)));
        }
        lines.extend(found.problems.iter().map(|p| format!("⚠️ {p}")));
        Ok(lines.join("\n"))
    }

    /// Show a skill, or ask whether this version of it may be used.
    fn show_skill(&mut self, m: &Inbound, job: Option<&Job>, name: &str) -> Result<String> {
        let (found, project) = self.skills_at(m, job)?;
        let all: Vec<Skill> = found.skills.iter().filter(|s| s.name == name).cloned().collect();
        for skill in all.iter().filter(|s| s.source == Source::Project) {
            if records::is_trusted_skill(self.c, &project, name, &skill.hash)? {
                continue;
            }
            let target = json!({ "project": project, "name": name, "hash": skill.hash });
            let instead = match all.iter().filter(|s| s.source != Source::Project).map(|s| s.source).max() {
                Some(Source::User) => " It would replace your own one of this name.",
                Some(_) => " It would replace the built-in one of this name.",
                None => "",
            };
            let text = format!(
                "The project brings its own skill {name}.{instead} It is text that goes into prompts; its scripts are \
                 never run. Approve exactly this version?\n\n{}\n\n{}{}",
                policy::visible(&skill.description),
                policy::visible(&clip(&skill.body, 3_000)),
                unseen(skill)
            );
            let at = (m.chat_id, m.thread_id);
            self.question_in(at, Gate::Skill, &target, &text, policy::choices(Gate::Skill))?;
            return Ok(String::new());
        }
        let last = all.into_iter().max_by_key(|s| s.source);
        Ok(match last {
            Some(s) => format!("{} ({})\n{}\n\n{}", s.name, s.source.label(), s.description, clip(&s.body, 3_000)),
            None => format!("There is no skill {name:?}. /skills shows all."),
        })
    }

    fn use_skill(&mut self, job: &mut Job, m: &Inbound, name: &str) -> Result<String> {
        match self.skill(job, name)? {
            Some(skill) if !job.state.is_final() => {
                self.pass_on(job, &format!("Use the skill {name} for this job from now on:\n\n{}", skill.body))?;
                Ok(format!("The lead uses the skill {name} from now on."))
            }
            _ => self.show_skill(m, Some(job), name),
        }
    }

    // ---- buttons ----------------------------------------------------------------------------

    pub fn press(&mut self, p: &Press) -> Result<()> {
        if !storage::first_time(self.c, self.env.bot_id, p.update_id, Some(p.message_id))? {
            return Ok(());
        }
        let approval = match policy::parse_button(&p.data) {
            Some((id, choice)) => records::approval(self.c, id)?.map(|a| (a, choice)),
            None => None,
        };
        let text = match approval {
            Some((approval, choice)) if approval.chat_id == p.chat_id => {
                self.decide(&approval, choice, p.user_id, "")?
            }
            _ => "This question is no longer open.".into(),
        };
        storage::dispose(self.c, self.env.bot_id, p.update_id, None, "button")?;
        self.effects.push(Effect::Direct(Direct::AnswerPress { query_id: p.query_id.clone(), text: clip(&text, 190) }));
        Ok(())
    }

    /// Show all open jobs in the status topic, unless nothing has changed.
    pub fn post_status(&mut self) -> Result<()> {
        let telegram = &self.cfg().telegram;
        let Some(thread) = telegram.status_thread_id else { return Ok(()) };
        let last: i64 = storage::setting(self.c, "status_ms")?.and_then(|t| t.parse().ok()).unwrap_or_default();
        let now = now_ms();
        if now - last < i64::from(telegram.status_every_hours) * 3_600_000 {
            return Ok(());
        }
        storage::set_setting(self.c, "status_ms", &now.to_string())?;
        let Some(text) = self.overview()? else { return Ok(()) };
        if storage::setting(self.c, "status_text")?.as_ref() == Some(&text) {
            return Ok(());
        }
        storage::set_setting(self.c, "status_text", &text)?;
        let (key, to) = (new_id(), To::Thread(thread));
        let chat_id = telegram.allowed_chat_ids[0];
        let post =
            NewPost { key: &key, job: None, kind: Kind::Message, chat_id, to, body: &text, buttons: &[], silent: true };
        outbox::add(self.c, &post)
    }

    // ---- after a restart ----------------------------------------------------------------------

    /// Put everything in order that was going on when the service ended.
    pub fn recover(&mut self) -> Result<()> {
        for (id, kind, job) in outbox::interrupted(self.c)? {
            match (kind, job) {
                (Kind::CreateTopic, Some(job)) => {
                    outbox::uncertain(self.c, id, "the service was stopped")?;
                    self.apart(job, None, |e| e.topic_unknown(job))?;
                }
                // At worst it is shown twice.
                _ => outbox::later(self.c, id, 0, "the service was stopped")?,
            }
        }
        let restarted = records::restart_actions(self.c)?;
        for mut job in jobs::open(self.c)? {
            self.apart(job.id, None, |e| e.recover_job(&mut job))?;
        }
        if restarted > 0 {
            tracing::info!(restarted, "doing interrupted actions again");
        }
        Ok(())
    }

    fn recover_job(&mut self, job: &mut Job) -> Result<()> {
        self.close_gates(job, &[Gate::Permission])?;
        for task in tasks::open(self.c, job.id)?.into_iter().filter(|t| t.state == TaskState::Running) {
            let why = "was interrupted by a restart";
            if job.state == JobState::Cancelling {
                tasks::set_state(self.c, task.id, TaskState::Cancelled, Some(why))?;
            } else if task.access == Access::Write {
                tasks::set_state(self.c, task.id, TaskState::Waiting, Some(why))?;
                self.intend(job, &super::actions::Action::Inspect { task: task.id, again: true }, 0)?;
            } else {
                tasks::unread_again(self.c, task.id, 0)?;
                tasks::requeue(self.c, task.id, 0, None)?;
            }
            self.note(job, "recovered", &format!("{} {}", task.id, task.who()))?;
        }
        if job.state == JobState::Cancelling {
            self.drop_all(job, TaskState::Cancelled)?;
        }
        self.settle_cancel(job)?;
        self.heed(job)?;
        self.advance(job)
    }
}

/// Commands that mean the same everywhere.
fn is_general(name: &str) -> bool {
    matches!(name, "new" | "projects" | "project" | "agents" | "health" | "jobs" | "skills" | "bind" | "help" | "start")
}

fn is_for_job(name: &str) -> bool {
    let all = "plan diff tests review audit findings approve reject ask lead mode pause resume cancel retry close";
    all.split(' ').any(|n| n == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_read_with_and_without_our_name() {
        let parse = |text| command(text, "Mesh_bot").map(|c| (c.name, c.args.to_owned()));
        assert_eq!(parse("/Status"), Some(("status".into(), String::new())));
        assert_eq!(parse("/new@mesh_bot api  Fix it\nplease"), Some(("new".into(), "api  Fix it\nplease".into())));
        for other in ["/status@other_bot", "status", "/", "/usr/bin", "a /status", ""] {
            assert_eq!(parse(other), None, "{other}");
        }
    }

    #[test]
    fn names_and_modes_are_taken_from_the_front() {
        assert_eq!(agent_named("@Codex:"), Some(Agent::Codex));
        assert_eq!(agent_named("codecs"), None);
        assert_eq!(take_mode("--council Why?"), (Some(Mode::Council), "Why?"));
        assert_eq!(take_mode("--fast Why?"), (None, "--fast Why?"));
    }

    proptest::proptest! {
        #[test]
        fn no_text_is_a_problem(text in "\\PC{0,60}") {
            command(&text, "bot");
            take_mode(&text);
            agent_named(&text);
        }
    }
}
