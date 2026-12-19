//! Turns of agents: which one may start, what it is told, and what its end
//! means for the job.

use anyhow::Result;
use std::path::PathBuf;

use super::calls::{first_line, render_report, result_of};
use super::{Effect, Engine, actions::Action, folder, prompts};
use crate::agents::health::login_hint;
use crate::agents::{ErrorKind, TurnError};
use crate::domain::evidence::Report;
use crate::domain::{Access, Agent, Gate, JobState, Role, Stage, TaskId, TaskState, clip, hash, new_id, now_ms, short};
use crate::messaging::tools::{Call, read_reply};
use crate::sessions::WorkerKey;
use crate::skills;
use crate::storage::jobs::{self, Job};
use crate::storage::records::{self, NewArtifact};
use crate::storage::tasks::{self, NewTask, Origin, Task};

/// Turns of one task. An agent that has not finished by then will not.
const MAX_TURNS: i64 = 12;
/// Attempts of the same agent after trouble that may pass.
const MAX_ATTEMPTS: i64 = 2;

/// A turn that could start now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    pub key: WorkerKey,
    pub task: TaskId,
    pub access: Access,
    /// Set if a reader works in a folder that shows a commit.
    pub shows: Option<Shown>,
}

/// What the folder of a reader has to look like, also when its turn is over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub project: PathBuf,
    pub sha: String,
}

/// Everything the agent gets for a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    pub prompt: String,
    pub preamble: String,
    /// The provider's session to continue.
    pub session: Option<String>,
    /// `J-00041 Claude • Lead`
    pub label: String,
    pub chat_id: i64,
    pub thread_id: Option<i32>,
    pub started_ms: i64,
}

impl Engine<'_> {
    // ---- choosing ---------------------------------------------------------------------

    /// Turns that may start, jobs that waited longest first. Whether there is
    /// room for their agents is the caller's question.
    pub fn candidates(&mut self) -> Result<Vec<Start>> {
        let mut jobs = jobs::open(self.c)?;
        let mut places = self.cfg().orchestration.max_running_jobs;
        let mut open = vec![];
        for job in jobs.drain(..) {
            let tasks = tasks::open(self.c, job.id)?;
            let runs = tasks.iter().any(|t| t.state == TaskState::Running);
            places = places.saturating_sub(usize::from(runs));
            open.push((job, tasks, runs));
        }
        let mut out = vec![];
        for (mut job, tasks, runs) in open {
            if !runs && places == 0 {
                continue;
            }
            let found = self.apart(job.id, None, |e| e.candidates_of(&mut job, &tasks))?.unwrap_or_default();
            places = places.saturating_sub(usize::from(!runs && !found.is_empty()));
            out.extend(found);
        }
        Ok(out)
    }

    fn candidates_of(&mut self, job: &mut Job, open: &[Task]) -> Result<Vec<Start>> {
        let mut out: Vec<Start> = vec![];
        if job.thread_id.is_none() {
            return Ok(out); // nobody would see what happens
        }
        let ready = tasks::ready(self.c, job.id, now_ms())?;
        let mut wants_view = false;
        let mut writes = false;
        for task in ready {
            let may_run = match job.state {
                JobState::Queued | JobState::Running => true,
                // Talking is possible while the job itself stands still.
                JobState::WaitingApproval | JobState::Blocked => self.is_for_owner(&task)?,
                _ => false,
            };
            let Some(workspace) = folder(job, task.access).filter(|_| may_run) else { continue };
            if job.turns >= job.turn_limit {
                if job.state != JobState::Blocked {
                    let limit = job.turn_limit;
                    self.block(job, &format!("it has used its {limit} agent turns. /retry gives it more"))?;
                }
                return Ok(vec![]);
            }
            match task.access {
                // Its own earlier turns are the ones it continues.
                Access::Write => {
                    let others = open.iter().any(|t| {
                        t.id != task.id && t.access == Access::Write && (t.state != TaskState::Queued || t.turns > 0)
                    });
                    if writes || others || self.open_actions(job)?.iter().any(Action::needs_work_folder) {
                        continue;
                    }
                    writes = true;
                    // Somebody who is gone left something. The owner decides.
                    if let Some(gone) = job.left_by.filter(|id| *id != task.id) {
                        if !self.is_interrupted(job, gone)? {
                            self.intend(job, &Action::Inspect { task: gone, again: false }, 0)?;
                        }
                        continue;
                    }
                }
                Access::ReadOnly if job.visible_sha().is_some() && job.view_sha.as_deref() != job.visible_sha() => {
                    wants_view = true;
                    continue;
                }
                Access::ReadOnly => {}
            }
            let key = WorkerKey { job: job.id, agent: task.agent, lane: task.role.lane(), workspace };
            if !out.iter().any(|s| s.key == key) {
                let sha = job.visible_sha().filter(|_| task.access == Access::ReadOnly);
                let shows = sha.zip(self.project(job));
                let shows = shows.map(|(sha, p)| Shown { project: p.path.clone(), sha: sha.to_owned() });
                out.push(Start { key, task: task.id, access: task.access, shows });
            }
        }
        let readers = open.iter().any(|t| t.access == Access::ReadOnly && t.state == TaskState::Running);
        if wants_view
            && !readers
            && let Some(sha) = job.visible_sha()
        {
            self.intend_once(job, &Action::View { sha: sha.to_owned() })?;
        }
        Ok(out)
    }

    /// Whether a task, or the one it was made for, was asked for by the owner.
    fn is_for_owner(&self, task: &Task) -> Result<bool> {
        Ok(self.first_of(task)?.0 == Origin::Owner)
    }

    /// Who asked for the task in the first place, and who was asked.
    pub(super) fn first_of(&self, task: &Task) -> Result<(Origin, Role)> {
        let mut first = (task.origin, task.role);
        let mut parent = task.parent;
        while let Some(id) = parent {
            let task = tasks::load(self.c, id)?;
            (first, parent) = ((task.origin, task.role), task.parent);
        }
        Ok(first)
    }

    // ---- starting ---------------------------------------------------------------------

    /// Mark a task as running and write its prompt. `None` if it is not wanted
    /// any more.
    pub fn prepare(&mut self, start: &Start) -> Result<Option<Prepared>> {
        let task = tasks::load(self.c, start.task)?;
        let mut job = jobs::load(self.c, task.job)?;
        if task.state != TaskState::Queued || job.state.is_final() {
            return Ok(None);
        }
        if task.access == Access::Write && !self.facts(&job)?.plan_approved {
            tasks::set_state(self.c, task.id, TaskState::Stale, Some("the plan is not approved"))?;
            return Ok(None);
        }
        let skill = match skills::for_task(task.role, task.stage) {
            Some("plan") if job.mode == crate::domain::Mode::Research => Some("research"),
            name => name,
        };
        let is_course = task.origin != Origin::Owner;
        let skill = skill.filter(|_| is_course).map(|name| self.skill(&job, name)).transpose()?.flatten();
        let started_ms = now_ms();
        let inbox = tasks::unread(self.c, &task)?;
        let text = self.prompt(&job, &task, skill.as_ref().map(|s| s.body.as_str()), &inbox)?;
        tasks::mark_read(self.c, &inbox, task.id)?;
        tasks::started(self.c, task.id, &hash(text.contract))?;
        if task.access == Access::Write {
            tasks::add_author(self.c, job.id, task.agent)?;
            job.left_by = Some(task.id);
        }
        job.turns += 1;
        job.last_turn_ms = now_ms();
        if job.state == JobState::Queued {
            job.state = JobState::Running;
        }
        self.save(&mut job)?;
        self.note(&job, "turn", &format!("{} {}", task.id, task.who()))?;
        let session =
            tasks::session(self.c, job.id, task.agent, task.role.lane(), &start.key.workspace.to_string_lossy())?;
        Ok(Some(Prepared {
            prompt: text.prompt,
            preamble: text.preamble,
            session,
            label: format!("{} {}", job.id, task.who()),
            chat_id: job.chat_id,
            thread_id: job.thread_id,
            started_ms,
        }))
    }

    /// The provider's session of a worker, for the next turn or the next start
    /// of this service.
    pub fn session_is(&mut self, key: &WorkerKey, native_id: &str) -> Result<()> {
        tasks::save_session(self.c, key.job, key.agent, key.lane, &key.workspace.to_string_lossy(), native_id)
    }

    /// The same, if the one before could not be continued.
    pub fn session_lost(&mut self, key: &WorkerKey, native_id: &str) -> Result<()> {
        self.session_is(key, native_id)?;
        let job = jobs::load(self.c, key.job)?;
        self.note(&job, "new_session", key.agent.as_str())?;
        let name = key.agent.label();
        self.say(&job, &format!("{name} could not continue its earlier session and got a summary of the job instead."))
    }

    /// Something about a running turn that the owner should know.
    pub fn remark(&mut self, task: TaskId, text: &str) -> Result<()> {
        let task = tasks::load(self.c, task)?;
        let job = jobs::load(self.c, task.job)?;
        self.say(&job, &format!("{} {text}", task.agent.label()))
    }

    // ---- ending -----------------------------------------------------------------------

    /// A turn is over. `traces` are files that a reader changed although it was
    /// only allowed to read.
    pub fn turn_ended(
        &mut self,
        task: TaskId,
        started_ms: i64,
        result: Result<String, TurnError>,
        traces: &[String],
    ) -> Result<()> {
        let task = tasks::load(self.c, task)?;
        let mut job = jobs::load(self.c, task.job)?;
        match &result {
            Ok(_) => self.env.health.worked(task.agent),
            Err(e) => self.env.health.failed(task.agent, e),
        }
        if task.state != TaskState::Running || job.state.is_final() || job.state == JobState::Cancelling {
            if !task.state.is_over() {
                tasks::set_state(self.c, task.id, TaskState::Cancelled, None)?;
            }
            return self.settle_cancel(&mut job);
        }
        if !traces.is_empty() {
            job.view_sha = None;
            self.save(&mut job)?;
        }
        match result {
            Ok(_) if !traces.is_empty() => {
                let what = clip(&traces.join(", "), 300);
                let error = TurnError::new(ErrorKind::Agent, format!("it changed files it may only read: {what}"));
                self.failed(&mut job, &task, &error.sent(), started_ms)?;
            }
            Ok(text) => self.succeeded(&mut job, &task, &text)?,
            Err(error) => self.failed(&mut job, &task, &error, started_ms)?,
        }
        self.heed(&mut job)?;
        self.advance(&mut job)
    }

    fn succeeded(&mut self, job: &mut Job, task: &Task, text: &str) -> Result<()> {
        let reply = read_reply(text);
        let mut answers = vec![];
        for call in reply.calls {
            // These give something back that the agent wants to see.
            let is_question = !matches!(
                call,
                Ok(Call::ReportResult(_)
                    | Call::DelegateTask(_)
                    | Call::SendMessage(_)
                    | Call::ProposeTransition(_)
                    | Call::RequestApproval(_))
            );
            let result = match call {
                Ok(call) => self.call(job, task, call)?,
                Err(e) => Err(e),
            };
            match result {
                Ok(answer) if is_question => answers.push(answer),
                Ok(_) => {}
                Err(e) => answers.push(format!("Refused: {e}")),
            }
        }
        tasks::set_reply(self.c, task.id, &reply.text)?;
        let task = &tasks::load(self.c, task.id)?;
        let waits = tasks::children(self.c, task.id)?.iter().any(|t| !t.state.is_over()) || self.asks(job, task)?;
        let wanted = prompts::wanted(job, task);
        let is_missing = wanted.is_some() && task.report.as_ref().map(Report::kind) != wanted;
        // The result itself is shown instead, if there is one.
        if task.role == Role::Lead && (waits || wanted.is_none()) {
            self.speak(job, &task.who(), &reply.text)?;
        }
        if !answers.is_empty() {
            self.tell_task(task, tasks::CONTROLLER, &new_id(), &answers.join("\n\n"))?;
        }
        if waits {
            tasks::set_state(self.c, task.id, TaskState::Waiting, None)?;
            // Something it waits for may have ended while it was still running.
            return self.wake_if_free(&tasks::load(self.c, task.id)?);
        }
        if tasks::has_mail(self.c, task.id)? {
            return self.once_more(job, task);
        }
        if let Some(kind) = wanted.filter(|_| is_missing) {
            if task.nudged {
                return self.give_up(job, task, &format!("it did not hand in its {kind}"));
            }
            tasks::set_nudged(self.c, task.id)?;
            let text = format!(
                "Your turn ended without a result that counts. Hand it in with report_result, kind {kind}, or with the \
                 block at the end of your reply."
            );
            self.tell_task(task, tasks::CONTROLLER, &new_id(), &text)?;
            return self.once_more(job, task);
        }
        if task.access == Access::Write {
            tasks::set_state(self.c, task.id, TaskState::Waiting, None)?;
            return self.intend(job, &Action::Commit { task: task.id }, 0);
        }
        self.done(job, task)
    }

    fn once_more(&mut self, job: &mut Job, task: &Task) -> Result<()> {
        if task.turns >= MAX_TURNS {
            let why = format!("was not done after {MAX_TURNS} turns");
            return if task.access == Access::Write {
                self.look_behind(job, task, &why, false)
            } else {
                self.give_up(job, task, &why)
            };
        }
        tasks::requeue(self.c, task.id, 0, None)
    }

    /// A writer did not end properly. It may have changed files, so nobody
    /// starts over, or on something else, without looking. `again`: its trouble
    /// may have passed.
    fn look_behind(&mut self, job: &mut Job, task: &Task, why: &str, again: bool) -> Result<()> {
        tasks::set_state(self.c, task.id, TaskState::Waiting, Some(why))?;
        self.say(job, &format!("{} {why}. Looking at what it left behind.", task.agent.label()))?;
        self.intend(job, &Action::Inspect { task: task.id, again }, 0)
    }

    /// Whether the task waits for an answer of the owner.
    fn asks(&self, job: &Job, task: &Task) -> Result<bool> {
        let mut open = records::pending(self.c, job.id)?.into_iter();
        Ok(open.any(|a| a.gate == Gate::Decision && a.target["task"].as_i64() == Some(task.id.0)))
    }

    /// Continue a waiting task if nothing is left to wait for.
    pub(super) fn wake_if_free(&mut self, task: &Task) -> Result<()> {
        let job = jobs::load(self.c, task.job)?;
        let of_task = |a: &Action| a.task() == Some(task.id);
        let waits = task.state != TaskState::Waiting
            || tasks::children(self.c, task.id)?.iter().any(|t| !t.state.is_over())
            || self.asks(&job, task)?
            || self.open_actions(&job)?.iter().any(of_task)
            || self.is_interrupted(&job, task.id)?;
        if waits {
            return Ok(());
        }
        if task.access == Access::Write && task.error.is_some() {
            // It stopped in the middle, or its work could not be committed.
            return self.intend(&job, &Action::Inspect { task: task.id, again: true }, 0);
        }
        tasks::requeue(self.c, task.id, 0, None)
    }

    /// The task has done its part. Its result counts from now on.
    pub(super) fn done(&mut self, job: &mut Job, task: &Task) -> Result<()> {
        tasks::set_state(self.c, task.id, TaskState::Done, None)?;
        self.note(job, "task_done", &format!("{} {}", task.id, task.who()))?;
        if let Some(report) = &task.report {
            self.accept(job, task, report)?;
        }
        let reply = task.reply.as_deref().unwrap_or_default();
        match task.origin {
            Origin::Agent => self.answer_parent(task)?,
            Origin::Owner if task.role == Role::Advisor => {
                self.speak(job, &task.who(), reply)?;
                let body = format!(
                    "The owner asked {}:\n{}\n\nIt answered:\n{}",
                    task.agent.label(),
                    task.instructions,
                    prompts::data(task.agent.as_str(), &clip(reply, 4_000))
                );
                self.tell_lead(job, tasks::CONTROLLER, &format!("answer:{}", task.id), &body)?;
            }
            Origin::Workflow if matches!(task.role, Role::Planner | Role::Critic) => {
                self.overhear(job, &format!("{}:\n{}", task.who(), result_of(task)))?;
            }
            Origin::Owner | Origin::Workflow => {}
        }
        Ok(())
    }

    /// Turn a report into evidence for the workflow.
    fn accept(&mut self, job: &mut Job, task: &Task, report: &Report) -> Result<()> {
        let body = |value: serde_json::Value| value.to_string();
        let (kind, body, independent) = match report {
            Report::Plan(p) if task.role == Role::Lead => (records::PLAN, body(serde_json::to_value(p)?), true),
            Report::Research(r) if task.role == Role::Lead => (records::RESEARCH, body(serde_json::to_value(r)?), true),
            Report::PrText(t) => (records::PR_TEXT, body(serde_json::to_value(t)?), true),
            Report::Review(r) => {
                let kind = if task.role == Role::PlanReviewer { records::PLAN_REVIEW } else { records::CODE_REVIEW };
                let authors = self.authors_of(job, &task.revision)?;
                (kind, body(serde_json::to_value(r)?), !authors.contains(&task.agent))
            }
            // Only the audit the workflow asked for is evidence.
            Report::Audit(a) if task.role == Role::QualityAuditor && task.origin == Origin::Workflow => {
                // What it has to cover may have changed during the turn.
                if let Err(why) = self.fits(job, task, a)? {
                    self.note(job, "audit_refused", &why)?;
                    let sha = short(&task.revision);
                    return self.say(job, &format!("The audit of {sha} no longer fits and does not count: {why}"));
                }
                let authors = tasks::authors(self.c, job.id)?;
                (records::QUALITY_AUDIT, body(serde_json::to_value(a)?), !authors.contains(&task.agent))
            }
            Report::Plan(_) | Report::Research(_) | Report::Work(_) | Report::Audit(_) => return Ok(()),
        };
        let new = NewArtifact {
            job: job.id,
            kind,
            subject: &task.revision,
            creator: task.agent.as_str(),
            task: Some(task.id),
            independent,
            body: &body,
        };
        let revision = records::add_artifact(self.c, &new)?;
        if kind == job.plan_kind() {
            job.plan_rev = revision;
            self.save(job)?;
        }
        match kind {
            records::PLAN | records::RESEARCH => {
                let text = format!("{}\n\n{}", job.plan_subject(), render_report(report));
                self.speak_in_full(job, &task.who(), &text)
            }
            // Shown with the question whether it may be published.
            records::PR_TEXT => Ok(()),
            _ => self.speak(job, &task.who(), &render_report(report)),
        }
    }

    fn answer_parent(&mut self, task: &Task) -> Result<()> {
        let Some(parent) = task.parent.map(|id| tasks::load(self.c, id)).transpose()? else { return Ok(()) };
        let job = jobs::load(self.c, task.job)?;
        self.overhear(&job, &format!("{} answers {}:\n{}", task.who(), parent.who(), result_of(task)))?;
        let text = prompts::data(task.agent.as_str(), &result_of(task));
        self.tell_task(&parent, tasks::CONTROLLER, &format!("result:{}", task.id), &text)?;
        self.wake_if_free(&parent)
    }

    // ---- trouble ----------------------------------------------------------------------

    fn failed(&mut self, job: &mut Job, task: &Task, error: &TurnError, started_ms: i64) -> Result<()> {
        self.note(job, "turn_failed", &format!("{} {}: {error}", task.id, task.who()))?;
        tasks::clear_report(self.c, task.id)?;
        if !error.prompt_sent {
            tasks::unread_again(self.c, task.id, started_ms)?;
        }
        let why = match error.kind {
            ErrorKind::Auth => format!("{error} ({})", login_hint(task.agent)),
            _ => error.to_string(),
        };
        // It can go on with files of its own, if it saw the prompt only before.
        let goes_on = error.may_pass() && task.attempts < MAX_ATTEMPTS && task.turns < MAX_TURNS;
        if task.access == Access::Write && (error.prompt_sent || (task.turns > 1 && !goes_on)) {
            return self.look_behind(job, task, &why, error.may_pass());
        }
        if error.kind == ErrorKind::Cancelled {
            return tasks::requeue(self.c, task.id, 0, None);
        }
        self.again(job, task, &why, error.may_pass())
    }

    /// Try a task once more, with the same agent if its trouble may pass, or
    /// with another one.
    pub(super) fn again(&mut self, job: &mut Job, task: &Task, why: &str, same: bool) -> Result<()> {
        if task.turns >= MAX_TURNS {
            return self.give_up(job, task, why);
        }
        if same && task.attempts < MAX_ATTEMPTS {
            return tasks::requeue(self.c, task.id, 2_000 << task.attempts, Some(why));
        }
        if task.role == Role::Lead {
            let can_do_without = task.origin == Origin::Owner || task.stage == Stage::Pr;
            if can_do_without && self.next_lead(job).is_none() {
                return self.give_up(job, task, why);
            }
            // It is this task that has to go on, with whoever leads then.
            tasks::requeue(self.c, task.id, 0, Some(why))?;
            return self.fail_over(job, why);
        }
        let Some(other) = self.substitute(job, task)? else { return self.give_up(job, task, why) };
        self.say(job, &format!("{} {why}. {} takes over.", task.agent.label(), other.label()))?;
        self.note(job, "reassigned", &format!("{} to {other}", task.id))?;
        tasks::reassign(self.c, task.id, other, job.lead_epoch)?;
        tasks::requeue(self.c, task.id, 0, None)
    }

    fn substitute(&self, job: &Job, task: &Task) -> Result<Option<Agent>> {
        let parent = task.parent.map(|id| tasks::load(self.c, id)).transpose()?.map(|t| t.agent);
        let fits = |a: &Agent| *a != task.agent && Some(*a) != parent;
        Ok(match task.role {
            Role::Implementer => self.writers(job).into_iter().find(fits),
            Role::PlanReviewer | Role::CodeReviewer => {
                self.reviewer(job, &task.revision, Some(task.agent))?.filter(|a| fits(a))
            }
            Role::QualityAuditor => self.auditor(job, Some(task.agent))?.filter(|a| fits(a)),
            // The owner asked this one, and a council lives from different heads.
            Role::Advisor if task.origin == Origin::Owner => None,
            Role::Planner | Role::Critic | Role::Lead => None,
            Role::Advisor | Role::Tester => {
                self.eligible(job, &self.cfg().orchestration.reviewer_priority).into_iter().find(fits)
            }
        })
    }

    /// Nobody can do this task.
    fn give_up(&mut self, job: &mut Job, task: &Task, why: &str) -> Result<()> {
        tasks::set_state(self.c, task.id, TaskState::Failed, Some(why))?;
        self.note(job, "task_failed", &format!("{} {}: {why}", task.id, task.who()))?;
        match (task.origin, task.role) {
            (Origin::Agent, _) => self.answer_parent(&tasks::load(self.c, task.id)?),
            (Origin::Owner, _) => self.say(job, &format!("{} could not answer: {why}", task.who())),
            // The job gets along without it.
            (Origin::Workflow, Role::Lead) if task.stage == Stage::Pr => Ok(()),
            (Origin::Workflow, Role::Planner | Role::Critic) => {
                self.say(job, &format!("{} drops out: {why}", task.who()))?;
                let planners = tasks::of_job(self.c, job.id)?;
                let left = planners
                    .iter()
                    .filter(|t| t.role == Role::Planner && t.revision == task.revision && t.state != TaskState::Failed);
                if left.count() >= 2 {
                    return Ok(());
                }
                self.block(job, "fewer than two members of the council are left. /mode full goes on without one")
            }
            (Origin::Workflow, _) => {
                let list = self.availability(job);
                self.block(job, &format!("{} {why}\n{list}", task.who()))
            }
        }
    }

    /// Who would lead if the present lead could not.
    fn next_lead(&self, job: &Job) -> Option<Agent> {
        let ready = self.eligible(job, &self.cfg().orchestration.lead_priority);
        ready.into_iter().find(|a| Some(*a) != job.lead)
    }

    /// The lead cannot go on: the next one takes over where it was.
    pub(super) fn fail_over(&mut self, job: &mut Job, why: &str) -> Result<()> {
        let Some(next) = self.next_lead(job) else {
            let list = self.availability(job);
            return self.block(job, &format!("no agent can lead this job. {why}\n{list}"));
        };
        self.hand_over(job, next, why)
    }

    /// Change the lead. Calls of the former one are refused from now on.
    pub(super) fn hand_over(&mut self, job: &mut Job, next: Agent, why: &str) -> Result<()> {
        let former = job.lead.replace(next);
        // If it has led before, its old session knows nothing of what happened
        // since. A new one is told everything.
        tasks::forget_session(self.c, job.id, next, Role::Lead.lane())?;
        job.lead_epoch += 1;
        job.next_lead = None;
        self.save(job)?;
        for task in tasks::open(self.c, job.id)? {
            if task.role == Role::Lead && task.state != TaskState::Running {
                tasks::reassign(self.c, task.id, next, job.lead_epoch)?;
            }
        }
        self.note(job, "lead", &format!("{next}, epoch {}: {why}", job.lead_epoch))?;
        let former = former.map_or(String::new(), |a| format!("{}: {why}. ", a.label()));
        self.say(job, &format!("{former}{} leads this job now.", next.label()))
    }

    /// After a turn: carry out a wanted change of the lead, and let the lead
    /// read what the owner wrote meanwhile.
    pub(super) fn heed(&mut self, job: &mut Job) -> Result<()> {
        if job.state.is_final() || job.state == JobState::Cancelling {
            return Ok(());
        }
        let leads = |t: &Task| t.role == Role::Lead && t.state == TaskState::Running;
        let is_leading = tasks::open(self.c, job.id)?.iter().any(leads);
        if let Some(next) = job.next_lead.filter(|_| !is_leading) {
            if self.eligible(job, &[]).contains(&next) {
                self.hand_over(job, next, "you asked for a change")?;
            } else {
                job.next_lead = None;
                self.save(job)?;
                let state = self.env.health.describe(next);
                self.say(job, &format!("{} cannot take over: {state}", next.label()))?;
            }
        }
        if tasks::owner_waits(self.c, job.id)? { self.ask_lead(job) } else { Ok(()) }
    }

    /// Make sure the lead gets a turn to read its messages.
    pub(super) fn ask_lead(&mut self, job: &mut Job) -> Result<()> {
        let open = tasks::open(self.c, job.id)?;
        if open.iter().any(|t| t.role == Role::Lead && t.state != TaskState::Waiting) {
            return Ok(());
        }
        if job.work_dir.is_none() {
            return Ok(()); // the first task of the lead will read them
        }
        let agent = match (job.lead.filter(|a| self.env.health.is_ready(*a)), self.next_lead(job)) {
            (Some(lead), _) => lead,
            (None, Some(next)) => {
                let why = job.lead.map_or(String::new(), |a| self.env.health.describe(a));
                self.hand_over(job, next, &why)?;
                next
            }
            (None, None) => {
                let list = self.availability(job);
                return self.say(job, &format!("No agent can answer you right now.\n{list}"));
            }
        };
        let new = NewTask {
            job: job.id,
            parent: None,
            origin: Origin::Owner,
            key: &format!("owner:{}", new_id()),
            role: Role::Lead,
            agent,
            access: Access::ReadOnly,
            stage: job.stage,
            epoch: job.lead_epoch,
            revision: job.visible_sha().unwrap_or("nothing"),
            depth: 0,
            instructions: "The owner has written to you; see the new messages. Answer them shortly. If they change what \
                           this job has to do and there is a plan already, use propose_transition to go back to the \
                           plan. If the job is blocked, only the owner can let it go on, with /retry.",
            criteria: &[],
            inputs: &[],
            needs: &[],
        };
        tasks::create(self.c, &new)?;
        Ok(())
    }

    /// Let everything go on that waits for nothing any more.
    pub(super) fn wake_all(&mut self, job: &Job) -> Result<()> {
        for task in tasks::open(self.c, job.id)? {
            self.wake_if_free(&task)?;
        }
        Ok(())
    }

    // ---- stopping ---------------------------------------------------------------------

    pub(super) fn cancel(&mut self, job: &mut Job) -> Result<()> {
        if job.state.is_final() || job.state == JobState::Cancelling {
            return Ok(());
        }
        self.close_gates(job, Gate::ALL)?;
        job.state = JobState::Cancelling;
        job.reason = None;
        self.save(job)?;
        self.note(job, "cancelling", "")?;
        self.drop_all(job, TaskState::Cancelled)?;
        self.effects.push(Effect::Stop(job.id));
        self.settle_cancel(job)
    }

    /// The end of a cancellation, as soon as nothing runs any more.
    pub(super) fn settle_cancel(&mut self, job: &mut Job) -> Result<()> {
        let runs = tasks::open(self.c, job.id)?.iter().any(|t| t.state == TaskState::Running)
            || !records::open_actions(self.c, job.id)?.is_empty();
        if job.state != JobState::Cancelling || runs {
            return Ok(());
        }
        job.state = JobState::Cancelled;
        self.save(job)?;
        self.note(job, "cancelled", "")?;
        let kept = match (&job.head_sha, &job.work_dir) {
            (Some(_), Some(dir)) => format!(" Its work is kept on branch {} and in {dir}.", job.branch()),
            (None, Some(dir)) if job.project.is_some() => format!(" Its folder is kept in {dir}."),
            _ => String::new(),
        };
        let pr = job.pr_url.as_ref().filter(|_| job.merge_sha.is_none());
        let pr = pr.map_or(String::new(), |url| format!(" The pull request stays as it is: {url}"));
        self.say(job, &format!("🛑 Cancelled.{kept}{pr}"))?;
        self.effects.push(Effect::Close(job.id));
        Ok(())
    }

    /// A line for `/status`.
    pub(super) fn task_line(task: &Task) -> String {
        format!("{} {} ({}): {}", task.id, task.who(), task.state, clip(&first_line(&task.instructions), 80))
    }
}
