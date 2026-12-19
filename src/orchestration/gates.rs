//! Questions to the owner: what exactly is asked, and what follows from each
//! answer. An answer counts once, only for what was asked, and only as long as
//! that has not changed.

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::{Effect, Engine, actions::Action, prompts};
use crate::domain::evidence::Review;
use crate::domain::workflow::audit_required;
use crate::domain::{
    Agent, Completion, Gate, GateState, JobId, JobState, Stage, TaskId, TaskState, clip, millis, now_ms, short,
};
use crate::policy::{self, CANCEL, CHANGE, ENOUGH, NO, YES};
use crate::storage::jobs::{self, Job, Topic};
use crate::storage::outbox::{Button, To};
use crate::storage::records::{self, Approval, NewApproval};
use crate::storage::tasks;

/// Under which key the message with the buttons is found again.
pub fn post_key(approval: &str) -> String {
    format!("gate:{approval}")
}

/// What a person types for `/approve`, the start of the id.
fn code(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

impl Engine<'_> {
    /// What an approval of `gate` would be about right now. An approval counts
    /// only for the very same value.
    pub(super) fn target(&self, job: &Job, gate: Gate) -> Result<Option<Value>> {
        // In a supervised job, also the evidence the audit saw.
        let audit = if audit_required(job.mode) { self.quality_subject(job)? } else { None };
        let change = |job: &Job| -> Option<Value> {
            let project = self.project(job)?;
            let mut target = json!({
                "sha": job.head_sha.as_ref()?, "branch": job.branch(), "base": project.base_branch,
                "repo": project.github.as_ref()?,
            });
            if let Some(subject) = &audit {
                target["audit"] = json!(subject);
            }
            Some(target)
        };
        Ok(match gate {
            Gate::Plan => {
                let plan = records::latest(self.c, job.id, job.plan_kind(), Some(&job.plan_subject()))?;
                plan.map(|p| json!({ "plan": p.subject, "hash": p.hash }))
            }
            Gate::Review if job.stage == Stage::QualityAudit => self.quality_subject(job)?.map(|s| audit_target(&s)),
            Gate::Review => {
                let on_plan = matches!(job.stage, Stage::Plan | Stage::PlanReview);
                let subject = if on_plan { Some(job.plan_subject()) } else { job.head_sha.clone() };
                subject.map(|s| review_target(&s))
            }
            // It also publishes a text that an agent wrote.
            Gate::PushPr => {
                let (title, words) = self.pr_words(job)?;
                let text = crate::domain::hash(&format!("{title}\n{words}"));
                change(job).map(|mut target| {
                    target["text"] = json!(text);
                    target
                })
            }
            Gate::Merge => change(job).zip(job.pr_number).map(|(mut target, pr)| {
                target["pr"] = json!(pr);
                target
            }),
            Gate::Reopen
            | Gate::Interrupted
            | Gate::Decision
            | Gate::Project
            | Gate::Topic
            | Gate::Skill
            | Gate::Permission => None,
        })
    }

    /// Whether the owner has approved what is there now.
    pub(super) fn is_approved(&self, job: &Job, gate: Gate) -> Result<bool> {
        match self.target(job, gate)? {
            Some(target) => records::is_approved(self.c, job.id, gate, &target),
            None => Ok(false),
        }
    }

    /// Ask a question with buttons in the topic of the job.
    pub(super) fn question(
        &mut self,
        job: &Job,
        gate: Gate,
        target: &Value,
        text: &str,
        choices: &[(&str, &str)],
    ) -> Result<String> {
        let hours = i64::from(self.cfg().security.approval_hours);
        let new = NewApproval {
            job: Some(job.id),
            chat_id: job.chat_id,
            thread_id: job.thread_id,
            gate,
            stage: Some(job.stage),
            target,
            expires_ms: now_ms() + hours * 3_600_000,
        };
        let id = records::ask(self.c, &new)?;
        // Agents wrote parts of it.
        let text = policy::visible(text);
        let text = format!("🔔 {text}\n\nCode {}, open for {hours} h.", code(&id));
        let buttons = buttons(&id, choices);
        if gate == Gate::Topic {
            // It is about the missing topic, so it cannot wait for one.
            self.post_as(&post_key(&id), None, job.chat_id, To::General, &format!("{}: {text}", job.id), &buttons)?;
        } else {
            self.post_as(&post_key(&id), Some(job), job.chat_id, To::Job, &text, &buttons)?;
        }
        Ok(id)
    }

    /// The same for a question that does not belong to the topic of a job.
    pub(super) fn question_in(
        &mut self,
        (chat_id, thread_id): (i64, Option<i32>),
        gate: Gate,
        target: &Value,
        text: &str,
        choices: &[(&str, &str)],
    ) -> Result<()> {
        let expires_ms = now_ms() + i64::from(self.cfg().security.approval_hours) * 3_600_000;
        let new = NewApproval { job: None, chat_id, thread_id, gate, stage: None, target, expires_ms };
        let id = records::ask(self.c, &new)?;
        let to = thread_id.map_or(To::General, To::Thread);
        self.post_as(&post_key(&id), None, chat_id, to, &format!("🔔 {text}"), &buttons(&id, choices))
    }

    /// Stop at a gate of the workflow until the owner has decided.
    pub(super) fn ask(&mut self, job: &mut Job, gate: Gate) -> Result<()> {
        let target = self.target(job, gate)?.with_context(|| format!("nothing to approve at {gate}"))?;
        let hash = crate::domain::hash(&target.to_string());
        self.await_owner(job)?;
        let open = records::pending(self.c, job.id)?;
        if open.iter().any(|a| a.gate == gate && a.hash == hash) {
            return Ok(());
        }
        self.close_gates(job, &[gate])?;
        let text = match gate {
            Gate::Plan => format!("Approve {}? Nothing is changed before that.", job.plan_subject()),
            Gate::Review if job.stage == Stage::QualityAudit => self.audit_question(job)?,
            Gate::Review => self.review_question(job)?,
            Gate::PushPr => self.push_question(job)?,
            Gate::Merge => self.merge_question(job)?,
            other => format!("{other}?"),
        };
        self.note(job, "asked", &format!("{gate} {target}"))?;
        self.question(job, gate, &target, &text, policy::choices(gate))?;
        Ok(())
    }

    fn review_question(&self, job: &Job) -> Result<String> {
        let kind = if job.stage == Stage::PlanReview { records::PLAN_REVIEW } else { records::CODE_REVIEW };
        let last = records::artifacts(self.c, job.id, kind)?.pop();
        let who = last.as_ref().and_then(records::creator).map_or("the author", Agent::label);
        let passes = last.as_ref().is_some_and(|a| a.parse::<Review>().is_ok_and(|r| r.passes()));
        let weak = format!("Only {who} could review this, and {who} wrote it.");
        let is_weak = last.is_some_and(|review| !review.independent);
        Ok(match (is_weak, passes) {
            (true, true) => format!("{weak} That is weaker than a review by another agent. Accept it?"),
            (true, false) => {
                format!(
                    "{weak} Even so, the review still has findings. Accept the work as it is, or try another round?"
                )
            }
            (false, _) => "The review still has findings. Accept the work as it is, or try another round?".into(),
        })
    }

    fn push_question(&self, job: &Job) -> Result<String> {
        let project = self.project(job).context("the project is gone")?;
        let sha = job.head_sha.as_deref().unwrap_or_default();
        let (title, words) = self.pr_words(job)?;
        let mut text = format!(
            "Push {} to {} and open a pull request to {}?\n\nBranch: {}\n\n{}\n\nThis would be published, with the \
             results above below it:\n\n{title}\n\n{words}",
            short(sha),
            project.github.as_deref().unwrap_or("?"),
            project.base_branch,
            job.branch(),
            self.evidence(job)?
        );
        let found = records::checks_for(self.c, job.id, sha)?;
        if let Some(run) = found.iter().find(|r| r.name == crate::verification::checks::CREDENTIALS && !r.passed()) {
            text = format!("⚠️ {}\n\n{text}", run.tail);
        }
        Ok(text)
    }

    fn merge_question(&self, job: &Job) -> Result<String> {
        let project = self.project(job).context("the project is gone")?;
        let ci = records::latest(self.c, job.id, records::CI, job.pushed_sha.as_deref())?;
        Ok(format!(
            "Merge pull request {} with commit {} into {}?\n{}\n\n{}\nCI: {}\n\nIt is merged only if GitHub still shows \
             this commit, green and mergeable.",
            job.pr_number.unwrap_or_default(),
            short(job.pushed_sha.as_deref().unwrap_or_default()),
            project.base_branch,
            job.pr_url.as_deref().unwrap_or_default(),
            self.evidence(job)?,
            ci.map_or("no result".into(), |a| clip(&a.body, 300)),
        ))
    }

    // ---- answers ------------------------------------------------------------------

    /// Take an answer. The text is shown to the one who gave it.
    pub fn decide(&mut self, approval: &Approval, choice: &str, by: u64, words: &str) -> Result<String> {
        const STALE: &str = "This question is no longer open.";
        if approval.state != GateState::Pending {
            return Ok(STALE.into());
        }
        let Some(label) = label(approval, choice) else { return Ok("That is not one of the choices.".into()) };
        if approval.expires_ms <= now_ms() {
            self.expire(approval)?;
            return Ok("This question has expired. /retry asks again.".into());
        }
        let mut job = approval.job.map(|id| jobs::load(self.c, id)).transpose()?;
        if let Some(job) = &job {
            let of_agent = approval.gate == Gate::Permission;
            let is_step = is_step(approval.gate);
            if job.state == JobState::Paused && !of_agent && approval.gate != Gate::Topic && choice != CANCEL {
                return Ok(format!("{} is paused. /resume first.", job.id));
            }
            let now = self.target(job, approval.gate)?.map(|t| crate::domain::hash(&t.to_string()));
            let moved = now.is_some_and(|hash| hash != approval.hash)
                || approval.stage.is_some_and(|stage| !of_agent && is_step && stage != job.stage);
            if moved {
                records::decide(self.c, &approval.id, GateState::Superseded, None, Some(by))?;
                self.settle(&approval.id, "Something has changed since. Not used.")?;
                return Ok("Something has changed since this was asked.".into());
            }
        }
        let state = if choice == YES || approval.gate == Gate::Decision || approval.gate == Gate::Project {
            GateState::Approved
        } else {
            GateState::Rejected
        };
        if !records::decide(self.c, &approval.id, state, Some(choice), Some(by))? {
            return Ok(STALE.into());
        }
        self.settle(&approval.id, &format!("→ {label}"))?;
        if let Some(job) = &job {
            self.note(job, "decided", &format!("{} {choice} by {by}: {}", approval.gate, approval.target))?;
        }
        match (&mut job, choice) {
            (Some(job), CANCEL) => self.cancel(job)?,
            (Some(job), _) => self.follow(job, approval, choice, words)?,
            (None, _) => self.follow_general(approval, choice)?,
        }
        Ok(label)
    }

    fn follow(&mut self, job: &mut Job, approval: &Approval, choice: &str, words: &str) -> Result<()> {
        let target = &approval.target;
        match (approval.gate, choice) {
            (Gate::Permission, _) => {
                self.effects.push(Effect::Permission { id: approval.id.clone(), allow: choice == YES });
                return Ok(());
            }
            (Gate::Plan, CHANGE) => return self.want_changes(job, words, Want::Plan),
            (Gate::PushPr | Gate::Merge, CHANGE) => return self.want_changes(job, words, Want::Code),
            (Gate::PushPr, ENOUGH) => job.completion = Completion::LocalOnly,
            (Gate::Merge, ENOUGH) => job.completion = Completion::PrOnly,
            (Gate::Review, NO) => {
                if !words.trim().is_empty() {
                    self.tell_lead(job, tasks::OWNER, &approval.id, words)?;
                }
                return self.retry(job);
            }
            (Gate::Decision, _) => {
                let answer = target["options"][choice.parse::<usize>().unwrap_or(0)].as_str().unwrap_or(choice);
                let question = target["question"].as_str().unwrap_or_default();
                let body = format!(
                    "The question:\n{}\nThe owner chose this answer:\n{}",
                    prompts::data("the lead", question),
                    prompts::data("the lead", answer)
                );
                self.tell_lead(job, tasks::OWNER, &approval.id, &body)?;
                // It says nothing about what else the job may be waiting for.
                return self.wake(job, target["task"].as_i64().map(TaskId));
            }
            (Gate::Interrupted, _) => {
                let Some(task) = target["task"].as_i64().map(TaskId) else { return Ok(()) };
                let task = tasks::load(self.c, task)?;
                // Before the rest, which can find a new reason to stop.
                self.answered(job)?;
                if choice == YES {
                    self.go_on(job, &task)?;
                } else {
                    self.intend(job, &Action::Discard { task: task.id }, 0)?;
                }
                return self.advance(job);
            }
            (Gate::Reopen, YES) => {
                let text = target["text"].as_str().unwrap_or_default();
                return self.reopen(job, text);
            }
            (Gate::Reopen, _) => return Ok(()),
            (Gate::Topic, YES) => {
                job.topic = Topic::Pending;
                self.save(job)?;
                return self.want_topic(job);
            }
            (Gate::Topic, _) => return Ok(()),
            _ => {}
        }
        self.answered(job)?;
        self.advance(job)
    }

    fn answered(&self, job: &mut Job) -> Result<()> {
        if matches!(job.state, JobState::WaitingApproval | JobState::Blocked) {
            self.unblock(job);
        }
        self.save(job)
    }

    fn follow_general(&mut self, approval: &Approval, choice: &str) -> Result<()> {
        let target = &approval.target;
        match approval.gate {
            Gate::Project => {
                let project = target["options"][choice.parse::<usize>().unwrap_or(usize::MAX)].as_str();
                let mode = target["mode"].as_str().and_then(crate::domain::Mode::parse);
                let text = target["text"].as_str().unwrap_or_default();
                self.new_job(approval.chat_id, project, mode, text)
            }
            Gate::Skill if choice == YES => {
                let field = |name: &str| target[name].as_str().unwrap_or_default();
                records::trust_skill(self.c, field("project"), field("name"), field("hash"))
            }
            _ => Ok(()),
        }
    }

    /// The owner wants something else. Without words we wait for them.
    pub(super) fn want_changes(&mut self, job: &mut Job, words: &str, what: Want) -> Result<()> {
        let slot = match what {
            Want::Plan => &mut job.replan,
            Want::Code => &mut job.rework,
        };
        *slot = Some(words.trim().to_owned());
        if words.trim().is_empty() {
            job.state = JobState::Blocked;
            job.reason = Some("waiting for you to say what should change".into());
            self.save(job)?;
            return self.say(job, "Write here what should change.");
        }
        self.unblock(job);
        self.save(job)?;
        self.advance(job)
    }

    pub(super) fn unblock(&self, job: &mut Job) {
        job.reason = None;
        job.forget_open_wishes();
        if job.state == JobState::Paused {
            job.resume_state = Some(JobState::Running);
        } else {
            job.state = JobState::Running;
        }
    }

    /// Go on with a task that waited for an answer.
    fn wake(&mut self, job: &mut Job, task: Option<TaskId>) -> Result<()> {
        if let Some(task) = task.map(|id| tasks::load(self.c, id)).transpose()? {
            if task.state == TaskState::Waiting {
                self.wake_if_free(&task)
            } else if task.state.is_over() {
                self.ask_lead(job)
            } else {
                Ok(())
            }
        } else {
            self.ask_lead(job)
        }
    }

    pub fn expire(&mut self, approval: &Approval) -> Result<()> {
        if !records::decide(self.c, &approval.id, GateState::Expired, None, None)? {
            return Ok(());
        }
        self.settle(&approval.id, "Expired.")?;
        if approval.gate == Gate::Permission {
            self.effects.push(Effect::Permission { id: approval.id.clone(), allow: false });
            return Ok(());
        }
        let Some(id) = approval.job else { return Ok(()) };
        let mut job = jobs::load(self.c, id)?;
        if job.state.is_final() || job.state == JobState::Cancelling {
            return Ok(());
        }
        match approval.gate {
            // The lead decides, as far as it may. What else the job waits for is
            // another matter.
            Gate::Decision => {
                let question = approval.target["question"].as_str().unwrap_or_default();
                let body = format!(
                    "The owner did not answer this question in time:\n{}\nChoose the safest way yourself, say so in \
                     your result, and do not ask the same again.",
                    prompts::data("the lead", question)
                );
                self.tell_lead(&job, tasks::CONTROLLER, &approval.id, &body)?;
                self.wake(&mut job, approval.target["task"].as_i64().map(TaskId))
            }
            Gate::Topic => {
                let text = format!(
                    "it has no topic. /retry {id} creates another one, and /bind {id} takes the topic where you write it"
                );
                self.stays_without_topic(&mut job, &text)
            }
            Gate::Plan | Gate::Review | Gate::PushPr | Gate::Merge if job.state == JobState::WaitingApproval => {
                self.block(&mut job, "you did not answer in time. /retry asks again")
            }
            // A writer waits for this, whatever else the job does meanwhile.
            Gate::Interrupted if !matches!(job.state, JobState::Paused | JobState::Blocked) => {
                self.block(&mut job, "you did not answer in time. /retry asks again")
            }
            _ => Ok(()),
        }
    }

    pub fn expire_old(&mut self) -> Result<()> {
        for approval in records::expired(self.c, now_ms())? {
            let Some(job) = approval.job else {
                self.expire(&approval)?;
                continue;
            };
            if self.apart(job, None, |e| e.expire(&approval))?.is_none() {
                // Otherwise the same would happen again and again.
                records::decide(self.c, &approval.id, GateState::Expired, None, None)?;
            }
        }
        Ok(())
    }

    /// Ask for one command or edit of a running turn.
    pub fn ask_permission(&mut self, task: TaskId, summary: &str, detail: &str) -> Result<String> {
        let task = tasks::load(self.c, task)?;
        let job = jobs::load(self.c, task.job)?;
        let minutes = self.cfg().security.permission_minutes;
        let new = NewApproval {
            job: Some(job.id),
            chat_id: job.chat_id,
            thread_id: job.thread_id,
            gate: Gate::Permission,
            stage: Some(job.stage),
            target: &json!({ "task": task.id, "request": summary, "detail": crate::domain::hash(detail) }),
            expires_ms: now_ms() + millis(std::time::Duration::from_secs(u64::from(minutes) * 60)),
        };
        let id = records::ask(self.c, &new)?;
        let text = format!(
            "🔐 [{}] asks for permission:\n\n{summary}\n\nOnly for this one request. Code {}, expires in {minutes} min.",
            task.who(),
            code(&id)
        );
        let buttons = buttons(&id, policy::choices(Gate::Permission));
        self.post_as(&post_key(&id), Some(&job), job.chat_id, To::Job, &text, &buttons)?;
        Ok(id)
    }

    /// Withdraw permission questions of a turn that is over.
    pub fn forget_permission(&mut self, id: &str) -> Result<()> {
        if records::decide(self.c, id, GateState::Superseded, None, None)? {
            self.settle(id, "No longer open.")?;
        }
        Ok(())
    }

    /// `/approve` and `/reject`. The code has to name one open question.
    pub(super) fn decide_by_code(&mut self, job: JobId, text: &str, choice: &str, by: u64) -> Result<String> {
        let (wanted, words) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let wanted = wanted.to_lowercase();
        let open = records::pending(self.c, job)?;
        let mut hits = open.iter().filter(|a| wanted.len() >= 6 && a.id.starts_with(&wanted));
        let (Some(approval), None) = (hits.next(), hits.next()) else {
            let codes: Vec<String> = open.iter().map(|a| format!("{} ({})", code(&a.id), a.gate)).collect();
            return Ok(if codes.is_empty() {
                "Nothing is waiting for you in this job.".into()
            } else {
                format!("Give the code of the question: {}.", codes.join(", "))
            });
        };
        // "No" means what it can mean at this gate.
        let choice = match (choice, approval.gate) {
            (NO, Gate::Plan | Gate::PushPr | Gate::Merge) => CHANGE,
            (choice, _) => choice,
        };
        let approval = approval.clone();
        self.decide(&approval, choice, by, words)
    }
}

/// What the owner wants to be different.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Want {
    Plan,
    Code,
}

pub(super) fn review_target(subject: &str) -> Value {
    json!({ "review": subject })
}

/// Accepting an audit is something else than accepting a review, so the one
/// never counts for the other.
pub(super) fn audit_target(subject: &str) -> Value {
    json!({ "audit": subject })
}

/// Gates that belong to one step of the workflow.
fn is_step(gate: Gate) -> bool {
    matches!(gate, Gate::Plan | Gate::Review | Gate::PushPr | Gate::Merge)
}

fn buttons(id: &str, choices: &[(&str, &str)]) -> Vec<Button> {
    let make =
        |(choice, label): &(&str, &str)| Button { text: policy::visible(label), data: policy::button(id, choice) };
    choices.iter().map(make).collect()
}

/// The words of a choice, if the question has it.
fn label(approval: &Approval, choice: &str) -> Option<String> {
    let fixed = policy::choices(approval.gate).iter().find(|(c, _)| *c == choice);
    if let Some((_, label)) = fixed {
        return Some((*label).to_owned());
    }
    let index: usize = choice.parse().ok()?;
    approval.target["options"].get(index)?.as_str().map(str::to_owned)
}
