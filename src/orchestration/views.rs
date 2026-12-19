//! What people are shown: states, evidence and reports, all from the database.

use anyhow::Result;
use std::fmt::Write;

use super::{Engine, prompts};
use crate::domain::evidence::{Audit, Coverage, Plan, PrText, Report, Research, Review, Severity};
use crate::domain::workflow::audit_required;
use crate::domain::{Agent, JobId, JobState, Mode, Outcome, TaskState, clip, short};
use crate::policy;
use crate::redact::redact;
use crate::storage::jobs::{self, Job};
use crate::storage::records::{self, Artifact, CheckRun};
use crate::storage::tasks;
use crate::verification::checks;

pub(super) const HELP_GENERAL: &str = "\
Write here what you want done, and it gets a topic of its own.

/new [project] <task> - the same; --quick, --council, --research or --supervised choose the mode
/projects, /project <name> - list, or choose the one for new jobs
/jobs, /status [J-5] - where everything stands
/agents - which agents can work, and why not
/skills, /skill <name> - instructions for agents
/bind J-5 - sent in a topic: make it the topic of that job
Commands for a job also work here with its number first, such as /cancel J-5";

const HELP_JOB: &str = "\
Write here to talk to the lead, or to one agent with @codex or /ask codex.

/status, /plan, /diff, /tests, /review, /audit, /findings - what there is
/approve <code>, /reject <code> [why] - if you do not want to use the buttons
/pause, /resume, /cancel, /retry
/lead <agent> - another lead, after the current turn
/mode quick|full|council|research|supervised - before anything is changed
/skill <name> - let the lead use a skill
/close - close the topic of a finished job
/new <task> - a new job with a topic of its own";

/// Findings listed by `/findings`. Open ones come first, and more than this
/// many are only possible after many rounds.
const FINDINGS: usize = 40;

impl Engine<'_> {
    pub(super) fn help(job: Option<&Job>) -> &'static str {
        if job.is_some() { HELP_JOB } else { HELP_GENERAL }
    }

    pub(super) fn agents_text(&self) -> String {
        let mut out = String::from("Agents:");
        for agent in Agent::ALL {
            let _ = write!(out, "\n{}: {}", agent.label(), self.env.health.describe(*agent));
            let Some(settings) = self.cfg().agents.get(agent).filter(|s| s.enabled) else { continue };
            let write = if settings.can_write { "may change files" } else { "reads only" };
            let tools = if settings.mcp { "tools over MCP" } else { "tools as a block in its reply" };
            let _ = write!(out, " ({write}, {tools}, {} at a time)", settings.max_active_turns);
        }
        if !self.live.is_empty() {
            let _ = write!(out, "\n\nRunning:\n{}", self.live);
        }
        out
    }

    pub(super) fn jobs_text(&self) -> Result<String> {
        let all = jobs::recent(self.c, 20)?;
        if all.is_empty() {
            return Ok("There are no jobs yet. Write here what you want done.".into());
        }
        let (over, open): (Vec<&Job>, Vec<&Job>) = all.iter().partition(|j| j.state.is_final());
        let mut out = String::new();
        for (title, list) in [("Open jobs", open), ("Finished", over)] {
            if !list.is_empty() {
                let _ = write!(out, "{title}:");
                for job in list.into_iter().take(10) {
                    let _ = write!(out, "\n{}", self.job_line(job)?);
                }
                out.push_str("\n\n");
            }
        }
        Ok(out.trim_end().to_owned())
    }

    /// For `clawmesh status`.
    pub fn status(&self, job: Option<JobId>) -> Result<String> {
        let Some(id) = job else { return self.jobs_text() };
        let Some(job) = jobs::find(self.c, id)? else { return Ok(format!("There is no job {id}.")) };
        self.job_text(&job)
    }

    /// One line per job that is open, for the status topic.
    pub fn overview(&self) -> Result<Option<String>> {
        let open = jobs::open(self.c)?;
        let lines = open.iter().map(|job| self.job_line(job)).collect::<Result<Vec<_>>>()?;
        Ok((!lines.is_empty()).then(|| format!("Open jobs:\n{}", lines.join("\n"))))
    }

    fn job_line(&self, job: &Job) -> Result<String> {
        let state = match (job.state, job.outcome) {
            (JobState::Done, Some(outcome)) => outcome.to_string(),
            (state, _) if state.is_final() => state.to_string(),
            (JobState::WaitingApproval, _) => format!("🔔 waits for you at {}", job.stage),
            (JobState::Blocked, _) => format!("⛔ blocked at {}", job.stage),
            (state, _) => format!("{state}, {}", job.stage),
        };
        let state = state.replace('_', " ");
        let runs = tasks::open(self.c, job.id)?.into_iter().find(|t| t.state == TaskState::Running);
        let who = runs.map(|t| format!(", {}", t.who())).unwrap_or_default();
        Ok(format!("{} {}: {state}{who}", job.id, clip(&job.title, 60)))
    }

    pub(super) fn job_text(&self, job: &Job) -> Result<String> {
        let project = job.project.as_deref().unwrap_or("no project");
        let goal = if job.mode == Mode::Research { "a report" } else { job.completion.goal() };
        let mut out = format!("{}\n{project}, mode {}, goal: {goal}", self.job_line(job)?, job.mode);
        if let Some(lead) = job.lead {
            let _ = write!(out, "\nLead: {}", lead.label());
        }
        let _ = write!(out, "\nAgent turns: {} of at most {}", job.turns, job.turn_limit);
        if let Some(reason) = &job.reason {
            let _ = write!(out, "\nWhy: {reason}");
        }
        if job.thread_id.is_none() && !job.state.is_final() {
            let _ = write!(out, "\nIt has no topic, so nothing new starts. /bind {} in a topic gives it one.", job.id);
        }
        for (name, value) in [("Commit", &job.head_sha), ("Merged as", &job.merge_sha)] {
            if let Some(sha) = value {
                let _ = write!(out, "\n{name}: {}", short(sha));
            }
        }
        if let Some(url) = &job.pr_url {
            let _ = write!(out, "\nPull request: {url}");
        }
        for task in tasks::open(self.c, job.id)? {
            let _ = write!(out, "\n• {}", Self::task_line(&task));
        }
        for open in records::pending(self.c, job.id)? {
            let gate = open.gate.to_string().replace('_', " ");
            let _ = write!(out, "\n🔔 {gate} waits for you, code {}", open.id.get(..8).unwrap_or(&open.id));
        }
        let id = job.id.to_string();
        for line in self.live.lines().filter(|l| l.starts_with(&id)) {
            let _ = write!(out, "\n{line}");
        }
        Ok(out)
    }

    pub(super) fn plan_text(&self, job: &Job) -> Result<String> {
        let Some(plan) = self.current_plan(job)? else { return Ok("There is no plan yet.".into()) };
        let approved = if self.is_approved(job, crate::domain::Gate::Plan)? { ", approved by you" } else { "" };
        Ok(format!("{}{approved}\n\n{}", plan.subject, prompts::describe(&plan)))
    }

    pub(super) fn diff_text(&self, job: &Job) -> Result<String> {
        let (Some(base), Some(head)) = (&job.base_sha, &job.head_sha) else {
            return Ok("Nothing is committed yet.".into());
        };
        let stat = records::latest(self.c, job.id, records::COMMIT, Some(head))?.map(|c| c.body).unwrap_or_default();
        Ok(format!(
            "{} on {}\n\n{stat}\n\nThe lines themselves stay on your computer:\ngit diff {} {}",
            short(head),
            job.branch(),
            short(base),
            short(head)
        ))
    }

    pub(super) fn tests_text(&self, job: &Job) -> Result<String> {
        let sha = job.head_sha.as_deref().unwrap_or_default();
        let runs = records::checks_for(self.c, job.id, sha)?;
        if runs.is_empty() {
            return Ok("Nothing was tested for the current commit yet.".into());
        }
        let mut out = format!("Checks for {}:", short(sha));
        for run in runs {
            let _ = write!(out, "\n{}{}", run.render(), self.stale(job, &run));
            if !run.passed() {
                let _ = write!(out, "\n{}", clip(&run.tail, 1_500));
            }
            if let Some(file) = &run.output_file {
                let _ = write!(out, "\n  {file}");
            }
        }
        Ok(out)
    }

    pub(super) fn review_text(&self, job: &Job) -> Result<String> {
        let kind = if job.head_sha.is_some() { records::CODE_REVIEW } else { records::PLAN_REVIEW };
        let Some(last) = records::latest(self.c, job.id, kind, None)? else {
            return Ok("Nothing was reviewed yet.".into());
        };
        let current = [job.head_sha.as_deref(), Some(&job.plan_subject())].contains(&Some(last.subject.as_str()));
        let age = if current { "" } else { " (an earlier version)" };
        Ok(format!("{}{age}\n\n{}", by(&last), prompts::describe(&last)))
    }

    pub(super) fn audit_text(&self, job: &Job) -> Result<String> {
        if !audit_required(job.mode) {
            return Ok(format!(
                "A job in mode {} has no quality audit. /mode supervised, before anything is implemented, adds one.",
                job.mode
            ));
        }
        let Some((last, current)) = self.last_audit(job)? else { return Ok("Nothing was audited yet.".into()) };
        let age = if current { "" } else { " (of earlier evidence, so it does not count any more)" };
        Ok(format!("{}{age}\n\n{}", by(&last), prompts::describe(&last)))
    }

    /// Every blocking finding of a code review or an audit of a supervised job
    /// by its id, the open ones first, and what became of each.
    pub(super) fn findings_text(&self, job: &Job) -> Result<String> {
        if !audit_required(job.mode) {
            return Ok(format!(
                "Findings get ids only in supervised jobs, and this one is {}. /review shows the reviews.",
                job.mode
            ));
        }
        let mut ledger = self.ledger(job)?;
        if ledger.is_empty() {
            return Ok("No code review or audit found anything that blocks so far.".into());
        }
        let open = ledger.iter().filter(|e| e.is_open()).count();
        ledger.sort_by_key(|e| !e.is_open());
        let lines: Vec<String> =
            ledger.iter().take(FINDINGS).map(|e| policy::visible(&clip(&e.render(), 400))).collect();
        let more = ledger.len().saturating_sub(FINDINGS);
        let more = if more > 0 { format!("\nand {more} more") } else { String::new() };
        Ok(format!("{} found, {open} still open:\n{}{more}", ledger.len(), lines.join("\n")))
    }

    /// Title and text for the pull request, as an agent wrote them.
    pub(super) fn pr_words(&self, job: &Job) -> Result<(String, String)> {
        let written = records::latest(self.c, job.id, records::PR_TEXT, job.head_sha.as_deref())?;
        let written: Option<PrText> = written.and_then(|a| a.parse().ok());
        let (title, body) = match written {
            Some(text) => (text.title, text.body),
            None => {
                let plan = self.current_plan(job)?.and_then(|a| a.parse::<Plan>().ok());
                (job.title.clone(), plan.map(|p| format!("{}\n\n{}", p.problem, p.design)).unwrap_or_default())
            }
        };
        // The owner reads what is published: nothing in it may be hidden.
        Ok((redact(&policy::visible(&clip(&title, 120))), redact(&policy::visible(body.trim()))))
    }

    /// The same with what the runtime knows, for GitHub.
    pub(super) fn pr_text(&self, job: &Job) -> Result<(String, String)> {
        let (title, words) = self.pr_words(job)?;
        let sha = job.head_sha.as_deref().unwrap_or_default();
        let body = format!("{words}\n\n---\n{}\n\n{} at {sha}", self.evidence(job)?, job.id);
        Ok((title, redact(&body)))
    }

    /// What was really checked, for the current commit only.
    pub(super) fn evidence(&self, job: &Job) -> Result<String> {
        let mut out = String::new();
        let sha = job.head_sha.as_deref().unwrap_or_default();
        let subject = job.plan_subject();
        for (name, kind, about) in
            [("Plan review", records::PLAN_REVIEW, subject.as_str()), ("Code review", records::CODE_REVIEW, sha)]
        {
            if let Some(review) = records::latest(self.c, job.id, kind, Some(about))? {
                let parsed: Review = review.parse()?;
                let verdict = if parsed.passes() { "passed" } else { "has findings, accepted by the owner" };
                let notes = parsed.findings.iter().filter(|f| !f.severity.blocks()).count();
                let notes = if notes > 0 { format!(", {notes} smaller notes") } else { String::new() };
                let _ = writeln!(out, "{name}: {verdict}{notes}, {}", by(&review));
            }
        }
        for run in records::checks_for(self.c, job.id, sha)?.iter().filter(|r| r.name != checks::CREDENTIALS) {
            let _ = writeln!(out, "Check {}{}", run.render(), self.stale(job, run));
        }
        if audit_required(job.mode) {
            out.push_str(&self.audit_evidence(job)?);
        }
        if let Some(extra) = records::latest(self.c, job.id, records::EXTRA, Some(sha))? {
            let _ = writeln!(out, "⚠️ Also changed, but not named in the plan: {}", extra.body.replace('\n', ", "));
        }
        if let Some(run) = records::latest(self.c, job.id, records::CHECK_FILES, Some(sha))? {
            let _ = writeln!(out, "⚠️ Changes files that the checks or CI run: {}", run.body.replace('\n', ", "));
        }
        if self.project(job).is_some_and(|p| p.required_checks.is_empty()) {
            out.push_str("No checks are configured for this project.\n");
        }
        Ok(out.trim_end().to_owned())
    }

    /// A mark for a run of another command than the configured one, which
    /// does not count. The credentials check is the runtime's own.
    pub(super) fn stale(&self, job: &Job, run: &CheckRun) -> &'static str {
        let current = run.name == checks::CREDENTIALS || self.project(job).is_none_or(|p| checks::is_current(p, run));
        if current { "" } else { " (another command than the configured one: it does not count)" }
    }

    /// The audit of the current commit in a few lines, with what nobody here
    /// could verify. Parts of it are published with the pull request.
    fn audit_evidence(&self, job: &Job) -> Result<String> {
        let Some((last, true)) = self.last_audit(job)? else {
            return Ok("Quality audit: not done for this commit\n".into());
        };
        let audit: Audit = last.parse()?;
        let verdict = if audit.passes() { "passed" } else { "has findings" };
        let verified = audit.coverage.iter().filter(|c| c.status == Coverage::Verified).count();
        let mut out = format!(
            "Quality audit: {verdict}, {verified} of {} criteria verified, {}\n",
            audit.coverage.len(),
            by(&last)
        );
        let missing = audit.not_verified();
        if !missing.is_empty() {
            let lines: Vec<String> = missing.iter().take(10).map(|l| policy::visible(&clip(l, 300))).collect();
            let _ = writeln!(out, "Not verified here:\n- {}", lines.join("\n- "));
        }
        let open = self.open_findings(job)?;
        if !open.is_empty() {
            let lines: Vec<String> = open.iter().take(10).map(|l| policy::visible(l)).collect();
            let more = if open.len() > 10 {
                format!("\n- and {} more, see /findings", open.len() - 10)
            } else {
                String::new()
            };
            let _ = writeln!(out, "Findings still open:\n- {}{more}", lines.join("\n- "));
        }
        Ok(out)
    }

    /// The last message of a job. Written by the runtime, not by a model.
    pub(super) fn report(&self, job: &Job, outcome: Outcome) -> Result<String> {
        let head = match outcome {
            Outcome::ResearchComplete => "The research is done.".to_owned(),
            Outcome::LocalComplete => "Done. The commit stays on this computer; nothing was pushed.".into(),
            Outcome::PrReady => "Done. The pull request is ready, and nobody has merged it.".into(),
            Outcome::Merged => {
                format!("Merged as {}.", short(job.merge_sha.as_deref().unwrap_or("an unknown commit")))
            }
        };
        let mut out = format!("✅ {}: {}\n{head}", job.id, job.title);
        if let Some(url) = &job.pr_url {
            let _ = write!(out, "\n{url}");
        }
        let Some(plan) = self.current_plan(job)? else { return Ok(out) };
        if job.mode == Mode::Research {
            let research: Research = plan.parse()?;
            let _ = write!(out, "\n\n{}", clip(&research.summary, 1_500));
            if !research.uncertainty.is_empty() {
                let _ = write!(out, "\n\nUncertain:\n- {}", research.uncertainty.join("\n- "));
            }
            return Ok(out);
        }
        let plan: Plan = plan.parse()?;
        let _ = write!(out, "\n\n{}", clip(&plan.problem, 800));
        if let Some(head) = &job.head_sha {
            let stat = records::latest(self.c, job.id, records::COMMIT, Some(head))?;
            let stat = stat.and_then(|c| c.body.rsplit("\n\n").next().map(str::to_owned)).unwrap_or_default();
            let _ = write!(out, "\n\nCommit {} on {}\n{stat}", short(head), job.branch());
        }
        let _ = write!(out, "\n\n{}", self.evidence(job)?);
        let mut left: Vec<String> = vec![];
        if let Some(review) =
            records::latest(self.c, job.id, records::CODE_REVIEW, Some(job.head_sha.as_deref().unwrap_or_default()))?
        {
            let review: Review = review.parse()?;
            left.extend(review.findings.iter().filter(|f| f.severity >= Severity::Minor).map(|f| f.summary.clone()));
        }
        for task in tasks::of_job(self.c, job.id)? {
            if let Some(Report::Work(work)) = task.report {
                left.extend(work.known_issues);
            }
        }
        left.extend(plan.risks);
        if !left.is_empty() {
            let left: Vec<String> = left.iter().take(10).map(|l| clip(l, 300)).collect();
            let _ = write!(out, "\n\nStill worth knowing:\n- {}", left.join("\n- "));
        }
        if audit_required(job.mode) {
            out.push_str("\n\nWhether it is ready for production was not assessed: a merge is not a deployment.");
        }
        Ok(out)
    }

    pub(super) fn find_job(&self, text: &str) -> Result<Option<Job>> {
        let Ok(id) = text.parse::<JobId>() else { return Ok(None) };
        jobs::find(self.c, id)
    }
}

fn by(review: &Artifact) -> String {
    let who = records::creator(review).map_or("somebody", Agent::label);
    let kind =
        if review.independent { "independent" } else { "not independent: its agent wrote part of what it judged" };
    format!("by {who} ({kind})")
}
