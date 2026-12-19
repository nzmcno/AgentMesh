//! Moves a job to its next step, and creates the work each stage needs.

use anyhow::{Result, bail};

use super::{Effect, Engine, actions::Action};
use crate::domain::evidence::{Audit, Plan, Review};
use crate::domain::workflow::{self, Checked, Facts, Next, Reviewed, Stopped};
use crate::domain::{Access, Agent, Completion, Gate, JobState, Mode, Outcome, Role, Stage, TaskId, TaskState, short};
use crate::storage::jobs::{self, Job};
use crate::storage::outbox::{self, Kind, NewPost, To};
use crate::storage::records::{self, Artifact, NewArtifact};
use crate::storage::tasks::{self, NewTask, Origin, Task};
use crate::verification::checks;

/// Most members of a council, each with a plan of its own.
const COUNCIL: usize = 3;

/// A task of the fixed course of a job.
pub(super) struct Draft<'d> {
    pub key: &'d str,
    pub role: Role,
    pub agent: Agent,
    pub access: Access,
    pub stage: Stage,
    pub revision: &'d str,
    pub instructions: &'d str,
    pub needs: &'d [TaskId],
}

/// What the lead and the plan reviewer are told in a supervised job.
const SUPERVISED_PLAN: &str = "An independent auditor will check every acceptance criterion by its number (AC-1, \
                               AC-2, …) against the finished change and the recorded checks. Make each one specific \
                               and checkable, name behaviour that has to stay as it is, and say which ones only the \
                               owner or a real environment can confirm.";
const SUPERVISED_PLAN_REVIEW: &str = "Each acceptance criterion will be audited by its number: name criteria that \
                                      cannot be checked, behaviour the plan forgets to keep, and missing negative \
                                      tests.";

impl Engine<'_> {
    /// Take every step that the evidence allows. Does nothing while the work of
    /// the current stage is still open.
    pub(super) fn advance(&mut self, job: &mut Job) -> Result<()> {
        for _ in 0..12 {
            if !matches!(job.state, JobState::Queued | JobState::Running) {
                return Ok(());
            }
            if job.work_dir.is_none() {
                return self.intend_once(job, &Action::Workspace);
            }
            if self.has_wishes(job) {
                if !self.take_wishes(job)? {
                    return Ok(());
                }
                continue;
            }
            if self.is_busy(job)? {
                return Ok(());
            }
            match workflow::next(&self.facts(job)?) {
                Next::Wait => return self.ensure(job),
                Next::Enter(stage) => self.enter(job, stage)?,
                Next::Ask(Gate::PushPr) if self.wants_pr_text(job)? => return Ok(()),
                Next::Ask(gate) => return self.ask(job, gate),
                // Somebody still owes the owner an answer.
                Next::Finish(_) if self.owes_an_answer(job)? => return Ok(()),
                Next::Finish(outcome) => return self.finish(job, outcome),
                Next::Stop(Stopped::TooManyPlanRounds) => return self.ask(job, Gate::Review),
                Next::Stop(Stopped::TooManyRepairs) if job.stage == Stage::CodeReview => {
                    return self.ask(job, Gate::Review);
                }
                Next::Stop(Stopped::TooManyRepairs) => {
                    let (problem, _) = self.problem(job)?;
                    let rounds = job.repairs;
                    return self.block(job, &format!("still not right after {rounds} rounds of repairs.\n\n{problem}"));
                }
            }
        }
        bail!("{} goes around in circles at {}", job.id, job.stage)
    }

    /// Work of the fixed course that is not over yet.
    pub(super) fn is_busy(&self, job: &Job) -> Result<bool> {
        let of_course = |t: &Task| t.origin == Origin::Workflow || t.access == Access::Write;
        Ok(tasks::open(self.c, job.id)?.iter().any(of_course) || !self.course_actions(job)?.is_empty())
    }

    fn owes_an_answer(&self, job: &Job) -> Result<bool> {
        Ok(tasks::open(self.c, job.id)?.iter().any(|t| t.origin == Origin::Owner))
    }

    fn course_actions(&self, job: &Job) -> Result<Vec<Action>> {
        Ok(self.open_actions(job)?.into_iter().filter(|a| !matches!(a, Action::View { .. })).collect())
    }

    /// Whether the owner has to approve the plan before anything is changed.
    pub(super) fn asks_about_plan(&self, job: &Job) -> bool {
        let quick = job.mode == Mode::Quick && self.project(job).is_some_and(|p| p.quick_skips_plan_approval);
        self.cfg().security.require_plan_approval && !quick
    }

    pub(super) fn facts(&self, job: &Job) -> Result<Facts> {
        let o = &self.cfg().orchestration;
        let security = &self.cfg().security;
        let head = job.head_sha.as_deref();
        let shown = head.is_some() && job.pushed_sha.as_deref() == head && job.pr_number.is_some();
        Ok(Facts {
            stage: job.stage,
            mode: job.mode,
            completion: job.completion,
            planned: job.plan_rev >= job.plan_wanted,
            plan_review: self.reviewed(job, records::PLAN_REVIEW, &job.plan_subject())?,
            plan_approved: !self.asks_about_plan(job) || self.is_approved(job, Gate::Plan)?,
            committed: head.is_some()
                && job.work_round > 0
                && job.head_round == job.work_round
                && !tasks::has_gap(self.c, job.id, &job.round())?,
            code_review: head.map_or(Ok(Reviewed::Missing), |sha| self.reviewed(job, records::CODE_REVIEW, sha))?,
            checks: head.map_or(Ok(Checked::Missing), |sha| self.checked(job, sha))?,
            audit: self.audited(job)?,
            // It was for this commit, which is there now.
            push_approved: shown || !security.require_push_approval || self.is_approved(job, Gate::PushPr)?,
            pr_open: shown,
            ci: match job.ci.as_deref() {
                Some("passed") if shown => Checked::Passed,
                Some("failed") if shown => Checked::Failed,
                _ => Checked::Missing,
            },
            merge_approved: self.is_approved(job, Gate::Merge)?,
            merged: job.merge_sha.is_some(),
            plan_rounds_left: job.plan_rounds < o.max_plan_rounds,
            repairs_left: job.repairs < o.max_repair_rounds,
        })
    }

    /// What the reviews of exactly this plan or commit say together.
    fn reviewed(&self, job: &Job, kind: &str, subject: &str) -> Result<Reviewed> {
        if records::is_approved(self.c, job.id, Gate::Review, &super::gates::review_target(subject))? {
            return Ok(Reviewed::Passed);
        }
        let all = records::artifacts(self.c, job.id, kind)?;
        let mut result = Reviewed::Missing;
        for artifact in all.iter().filter(|a| a.subject == subject) {
            if !artifact.parse::<Review>()?.passes() {
                return Ok(Reviewed::Blocking);
            }
            let counts = artifact.independent || self.cfg().orchestration.allow_self_review_as_independent;
            result = match (counts, result) {
                (true, _) | (_, Reviewed::Passed) => Reviewed::Passed,
                _ => Reviewed::WeakPass,
            };
        }
        Ok(result)
    }

    fn checked(&self, job: &Job, sha: &str) -> Result<Checked> {
        let runs = records::checks_for(self.c, job.id, sha)?;
        let project = self.project(job);
        let required = project.map_or(&[][..], |p| &p.required_checks);
        // A run of another command than the configured one is run again.
        let current = |r: &&records::CheckRun| project.is_some_and(|p| checks::is_current(p, r));
        let result = |name: &String| runs.iter().filter(current).find(|r| r.name == *name).map(|r| r.result.as_str());
        // A check that could not be started says nothing about the change.
        if runs.is_empty() || required.iter().any(|name| matches!(result(name), None | Some("error"))) {
            return Ok(Checked::Missing);
        }
        let passed = required.iter().all(|name| result(name) == Some("passed"));
        Ok(if passed { Checked::Passed } else { Checked::Failed })
    }

    // ---- steps --------------------------------------------------------------------

    fn enter(&mut self, job: &mut Job, stage: Stage) -> Result<()> {
        match stage {
            Stage::Plan => {
                job.plan_wanted = job.plan_rev + 1;
                job.plan_rounds += 1;
            }
            Stage::Implement => {
                job.work_round += 1;
                job.repairs = 0;
            }
            Stage::Repair => return self.start_repair(job, None),
            Stage::Ci => job.ci = None,
            _ => {}
        }
        self.go_to(job, stage)
    }

    fn go_to(&mut self, job: &mut Job, stage: Stage) -> Result<()> {
        job.stage = stage;
        self.save(job)?;
        self.note(job, "stage", stage.as_str())
    }

    /// Begin a round of repairs for what the evidence says, or for what the
    /// owner wants changed.
    fn start_repair(&mut self, job: &mut Job, wish: Option<&str>) -> Result<()> {
        let (problem, print) = match wish {
            Some(words) => (format!("The owner wants something changed:\n{words}"), crate::domain::hash(words)),
            None => self.problem(job)?,
        };
        let journal = jobs::journal(self.c, job.id)?;
        let last = journal.iter().rev().find(|(kind, _)| ["repair", "retry"].contains(&kind.as_str()));
        if wish.is_none() && last.is_some_and(|(kind, detail)| kind == "repair" && *detail == print) {
            return self.block(job, &format!("the same problem came back after a repair.\n\n{problem}"));
        }
        job.work_round += 1;
        job.repairs += 1;
        let source = if wish.is_some() { tasks::OWNER } else { "the evidence" };
        self.keep(job, records::PROBLEM, &job.round(), source, &problem)?;
        self.note(job, "repair", &print)?;
        self.go_to(job, Stage::Repair)
    }

    pub(super) fn keep(&self, job: &Job, kind: &str, subject: &str, creator: &str, body: &str) -> Result<i64> {
        let new = NewArtifact { job: job.id, kind, subject, creator, task: None, independent: true, body };
        records::add_artifact(self.c, &new)
    }

    /// What stands in the way of the current commit, and a mark by which the
    /// same trouble is recognised. In a supervised job the open findings are
    /// added with their ids, so that the writer and the next audit speak of the
    /// same thing.
    fn problem(&self, job: &Job) -> Result<(String, String)> {
        let (text, fingerprint) = self.problem_itself(job)?;
        let open = self.open_findings(job)?;
        if open.is_empty() {
            return Ok((text, fingerprint));
        }
        Ok((format!("{text}\n\nOpen findings, by the ids of the runtime:\n{}", open.join("\n")), fingerprint))
    }

    fn problem_itself(&self, job: &Job) -> Result<(String, String)> {
        let sha = job.head_sha.as_deref().unwrap_or_default();
        if job.ci.as_deref() == Some("failed")
            && let Some(ci) = records::latest(self.c, job.id, records::CI, Some(sha))?
        {
            return Ok((ci.body.clone(), crate::domain::hash(ci.body.lines().next().unwrap_or_default())));
        }
        let mut reviews = records::artifacts(self.c, job.id, records::CODE_REVIEW)?;
        if self.reviewed(job, records::CODE_REVIEW, sha)? != Reviewed::Blocking {
            reviews.clear(); // the owner has accepted what they found
        }
        let blocking = |a: &&Artifact| a.subject == sha && a.parse::<Review>().is_ok_and(|r| !r.passes());
        if let Some(review) = reviews.iter().rev().find(blocking) {
            let parsed: Review = review.parse()?;
            return Ok((parsed.render(), parsed.fingerprint()));
        }
        if self.audited(job)? == Reviewed::Blocking
            && let Some(subject) = self.quality_subject(job)?
        {
            let audits = records::artifacts(self.c, job.id, records::QUALITY_AUDIT)?;
            let blocking = |a: &&Artifact| a.subject == subject && a.parse::<Audit>().is_ok_and(|r| !r.passes());
            if let Some(audit) = audits.iter().rev().find(blocking) {
                let parsed: Audit = audit.parse()?;
                let ledger = self.ledger(job)?;
                let earlier = |id: &str| ledger.iter().find(|e| e.id == id).map(|e| e.finding.clone());
                return Ok((parsed.render(), parsed.fingerprint(earlier)));
            }
        }
        let runs = records::checks_for(self.c, job.id, sha)?;
        let required = self.project(job).map_or(&[][..], |p| &p.required_checks);
        let failed = runs.iter().filter(|r| !r.passed() && required.contains(&r.name));
        let text: Vec<String> = failed.map(|r| format!("{}\n{}", r.render(), r.tail)).collect();
        Ok((text.join("\n\n"), checks::fingerprint(&runs, required)))
    }

    fn has_wishes(&self, job: &Job) -> bool {
        [&job.replan, &job.rework].into_iter().flatten().any(|words| !words.is_empty())
    }

    /// A new plan, or changes to the code, that somebody asked for. Returns
    /// false as long as what runs has to end first.
    fn take_wishes(&mut self, job: &mut Job) -> Result<bool> {
        self.drop_planned(job, TaskState::Stale)?;
        self.drop_actions(job)?;
        if self.is_busy(job)? {
            // Perhaps a writer waited for something that was just called off.
            self.wake_all(job)?;
            return Ok(false);
        }
        self.close_gates(job, &[Gate::Plan, Gate::Review, Gate::PushPr, Gate::Merge])?;
        if let Some(why) = job.replan.take() {
            // This includes changes to the code, if both were asked for.
            let more = job.rework.take().map(|w| format!("\n{w}")).unwrap_or_default();
            let body = format!("The plan has to change:\n{why}{more}");
            self.tell_lead(job, tasks::CONTROLLER, &crate::domain::new_id(), &body)?;
            self.enter(job, Stage::Plan)?;
        } else if let Some(words) = job.rework.take() {
            job.repairs = 0;
            self.start_repair(job, Some(&words))?;
        }
        Ok(true)
    }

    fn finish(&mut self, job: &mut Job, outcome: Outcome) -> Result<()> {
        self.drop_planned(job, TaskState::Stale)?;
        self.close_gates(job, Gate::ALL)?;
        job.state = JobState::Done;
        job.outcome = Some(outcome);
        job.reason = None;
        self.save(job)?;
        let report = self.report(job, outcome)?;
        self.keep(job, records::REPORT, &job.id.to_string(), tasks::CONTROLLER, &report)?;
        self.note(job, "done", outcome.as_str())?;
        self.post(Some(job), job.chat_id, To::Job, &report, &[])?;
        if self.cfg().telegram.auto_close_completed_topics {
            self.close_topic(job)?;
        }
        self.effects.push(Effect::Close(job.id));
        Ok(())
    }

    pub(super) fn close_topic(&self, job: &mut Job) -> Result<()> {
        self.topic_post(job, Kind::CloseTopic, "")?;
        job.topic = jobs::Topic::Closed;
        self.save(job)
    }

    pub(super) fn topic_post(&self, job: &Job, kind: Kind, body: &str) -> Result<()> {
        let key = crate::domain::new_id();
        let (chat_id, to) = (job.chat_id, To::Job);
        outbox::add(
            self.c,
            &NewPost { key: &key, job: Some(job.id), kind, chat_id, to, body, buttons: &[], silent: true },
        )
    }

    // ---- the work of a stage --------------------------------------------------------

    /// Create what the current stage is waiting for. Only called when nothing is
    /// open any more.
    fn ensure(&mut self, job: &mut Job) -> Result<()> {
        match job.stage {
            Stage::Plan => self.plan_work(job),
            Stage::PlanReview => {
                let subject = job.plan_subject();
                self.review_work(job, &subject)
            }
            Stage::Implement => self.implement_work(job),
            Stage::Repair => self.repair_work(job),
            Stage::CodeReview => {
                let subject = job.head_sha.clone().unwrap_or_default();
                self.review_work(job, &subject)
            }
            Stage::Test => {
                let sha = job.head_sha.clone().unwrap_or_default();
                self.intend_once(job, &Action::Checks { sha })
            }
            Stage::QualityAudit => self.audit_work(job),
            Stage::Pr => {
                if self.wants_pr_text(job)? {
                    return Ok(());
                }
                let sha = job.head_sha.clone().unwrap_or_default();
                self.intend_once(job, &Action::OpenPr { sha })
            }
            Stage::Ci => self.intend_once(job, &Action::PollCi { since_ms: crate::domain::now_ms() }),
            Stage::Merge => {
                let sha = job.head_sha.clone().unwrap_or_default();
                self.intend_once(job, &Action::Merge { sha })
            }
            Stage::Report => Ok(()),
        }
    }

    /// A task that came to nothing is done again under the same key.
    pub(super) fn assign(&self, job: &Job, draft: &Draft<'_>) -> Result<Task> {
        let new = NewTask {
            job: job.id,
            parent: None,
            origin: Origin::Workflow,
            key: draft.key,
            role: draft.role,
            agent: draft.agent,
            access: draft.access,
            stage: draft.stage,
            epoch: job.lead_epoch,
            revision: draft.revision,
            depth: 0,
            instructions: draft.instructions,
            criteria: &[],
            inputs: &[],
            needs: draft.needs,
        };
        let (task, _) = tasks::create(self.c, &new)?;
        if !task.state.is_over() || task.state == TaskState::Done {
            return Ok(task);
        }
        tasks::revive(self.c, task.id, draft.agent, job.lead_epoch)?;
        tasks::load(self.c, task.id)
    }

    /// Who leads now. Chooses another one if the lead cannot work, and blocks
    /// the job if nobody can.
    pub(super) fn leader(&mut self, job: &mut Job) -> Result<Option<Agent>> {
        match job.lead {
            Some(lead) if self.env.health.is_ready(lead) && self.is_allowed(job, lead) => Ok(Some(lead)),
            Some(lead) => {
                let why = self.env.health.describe(lead);
                self.fail_over(job, &why)?;
                Ok(job.lead.filter(|_| job.state != JobState::Blocked))
            }
            None => {
                let Some(first) = self.eligible(job, &self.cfg().orchestration.lead_priority).first().copied() else {
                    let list = self.availability(job);
                    self.block(job, &format!("no agent can lead this job.\n{list}"))?;
                    return Ok(None);
                };
                job.lead = Some(first);
                job.lead_epoch += 1;
                self.save(job)?;
                self.note(job, "lead", first.as_str())?;
                Ok(Some(first))
            }
        }
    }

    fn plan_work(&mut self, job: &mut Job) -> Result<()> {
        let Some(lead) = self.leader(job)? else { return Ok(()) };
        let wanted = job.plan_wanted;
        let revision = format!("{}:v{wanted}", job.plan_kind());
        let round = format!("plan:{}:{wanted}:", job.plan_kind());
        let mut needs = vec![];
        let has_plan = |t: &&Task| t.role == Role::Planner && t.state == TaskState::Done;
        let meets = job.mode == Mode::Council && tasks::of_job(self.c, job.id)?.iter().filter(has_plan).count() < 2;
        if meets {
            let members = self.eligible(job, &self.cfg().orchestration.lead_priority);
            if members.len() < 2 {
                let list = self.availability(job);
                return self.block(
                    job,
                    &format!("a council needs at least two agents.\n{list}\n\nUse /mode full to go on with one."),
                );
            }
            let members = &members[..members.len().min(COUNCIL)];
            needs = self.council_work(job, members, &round, &revision)?;
        }
        let instructions = match (job.mode, job.plan_rev) {
            _ if meets => {
                "Several agents made plans independently of each other; you find them above, with their criticism. \
                 Choose or combine them into the simplest correct plan. List opinions you did not follow in `dissent`."
            }
            (Mode::Research, 0) => "Find the answer to what the owner asked, with evidence.",
            (Mode::Research, _) => {
                "Improve the report. Resolve every finding of the review above, or show with evidence why it is wrong. \
                 Hand in the complete new version."
            }
            (Mode::Quick, 0) => "Make a compact plan for this small job.",
            (_, 0) => "Make the plan for this job.",
            _ => {
                "Make a new version of the plan. Resolve every finding and wish above, or show with evidence why a \
                 finding is wrong. Hand in the complete plan, not only what changed."
            }
        };
        let instructions = match job.mode {
            Mode::Supervised => format!("{instructions} {SUPERVISED_PLAN}"),
            _ => instructions.to_owned(),
        };
        let n = tasks::count_keys(self.c, job.id, &format!("{round}lead:"))?;
        self.assign(
            job,
            &Draft {
                key: &format!("{round}lead:{n}"),
                role: Role::Lead,
                agent: lead,
                access: Access::ReadOnly,
                stage: Stage::Plan,
                revision: &revision,
                instructions: &instructions,
                needs: &needs,
            },
        )?;
        Ok(())
    }

    /// Plans made independently, and then what the authors say about each
    /// other's. Returns what the lead has to wait for.
    fn council_work(&self, job: &Job, members: &[Agent], round: &str, revision: &str) -> Result<Vec<TaskId>> {
        let names: Vec<&str> = members.iter().map(|a| a.label()).collect();
        self.say(job, &format!("Council: {} each make a plan, without seeing the others.", names.join(", ")))?;
        let ask = |agent: Agent, role, what: &str, instructions, needs: &[TaskId]| {
            let key = format!("{round}council:{what}:{agent}");
            let access = Access::ReadOnly;
            let draft = Draft { key: &key, role, agent, access, stage: Stage::Plan, revision, instructions, needs };
            self.assign(job, &draft).map(|t| t.id)
        };
        let plans = members
            .iter()
            .map(|a| ask(*a, Role::Planner, "plan", "Make a plan of your own for this job.", &[]))
            .collect::<Result<Vec<_>>>()?;
        if self.cfg().orchestration.max_council_rounds < 2 {
            return Ok(plans);
        }
        let question = "Others made the plans above. Name their errors, risks and needless parts, and what they do \
                        better than the rest. Answer in a few sentences per plan, with evidence. Do not hand in a plan.";
        members.iter().map(|a| ask(*a, Role::Critic, "critic", question, &plans)).collect()
    }

    /// Somebody who did not make it, if there is one.
    pub(super) fn reviewer(&self, job: &Job, subject: &str, not: Option<Agent>) -> Result<Option<Agent>> {
        let authors = self.authors_of(job, subject)?;
        let ready = self.eligible(job, &self.cfg().orchestration.reviewer_priority);
        let ready: Vec<Agent> = ready.into_iter().filter(|a| Some(*a) != not).collect();
        Ok(ready.iter().find(|a| !authors.contains(a)).or(ready.first()).copied())
    }

    /// Who made a plan, or the commits of a job.
    pub(super) fn authors_of(&self, job: &Job, subject: &str) -> Result<Vec<Agent>> {
        if subject == job.plan_subject() {
            let plan = self.current_plan(job)?;
            return Ok(plan.as_ref().and_then(records::creator).into_iter().collect());
        }
        tasks::authors(self.c, job.id)
    }

    pub(super) fn review_work(&mut self, job: &mut Job, subject: &str) -> Result<()> {
        let Some(agent) = self.reviewer(job, subject, None)? else {
            let list = self.availability(job);
            return self.block(job, &format!("no agent can review this.\n{list}"));
        };
        let is_plan = subject == job.plan_subject();
        let name = if is_plan { subject } else { &format!("commit {}", short(subject)) };
        let weak = if self.authors_of(job, subject)?.contains(&agent) {
            " Nobody else is available and it made this, so the review counts as weaker and you will be asked."
        } else {
            ""
        };
        self.say(job, &format!("{} reviews {name}.{weak}", agent.label()))?;
        let supervised = format!("Review the plan above against the code. {SUPERVISED_PLAN_REVIEW}");
        let instructions = match (is_plan, job.mode) {
            (true, Mode::Research) => {
                "Review the report above: are the claims backed by the sources, is something important missing, is the \
                 recommendation sound?"
            }
            (true, Mode::Supervised) => supervised.as_str(),
            (true, _) => "Review the plan above against the code.",
            (false, _) => {
                "Review the change of this job as it is in the current commit, against the plan above. If there are \
                 findings about an earlier commit, check each one again."
            }
        };
        let (role, stage) =
            if is_plan { (Role::PlanReviewer, Stage::PlanReview) } else { (Role::CodeReviewer, Stage::CodeReview) };
        let round = format!("review:{subject}:");
        let n = tasks::count_keys(self.c, job.id, &round)?;
        let key = format!("{round}{n}");
        let access = Access::ReadOnly;
        self.assign(
            job,
            &Draft { key: &key, role, agent, access, stage, revision: subject, instructions, needs: &[] },
        )?;
        Ok(())
    }

    /// Who writes: somebody else than the lead, if possible.
    fn writer(&self, job: &Job, wish: Option<Agent>) -> Option<Agent> {
        let ready = self.writers(job);
        let wished = ready.iter().find(|a| Some(**a) == wish);
        wished.or_else(|| ready.iter().find(|a| Some(**a) != job.lead)).or(ready.first()).copied()
    }

    fn no_writer(&mut self, job: &mut Job) -> Result<()> {
        let list = self.availability(job);
        self.block(job, &format!("no agent that may change files is available.\n{list}"))
    }

    fn implement_work(&mut self, job: &mut Job) -> Result<()> {
        let plan: Option<Plan> = self.current_plan(job)?.and_then(|a| a.parse().ok());
        let mut parts: Vec<(Option<Agent>, String)> = vec![];
        for part in plan.into_iter().flat_map(|p| p.assignments) {
            let text = super::prompts::data("the approved plan", &part.instructions);
            parts.push((Some(part.target), format!("Do this part of the approved plan:\n{text}")));
        }
        if parts.is_empty() {
            parts.push((None, "Carry out the approved plan.".into()));
        }
        let mut needs = vec![];
        let mut has_work = false;
        for (i, (wish, instructions)) in parts.iter().enumerate() {
            let key = format!("{}:{i}", job.round());
            if let Some(done) = tasks::by_key(self.c, job.id, &key)?.filter(|t| t.state == TaskState::Done) {
                needs = vec![done.id];
                continue;
            }
            has_work = true;
            let Some(agent) = self.writer(job, *wish) else { return self.no_writer(job) };
            let part = if parts.len() > 1 { format!(" part {} of {}", i + 1, parts.len()) } else { String::new() };
            self.say(job, &format!("{} implements{part}.", agent.label()))?;
            let task = self.write_work(job, &key, agent, instructions, &needs)?;
            needs = vec![task.id];
        }
        if has_work { Ok(()) } else { self.block(job, "the work is over, but nothing was committed") }
    }

    fn write_work(&self, job: &Job, key: &str, agent: Agent, instructions: &str, needs: &[TaskId]) -> Result<Task> {
        let draft = Draft {
            key,
            role: Role::Implementer,
            agent,
            access: Access::Write,
            stage: job.stage,
            revision: &job.round(),
            instructions,
            needs,
        };
        self.assign(job, &draft)
    }

    /// The lead looks at the problem first and may give the repair to somebody
    /// itself. Otherwise whoever wrote last gets it.
    fn repair_work(&mut self, job: &mut Job) -> Result<()> {
        let round = job.round();
        let all = tasks::of_job(self.c, job.id)?;
        if all.iter().any(|t| t.access == Access::Write && t.revision == round) {
            return self.block(job, "the repair is over, but nothing was committed");
        }
        let diagnosis = all.iter().find(|t| t.role == Role::Lead && t.stage == Stage::Repair && t.revision == round);
        let Some(diagnosis) = diagnosis else {
            let Some(lead) = self.leader(job)? else { return Ok(()) };
            self.assign(
                job,
                &Draft {
                    key: &format!("{round}:diagnosis"),
                    role: Role::Lead,
                    agent: lead,
                    access: Access::ReadOnly,
                    stage: Stage::Repair,
                    revision: &round,
                    instructions: "Find the cause of the problem above and say in a few sentences how it should be \
                                   repaired inside the approved plan; the runtime passes that on to the implementer. \
                                   If somebody particular should do it, use delegate_task with role implementer and \
                                   access write. If the plan itself is wrong, use propose_transition.",
                    needs: &[],
                },
            )?;
            return Ok(());
        };
        let advice = diagnosis.reply.as_deref().filter(|r| !r.trim().is_empty());
        let advice = advice.map(|a| format!("\n\nThe lead says about it:\n{}", super::prompts::data("lead", a)));
        let last = all.iter().rev().find(|t| t.access == Access::Write && t.turns > 0).map(|t| t.agent);
        let Some(agent) = self.writer(job, last) else { return self.no_writer(job) };
        self.say(job, &format!("{} repairs it, round {}.", agent.label(), job.repairs))?;
        let instructions = format!("Repair the problem above.{}", advice.unwrap_or_default());
        self.write_work(job, &format!("{round}:0"), agent, &instructions, &[])?;
        Ok(())
    }

    /// Let the lead write the text of the pull request, once per commit. The
    /// job does not depend on it. True if it was asked just now.
    fn wants_pr_text(&mut self, job: &mut Job) -> Result<bool> {
        let sha = job.head_sha.clone().unwrap_or_default();
        let key = format!("pr_text:{sha}");
        if job.completion == Completion::LocalOnly || tasks::count_keys(self.c, job.id, &key)? > 0 {
            return Ok(false);
        }
        let Some(lead) = job.lead.filter(|a| self.env.health.is_ready(*a)) else { return Ok(false) };
        self.assign(
            job,
            &Draft {
                key: &key,
                role: Role::Lead,
                agent: lead,
                access: Access::ReadOnly,
                stage: Stage::Pr,
                revision: &sha,
                instructions: "Write the title and the text of the pull request for this change.",
                needs: &[],
            },
        )?;
        Ok(true)
    }
}
