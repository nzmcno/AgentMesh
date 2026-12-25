//! What the calls of agents do. Job, agent and rights come from the running
//! turn, never from the arguments. The outer error is ours, the inner one is
//! for the agent.

use anyhow::Result;
use serde_json::{Value, json};
use std::fmt::Write;

use super::{Engine, gates::Want, prompts};
use crate::domain::evidence::Report;
use crate::domain::{Access, Agent, Gate, JobState, Role, Stage, TaskId, TaskState, clip, hash};
use crate::messaging::tools::{Call, Delegate, Note, Question, Transition};
use crate::policy;
use crate::skills::{Skill, Source};
use crate::storage::jobs::{self, Job};
use crate::storage::records::{self, PinnedSkill};
use crate::storage::tasks::{self, NewMessage, NewTask, Origin, Task};

/// Messages between the agents of one job. More than this is a conversation
/// that goes nowhere.
const MAX_MESSAGES: i64 = 100;
const MAX_TEXT: usize = 8_000;

type Answer = Result<String, String>;

impl Engine<'_> {
    /// A call during a turn.
    pub fn tool(&mut self, task: TaskId, tool: &str, arguments: Value) -> Result<Answer> {
        let call = match Call::parse(tool, arguments) {
            Ok(call) => call,
            Err(e) => return Ok(Err(e)),
        };
        let task = tasks::load(self.c, task)?;
        let mut job = jobs::load(self.c, task.job)?;
        self.call(&mut job, &task, call)
    }

    pub(super) fn call(&mut self, job: &mut Job, task: &Task, call: Call) -> Result<Answer> {
        if task.state != TaskState::Running || job.state.is_final() {
            return Ok(Err("your task is over".into()));
        }
        if task.role == Role::Lead && task.epoch != job.lead_epoch {
            return Ok(Err("another agent leads this job now".into()));
        }
        match call {
            Call::ListAgents(_) => Ok(Ok(self.list_agents(job))),
            Call::DelegateTask(d) => self.delegate(job, task, &d),
            Call::SendMessage(note) => self.send(job, task, &note),
            Call::GetTaskStatus(wanted) => {
                let found = wanted.task_id.parse().ok().map(|id| tasks::find(self.c, job.id, id)).transpose()?;
                Ok(found.flatten().map(|t| result_of(&t)).ok_or_else(|| "this job has no such task".into()))
            }
            Call::ReadInbox(_) => {
                let mail = tasks::unread(self.c, task)?;
                tasks::mark_read(self.c, &mail, task.id)?;
                let lines: Vec<String> = mail.iter().map(|m| prompts::data(&m.source, &m.body)).collect();
                Ok(Ok(if lines.is_empty() { "Nothing new.".into() } else { lines.join("\n\n") }))
            }
            Call::ReportResult(report) => self.take_report(job, task, &report),
            Call::ProposeTransition(wish) => self.propose(job, task, &wish),
            Call::RequestApproval(question) => self.ask_owner(job, task, &question),
            Call::ListSkills(_) => Ok(Ok(self.skill_list(job)?)),
            Call::LoadSkill(wanted) => Ok(self.skill(job, &wanted.name)?.map(|s| s.body).ok_or_else(|| {
                "there is no such skill, or the owner has not approved it; list_skills shows all".into()
            })),
        }
    }

    fn list_agents(&self, job: &Job) -> String {
        let mut out = String::new();
        for agent in Agent::ALL.iter().filter(|a| self.is_allowed(job, **a)) {
            let settings = self.cfg().agents.get(agent);
            let writes = if settings.is_some_and(|s| s.can_write) { "read and write" } else { "read only" };
            let lead = if job.lead == Some(*agent) { ", leads this job" } else { "" };
            let _ = writeln!(out, "{agent}: {}; {writes}{lead}", self.env.health.describe(*agent));
        }
        out
    }

    fn delegate(&mut self, job: &Job, task: &Task, d: &Delegate) -> Result<Answer> {
        let o = &self.cfg().orchestration;
        let refuse = |why: &str| Ok(Err(why.to_owned()));
        if d.instructions.trim().is_empty() || d.instructions.chars().count() > MAX_TEXT {
            return refuse("instructions must have between 1 and 8000 characters");
        }
        if d.acceptance_criteria.len() > 20 || d.acceptance_criteria.iter().any(|c| c.chars().count() > 500) {
            return refuse("at most 20 acceptance_criteria of 500 characters");
        }
        if d.target == task.agent {
            return refuse("you cannot give a task to yourself");
        }
        if d.role == Role::Lead {
            return refuse("there is only one lead");
        }
        if d.role == Role::QualityAuditor {
            return refuse("the runtime asks for the audit when the commit is reviewed and tested");
        }
        if !self.is_allowed(job, d.target) || !self.env.health.is_ready(d.target) {
            return Ok(Err(format!("{} cannot work here now: {}", d.target, self.env.health.describe(d.target))));
        }
        if (d.role == Role::Implementer) != (d.access == Access::Write) {
            return refuse("exactly the role implementer has write access");
        }
        if d.access == Access::Write {
            if task.role != Role::Lead {
                return refuse("only the lead can let somebody change files");
            }
            if matches!(job.state, JobState::Blocked | JobState::WaitingApproval) {
                return refuse("the job stands still; only the owner can let it go on, with /retry or an answer");
            }
            let facts = self.facts(job)?;
            if !matches!(job.stage, Stage::Implement | Stage::Repair) || !facts.plan_approved {
                return refuse(
                    "nothing may be changed at this stage; the runtime starts the work when the plan is approved",
                );
            }
            if !self.writers(job).contains(&d.target) {
                return refuse("this agent may not change files");
            }
        }
        if task.depth >= o.max_delegation_depth {
            return refuse("this is the deepest level of delegation; do it yourself or report what is missing");
        }
        for subject in &d.input_artifacts {
            if self.named(job, subject)?.is_empty() {
                return Ok(Err(format!("there is no artifact {subject:?}")));
            }
        }
        let mut needs = vec![];
        for id in &d.depends_on {
            let Some(first) = id.parse().ok().map(|id| tasks::find(self.c, job.id, id)).transpose()?.flatten() else {
                return Ok(Err(format!("this job has no task {id}")));
            };
            if tasks::waits_for(self.c, first.id, task.id)? {
                return Ok(Err(format!("{id} waits for you, so nothing can wait for {id} and you at once")));
            }
            needs.push(first.id);
        }

        // The same request twice gives the same task, another one with the same
        // key is a mistake.
        let content = format!("{}|{}|{}|{:?}", d.target, d.role, d.instructions, d.depends_on);
        let key = format!("agent:{}:{}", task.id, d.idempotency_key.as_deref().unwrap_or(&hash(&content)));
        let is_review = matches!(d.role, Role::PlanReviewer | Role::CodeReviewer);
        let revision = match d.role {
            Role::PlanReviewer if job.plan_rev > 0 => job.plan_subject(),
            Role::Implementer => job.round(),
            Role::PlanReviewer => "a draft".into(),
            _ => job.visible_sha().unwrap_or("nothing").to_owned(),
        };
        let new = NewTask {
            job: job.id,
            parent: Some(task.id),
            origin: Origin::Agent,
            key: &key,
            role: d.role,
            agent: d.target,
            access: d.access,
            stage: if d.access == Access::Write || is_review { job.stage } else { task.stage },
            epoch: job.lead_epoch,
            revision: &revision,
            depth: task.depth + 1,
            instructions: &d.instructions,
            criteria: &d.acceptance_criteria,
            inputs: &d.input_artifacts,
            needs: &needs,
        };
        let is_new = tasks::by_key(self.c, job.id, &key)?.is_none();
        if is_new && tasks::count_by_agents(self.c, job.id)? >= o.max_child_tasks {
            return refuse("this job has used up its tasks; go on with what you have");
        }
        let (child, _) = tasks::create(self.c, &new)?;
        if child.agent != d.target || child.role != d.role || child.instructions != d.instructions {
            return refuse("you used this idempotency_key for another task");
        }
        if is_new {
            self.note(job, "delegated", &format!("{} to {} as {}", task.id, child.id, child.who()))?;
            self.say(
                job,
                &format!("{} asks {}: {}", task.agent.label(), child.who(), clip(&first_line(&d.instructions), 200)),
            )?;
            self.overhear(job, &format!("{} → {} ({}):\n{}", task.who(), child.who(), child.id, d.instructions))?;
        }
        Ok(Ok(format!("{} is created. End your turn to wait for it; its result comes to you as a message.", child.id)))
    }

    fn send(&mut self, job: &Job, task: &Task, note: &Note) -> Result<Answer> {
        if note.text.trim().is_empty() || note.text.chars().count() > MAX_TEXT {
            return Ok(Err("text must have between 1 and 8000 characters".into()));
        }
        let to = note.to.to_lowercase();
        let agent = Agent::parse(&to);
        if agent.is_none() && to != tasks::LEAD && to != tasks::OWNER {
            return Ok(Err(format!("there is no {:?}; write to an agent, lead or owner", note.to)));
        }
        if agent == Some(task.agent) {
            return Ok(Err("that is you".into()));
        }
        if agent.is_some_and(|a| !self.is_allowed(job, a)) {
            return Ok(Err(format!("{to} does not take part in this job")));
        }
        if tasks::count_messages(self.c, job.id)? >= MAX_MESSAGES {
            return Ok(Err("this job has used up its messages; hand in your result instead".into()));
        }
        let key =
            format!("{}:{}", task.id, note.idempotency_key.as_deref().unwrap_or(&hash(&format!("{to}|{}", note.text))));
        let (source, body) = (task.agent.as_str(), note.text.trim());
        let new = NewMessage { job: job.id, source, target: &to, task: None, key: &key, body };
        if !tasks::send(self.c, &new)? {
            let same = tasks::body_of(self.c, job.id, &key)?.as_deref() == Some(body);
            let answer =
                if same { Ok("Already sent.".into()) } else { Err("you used this idempotency_key before".into()) };
            return Ok(answer);
        }
        if to == tasks::OWNER {
            self.speak(job, &task.who(), body)?;
            return Ok(Ok("Shown to the owner.".into()));
        }
        self.overhear(job, &format!("{} → {to}:\n{body}", task.who()))?;
        let reads = |t: &Task| Some(t.agent) == agent || (to == tasks::LEAD && t.role == Role::Lead);
        Ok(Ok(if tasks::open(self.c, job.id)?.iter().any(reads) {
            "Sent.".into()
        } else {
            format!("Stored, but {to} has nothing to do right now. Use delegate_task if you need an answer.")
        }))
    }

    fn take_report(&mut self, job: &Job, task: &Task, report: &Report) -> Result<Answer> {
        if let Err(why) = report.check() {
            return Ok(Err(why));
        }
        let wanted = prompts::wanted(job, task);
        if report.kind() != "work" && wanted != Some(report.kind()) {
            let expected = wanted.map_or("your task needs no structured result besides work".into(), |k| {
                format!("your task needs kind {k}")
            });
            return Ok(Err(format!("{expected}, not {}", report.kind())));
        }
        if matches!(report, Report::Plan(_) | Report::PrText(_))
            && let Some(why) = policy::unreadable(&render_report(report))
        {
            return Ok(Err(why));
        }
        if let Report::Review(review) = report
            && review.reviewed != task.revision
        {
            return Ok(Err(format!("you were asked to review {:?}, not {:?}", task.revision, review.reviewed)));
        }
        if let Report::Audit(audit) = report
            && let Err(why) = self.fits(job, task, audit)?
        {
            return Ok(Err(why));
        }
        tasks::set_report(self.c, task.id, report)?;
        Ok(Ok("Recorded. It counts when your turn ends.".into()))
    }

    fn propose(&mut self, job: &mut Job, task: &Task, wish: &Transition) -> Result<Answer> {
        if task.role != Role::Lead {
            return Ok(Err("only the lead can propose this".into()));
        }
        if wish.to != Stage::Plan {
            return Ok(Err(
                "the runtime goes on by itself as soon as the evidence is there; only plan can be proposed".into(),
            ));
        }
        if job.plan_rev == 0 || job.stage == Stage::Plan {
            return Ok(Err("the job is at the plan already".into()));
        }
        if job.stage == Stage::Merge || job.merge_sha.is_some() {
            return Ok(Err("it is too late for that".into()));
        }
        if job.plan_rounds >= self.cfg().orchestration.max_plan_rounds && task.origin != Origin::Owner {
            return Ok(Err(
                "there were too many versions of the plan already; ask the owner with request_approval".into()
            ));
        }
        let reason = wish.reason.trim();
        if reason.is_empty() || reason.chars().count() > MAX_TEXT {
            return Ok(Err("reason must have between 1 and 8000 characters".into()));
        }
        job.replan = Some(prompts::data(task.agent.as_str(), reason));
        if job.state == JobState::WaitingApproval {
            self.unblock(job);
        }
        self.save(job)?;
        self.say(job, &format!("{} wants to change the plan: {}", task.agent.label(), clip(reason, 500)))?;
        Ok(Ok("The job goes back to the plan when your turn and other running work have ended.".into()))
    }

    fn ask_owner(&mut self, job: &Job, task: &Task, q: &Question) -> Result<Answer> {
        if task.role != Role::Lead {
            return Ok(Err("only the lead can ask the owner; send a message to the lead".into()));
        }
        let short_enough = |s: &String| !s.trim().is_empty() && s.chars().count() <= 40;
        if q.question.trim().is_empty() || q.question.chars().count() > 2_000 {
            return Ok(Err("question must have between 1 and 2000 characters".into()));
        }
        if !(2..=4).contains(&q.options.len()) || !q.options.iter().all(short_enough) {
            return Ok(Err("options: two to four answers of at most 40 characters".into()));
        }
        if records::pending(self.c, job.id)?.iter().any(|a| a.gate == Gate::Decision) {
            return Ok(Err("the owner has not answered your last question yet".into()));
        }
        let target = json!({ "task": task.id, "question": q.question, "options": q.options });
        let numbers: Vec<String> = (0..q.options.len()).map(|i| i.to_string()).collect();
        let choices: Vec<(&str, &str)> =
            numbers.iter().map(String::as_str).zip(q.options.iter().map(String::as_str)).collect();
        let text = format!("{} asks:\n\n{}\n\nTap an answer, or write one here.", task.who(), q.question.trim());
        self.question(job, Gate::Decision, &target, &text, &choices)?;
        Ok(Ok("The owner is asked. End your turn; the answer comes to you as a message.".into()))
    }

    // ---- skills ---------------------------------------------------------------------

    /// Skills that count for this job, by name.
    pub(super) fn skills_of(&self, job: &Job) -> Result<Vec<&Skill>> {
        let found = self.skills.of(job.project.as_deref());
        let mut chosen = found.choose(|_| false);
        for skill in found.skills.iter().filter(|s| s.source == Source::Project) {
            let project = job.project.as_deref().unwrap_or_default();
            if records::is_trusted_skill(self.c, project, &skill.name, &skill.hash)? {
                chosen.insert(&skill.name, skill);
            }
        }
        Ok(chosen.into_values().collect())
    }

    fn skill_list(&self, job: &Job) -> Result<String> {
        let lines: Vec<String> =
            self.skills_of(job)?.iter().map(|s| format!("{}: {}", s.name, s.description)).collect();
        Ok(lines.join("\n"))
    }

    /// The text of a skill, the same for the whole job.
    pub(super) fn skill(&self, job: &Job, name: &str) -> Result<Option<PinnedSkill>> {
        if let Some(pinned) = records::pinned_skill(self.c, job.id, name)? {
            return Ok(Some(pinned));
        }
        let Some(skill) = self.skills_of(job)?.into_iter().find(|s| s.name == name) else { return Ok(None) };
        let pinned = PinnedSkill {
            name: name.to_owned(),
            source: skill.source.label().to_owned(),
            hash: skill.hash.clone(),
            body: skill.body.clone(),
        };
        records::pin_skill(self.c, job.id, &pinned)?;
        self.note(job, "skill", &format!("{name} {} {}", pinned.source, pinned.hash))?;
        Ok(Some(pinned))
    }

    /// The owner wants the plan or the code to change, in words for later.
    pub(super) fn wish(&mut self, job: &mut Job, words: &str) -> Result<bool> {
        let what = match (&job.replan, &job.rework) {
            (Some(w), _) if w.is_empty() => Want::Plan,
            (_, Some(w)) if w.is_empty() => Want::Code,
            _ => return Ok(false),
        };
        self.want_changes(job, words, what)?;
        Ok(true)
    }
}

pub(super) fn first_line(text: &str) -> String {
    text.trim().lines().next().unwrap_or_default().to_owned()
}

/// What is known about a task, for other agents.
pub(super) fn result_of(task: &Task) -> String {
    let result = match (&task.report, &task.reply) {
        (Some(report), _) => render_report(report),
        (None, Some(reply)) => reply.clone(),
        (None, None) => String::new(),
    };
    let error = task.error.as_deref().filter(|_| task.state != TaskState::Done);
    let error = error.map(|e| format!("\nLast error: {e}")).unwrap_or_default();
    format!("{} ({}) is {}.{error}\n{}", task.id, task.who(), task.state, clip(&result, 12_000))
}

pub(super) fn render_report(report: &Report) -> String {
    match report {
        Report::Plan(p) => p.render(),
        Report::Review(r) => r.render(),
        Report::Research(r) => r.render(),
        Report::Work(w) if w.known_issues.is_empty() => w.summary.clone(),
        Report::Work(w) => format!("{}\n\nKnown issues:\n- {}", w.summary, w.known_issues.join("\n- ")),
        Report::PrText(t) => format!("{}\n\n{}", t.title, t.body),
        Report::Audit(a) => a.render(),
    }
}
