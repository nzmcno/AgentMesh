//! The quality audit of a supervised job: what it is about, who does it, what
//! it is shown, and when its report counts.

use anyhow::Result;
use serde_json::json;
use std::collections::BTreeSet;

use super::Engine;
use super::advance::Draft;
use crate::domain::evidence::{Audit, Disposition, Earlier, Finding, Plan, Review, criterion_id};
use crate::domain::workflow::{Reviewed, audit_required};
use crate::domain::{Access, Agent, Gate, Role, Stage, clip, hash, short};
use crate::storage::jobs::Job;
use crate::storage::records::{self, Artifact};
use crate::storage::tasks::{self, Task};
use crate::verification::checks;

/// Hex digits of the digest in a quality subject. It tells evidence apart that
/// the runtime recorded itself, so it does not have to resist an attacker.
const DIGEST: usize = 16;

const AUDIT: &str = "Audit the change of this job as it is in the commit you are shown: every acceptance criterion of \
                     the plan above, by its number, against the change itself and the recorded checks. The summaries \
                     of the implementer and the reviewer are claims; check them.";

/// A blocking finding of a code review or an audit of the job, by the id the
/// runtime gave it. Computed from what is stored, which never changes, so an
/// id always means the same finding and needs no table of its own.
pub(super) struct Entry {
    pub id: String,
    pub finding: Finding,
    /// Where it was found, such as "the audit of 1a2b3c4d5e by OpenCode".
    pub source: String,
    /// The commit it was found in.
    pub sha: String,
    /// The owner accepted the review it comes from, after it was stored.
    pub accepted: bool,
    /// What the last audit said about it.
    pub last: Option<Earlier>,
    /// Whether that audit counts as independent.
    pub last_counts: bool,
}

/// Evidence of an agent shown in a list of findings.
const SHOWN: usize = 300;

impl Entry {
    /// Only an independent audit closes a finding, with evidence, unless the
    /// owner accepted it.
    pub fn is_open(&self) -> bool {
        let closed = self.last_counts
            && self.last.as_ref().is_some_and(|e| matches!(e.disposition, Disposition::Fixed | Disposition::Invalid));
        !self.accepted && !closed
    }

    pub fn render(&self) -> String {
        let state = match &self.last {
            _ if self.accepted => "accepted by the owner".to_owned(),
            None => "open".to_owned(),
            Some(e) => {
                let whose = if self.last_counts { "an audit" } else { "an author, so it is still open" };
                format!("{} according to {whose}: {}", e.disposition.label(), clip(e.evidence.trim(), SHOWN))
            }
        };
        format!("{} {} (from {}; {state})", self.id, clip(&self.finding.render(), SHOWN * 2), self.source)
    }
}

impl Engine<'_> {
    /// Every blocking finding of a supervised job so far, in the order it was
    /// stored.
    pub(super) fn ledger(&self, job: &Job) -> Result<Vec<Entry>> {
        if !audit_required(job.mode) {
            return Ok(vec![]);
        }
        let mut all = records::artifacts(self.c, job.id, records::CODE_REVIEW)?;
        all.extend(records::artifacts(self.c, job.id, records::QUALITY_AUDIT)?);
        all.sort_by_key(|a| a.id);
        let mut ledger: Vec<Entry> = vec![];
        for artifact in &all {
            let who = records::creator(artifact).map_or("somebody", Agent::label);
            let sha = artifact.subject.split(':').next().unwrap_or_default().to_owned();
            let (found, source, accepted) = match artifact.kind.as_str() {
                records::QUALITY_AUDIT => {
                    let audit: Audit = artifact.parse()?;
                    let counts = artifact.independent || self.cfg().orchestration.allow_self_review_as_independent;
                    for earlier in &audit.prior_findings {
                        if let Some(entry) = ledger.iter_mut().find(|e| e.id == earlier.id.trim()) {
                            entry.last = Some(earlier.clone());
                            entry.last_counts = counts;
                        }
                    }
                    (audit.findings, format!("the audit of {} by {who}", short(&sha)), false)
                }
                _ => {
                    // Only what the owner could have seen counts as accepted.
                    let target = super::gates::review_target(&artifact.subject);
                    let when = records::approved_ms(self.c, job.id, Gate::Review, &target)?;
                    let accepted = when.is_some_and(|ms| artifact.created_ms <= ms);
                    let review: Review = artifact.parse()?;
                    (review.findings, format!("the code review of {} by {who}", short(&sha)), accepted)
                }
            };
            for finding in found.into_iter().filter(|f| f.severity.blocks()) {
                let source = source.clone();
                let sha = sha.clone();
                // The same finding reported again keeps its id and is open again,
                // now about the newer commit.
                if let Some(entry) = ledger.iter_mut().find(|e| e.finding.key() == finding.key()) {
                    *entry =
                        Entry { id: entry.id.clone(), finding, source, sha, accepted, last: None, last_counts: false };
                    continue;
                }
                let id = format!("F-{}", ledger.len() + 1);
                ledger.push(Entry { id, finding, source, sha, accepted, last: None, last_counts: false });
            }
        }
        Ok(ledger)
    }

    /// The open findings as lines, for the owner.
    pub(super) fn open_findings(&self, job: &Job) -> Result<Vec<String>> {
        Ok(self.ledger(job)?.iter().filter(|e| e.is_open()).map(Entry::render).collect())
    }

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
        let runs = records::checks_for(self.c, job.id, sha)?;
        let passed = |name: &str| {
            self.project(job).is_some_and(|p| {
                p.required_checks.iter().any(|r| r == name)
                    && runs.iter().any(|r| r.name == name && r.passed() && checks::is_current(p, r))
            })
        };
        // Earlier findings get their ids from the runtime, never from an agent,
        // and none of the open ones may be left out.
        let ledger = self.ledger(job)?;
        let open: BTreeSet<&str> = ledger.iter().filter(|e| e.is_open()).map(|e| e.id.as_str()).collect();
        let given: BTreeSet<&str> = audit.prior_findings.iter().map(|e| e.id.trim()).collect();
        if let Some(unknown) = given.iter().find(|id| !ledger.iter().any(|e| e.id == **id)) {
            return Ok(Err(format!("{unknown:?} is not a finding the runtime listed for you")));
        }
        // Named in full: it may have been found while this audit ran.
        let left_out: Vec<String> = ledger
            .iter()
            .filter(|e| open.contains(e.id.as_str()) && !given.contains(e.id.as_str()))
            .map(Entry::render)
            .collect();
        if !left_out.is_empty() {
            return Ok(Err(format!(
                "prior_findings must settle every open finding: fixed or invalid with evidence, or still_open. \
                 Missing:\n{}",
                left_out.join("\n")
            )));
        }
        // What was found in a commit cannot have been fixed in that same commit.
        let fixed = audit.prior_findings.iter().filter(|e| e.disposition == Disposition::Fixed);
        if let Some(same) = fixed.filter_map(|e| ledger.iter().find(|l| l.id == e.id.trim())).find(|l| l.sha == sha) {
            return Ok(Err(format!(
                "{} was found in {}, the commit you audit, so it cannot be fixed in it: say still_open or invalid",
                same.id,
                short(sha)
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
        let open = self.open_findings(job)?;
        if !open.is_empty() {
            let how = "Settle each of them in prior_findings, by its id: {\"id\": \"F-1\", \"disposition\": \"fixed\", \
                       \"evidence\": \"…\"}. fixed and invalid need evidence you checked; otherwise still_open.";
            add(format!("Open findings of earlier rounds. {how}"), "the stored reviews and audits", &open.join("\n"));
        }
        Ok(())
    }

    /// The question when only an author could audit.
    pub(super) fn audit_question(&self, job: &Job) -> Result<String> {
        let last = self.last_audit(job)?.filter(|(_, current)| *current).map(|(audit, _)| audit);
        let who = last.as_ref().and_then(records::creator).map_or("an author", Agent::label);
        let mut question = format!(
            "Only {who} could audit this, and {who} wrote part of it. Its audit found nothing that blocks, but that is \
             weaker than an audit by another agent."
        );
        // What only an author called fixed is still open, and the owner decides with that in view.
        let open = self.open_findings(job)?;
        if !open.is_empty() {
            question.push_str(&format!("\n\nStill open, because only an author looked:\n{}", open.join("\n")));
        }
        question.push_str("\n\nAccept it?");
        Ok(question)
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
