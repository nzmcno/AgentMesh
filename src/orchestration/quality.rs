//! The quality audit of a supervised job: what it is about, who does it, what
//! it is shown, and when its report counts.

use anyhow::Result;
use serde_json::json;
use std::collections::BTreeSet;

use super::Engine;
use super::advance::Draft;
use crate::domain::evidence::{Audit, Plan, Review, criterion_id};
use crate::domain::workflow::{Reviewed, audit_required};
use crate::domain::{Access, Agent, Gate, Role, Stage, hash, short};
use crate::storage::jobs::Job;
use crate::storage::records::{self, Artifact};
use crate::storage::tasks::{self, Task};

/// Hex digits of the digest in a quality subject. It tells evidence apart that
/// the runtime recorded itself, so it does not have to resist an attacker.
const DIGEST: usize = 16;

const AUDIT: &str = "Audit the change of this job as it is in the commit you are shown: every acceptance criterion of \
                     the plan above, by its number, against the change itself and the recorded checks. The summaries \
                     of the implementer and the reviewer are claims; check them.";

impl Engine<'_> {
    /// What an audit of the current commit is about: the commit, and a digest
    /// of the plan, the required checks and every run that was recorded for
    /// it. If any of them changes, an earlier audit no longer counts.
    pub(super) fn quality_subject(&self, job: &Job) -> Result<Option<String>> {
        let Some(sha) = job.head_sha.as_deref() else { return Ok(None) };
        let required = self.project(job).map_or(&[][..], |p| &p.required_checks);
        let runs: Vec<_> = records::checks_for(self.c, job.id, sha)?
            .into_iter()
            .map(|r| json!([r.name, r.result, r.exit_code, r.argv, r.started_ms]))
            .collect();
        let evidence = json!({ "plan": job.plan_subject(), "required": required, "runs": runs });
        let digest = hash(&evidence.to_string());
        Ok(Some(format!("{sha}:{}", &digest[..DIGEST])))
    }

    /// What the audits of exactly the current subject say together. A blocking
    /// one wins over everything, also over an answer of the owner.
    pub(super) fn audited(&self, job: &Job) -> Result<Reviewed> {
        if !audit_required(job.mode) {
            return Ok(Reviewed::Missing);
        }
        let Some(subject) = self.quality_subject(job)? else { return Ok(Reviewed::Missing) };
        let mut result = Reviewed::Missing;
        for artifact in
            records::artifacts(self.c, job.id, records::QUALITY_AUDIT)?.iter().filter(|a| a.subject == subject)
        {
            if !artifact.parse::<Audit>()?.passes() {
                return Ok(Reviewed::Blocking);
            }
            let counts = artifact.independent || self.cfg().orchestration.allow_self_review_as_independent;
            result = if counts || result == Reviewed::Passed { Reviewed::Passed } else { Reviewed::WeakPass };
        }
        // The owner may accept that nobody else could audit it.
        if result == Reviewed::WeakPass
            && records::is_approved(self.c, job.id, Gate::Review, &super::gates::audit_target(&subject))?
        {
            return Ok(Reviewed::Passed);
        }
        Ok(result)
    }

    /// Who audits: somebody who neither wrote nor reviewed the commit, else
    /// somebody who did not write it, else whoever is there.
    pub(super) fn auditor(&self, job: &Job, not: Option<Agent>) -> Result<Option<Agent>> {
        let authors = tasks::authors(self.c, job.id)?;
        let sha = job.head_sha.as_deref().unwrap_or_default();
        let reviews = records::artifacts(self.c, job.id, records::CODE_REVIEW)?;
        let reviewers: Vec<Agent> = reviews.iter().filter(|a| a.subject == sha).filter_map(records::creator).collect();
        let ready = self.eligible(job, self.cfg().orchestration.auditors());
        let ready: Vec<Agent> = ready.into_iter().filter(|a| Some(*a) != not).collect();
        let fresh = ready.iter().find(|a| !authors.contains(a) && !reviewers.contains(a));
        Ok(fresh.or_else(|| ready.iter().find(|a| !authors.contains(a))).or(ready.first()).copied())
    }

    pub(super) fn audit_work(&mut self, job: &mut Job) -> Result<()> {
        let Some(subject) = self.quality_subject(job)? else {
            return self.block(job, "there is no commit to audit");
        };
        let Some(agent) = self.auditor(job, None)? else {
            let list = self.availability(job);
            return self.block(job, &format!("no agent can audit this.\n{list}"));
        };
        let weak = if tasks::authors(self.c, job.id)?.contains(&agent) {
            " Nobody else is available and it wrote part of it, so the audit counts as weaker and you will be asked."
        } else {
            ""
        };
        let plan = job.plan_subject();
        self.say(job, &format!("{} audits commit {} against {plan}.{weak}", agent.label(), short(&subject)))?;
        let round = format!("audit:{subject}:");
        let n = tasks::count_keys(self.c, job.id, &round)?;
        let draft = Draft {
            key: &format!("{round}{n}"),
            role: Role::QualityAuditor,
            agent,
            access: Access::ReadOnly,
            stage: Stage::QualityAudit,
            revision: &subject,
            instructions: AUDIT,
            needs: &[],
        };
        self.assign(job, &draft)?;
        Ok(())
    }

    /// The acceptance criteria of the current plan, with their numbers.
    pub(super) fn criteria(&self, job: &Job) -> Result<Vec<(String, String)>> {
        let plan: Option<Plan> = self.current_plan(job)?.and_then(|a| a.parse().ok());
        let all = plan.map(|p| p.acceptance_criteria).unwrap_or_default();
        Ok(all.into_iter().enumerate().map(|(i, text)| (criterion_id(i), text)).collect())
    }

    /// Refuses an audit that is not about what the task was given, skips or
    /// invents a criterion, or names a check that did not pass.
    pub(super) fn fits(&self, job: &Job, task: &Task, audit: &Audit) -> Result<Result<(), String>> {
        if audit.subject.trim() != task.revision {
            return Ok(Err(format!("you were asked to audit {:?}, not {:?}", task.revision, audit.subject)));
        }
        let wanted: BTreeSet<String> = self.criteria(job)?.into_iter().map(|(id, _)| id).collect();
        let given: BTreeSet<String> = audit.coverage.iter().map(|c| c.criterion.trim().to_owned()).collect();
        let missing: Vec<&String> = wanted.difference(&given).collect();
        let unknown: Vec<&String> = given.difference(&wanted).collect();
        if !missing.is_empty() || !unknown.is_empty() {
            let list = |ids: Vec<&String>| ids.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ");
            return Ok(Err(format!(
                "coverage must name each criterion of the plan once: {}. Missing: {}. Unknown: {}",
                list(wanted.iter().collect()),
                list(missing),
                list(unknown)
            )));
        }
        let sha = task.revision.split(':').next().unwrap_or_default();
        let required = self.project(job).map_or(&[][..], |p| &p.required_checks);
        let runs = records::checks_for(self.c, job.id, sha)?;
        let passed =
            |name: &str| required.iter().any(|r| r == name) && runs.iter().any(|r| r.name == name && r.passed());
        // Earlier findings get their ids from the runtime, never from an agent.
        if let Some(earlier) = audit.prior_findings.first() {
            return Ok(Err(format!(
                "{:?} is not a finding the runtime listed for you; leave prior_findings empty",
                earlier.id
            )));
        }
        for named in audit.coverage.iter().flat_map(|c| &c.checks) {
            if !passed(named.trim()) {
                return Ok(Err(format!(
                    "{named:?} is not a required check that passed on {}; name only checks the runtime ran, and say \
                     in evidence what else you looked at",
                    short(sha)
                )));
            }
        }
        Ok(Ok(()))
    }

    /// What the auditor gets besides what a code reviewer gets.
    pub(super) fn audit_material(
        &self,
        job: &Job,
        task: &Task,
        add: &mut impl FnMut(String, &str, &str),
    ) -> Result<()> {
        let plan = job.plan_subject();
        let criteria = self.criteria(job)?;
        let lines: Vec<String> = criteria.iter().map(|(id, text)| format!("{id}: {}", text.trim())).collect();
        add(format!("Acceptance criteria of {plan}, by number"), "the approved plan", &lines.join("\n"));
        let sha = task.revision.split(':').next().unwrap_or_default();
        let reviews = records::artifacts(self.c, job.id, records::CODE_REVIEW)?;
        if let Some(review) = reviews.iter().rev().find(|r| r.subject == sha) {
            add("The code review of this commit".into(), &review.creator, &super::prompts::describe(review));
        }
        // Only the audit just before: what an older one found was settled since.
        let audits = records::artifacts(self.c, job.id, records::QUALITY_AUDIT)?;
        if let Some(last) = audits.last().filter(|a| a.subject != task.revision && blocks(a)) {
            add("What the audit before found".into(), &last.creator, &super::prompts::describe(last));
        }
        Ok(())
    }

    /// The question when only an author could audit.
    pub(super) fn audit_question(&self, job: &Job) -> Result<String> {
        let last = self.last_audit(job)?.filter(|(_, current)| *current).map(|(audit, _)| audit);
        let who = last.as_ref().and_then(records::creator).map_or("an author", Agent::label);
        Ok(format!(
            "Only {who} could audit this, and {who} wrote part of it. Its audit found nothing that blocks, but that is \
             weaker than an audit by another agent. Accept it?"
        ))
    }

    /// The newest audit of the current subject, and whether it is current.
    pub(super) fn last_audit(&self, job: &Job) -> Result<Option<(Artifact, bool)>> {
        let Some(last) = records::latest(self.c, job.id, records::QUALITY_AUDIT, None)? else { return Ok(None) };
        let current = self.quality_subject(job)?.as_deref() == Some(last.subject.as_str());
        Ok(Some((last, current)))
    }
}

/// Whether a stored review or audit asks for changes.
fn blocks(artifact: &Artifact) -> bool {
    match artifact.kind.as_str() {
        records::QUALITY_AUDIT => artifact.parse::<Audit>().is_ok_and(|a| !a.passes()),
        _ => artifact.parse::<Review>().is_ok_and(|r| !r.passes()),
    }
}
