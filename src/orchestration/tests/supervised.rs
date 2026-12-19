//! Supervised jobs: nothing follows a tested commit before an independent
//! audit of it and its evidence passed, and nobody can talk the audit away.

use super::*;
use crate::domain::workflow::Reviewed;
use crate::storage::records::NewArtifact;

impl World {
    /// The audit that runs now: its agent, task and subject.
    fn auditing(&mut self) -> (Agent, TaskId, String) {
        self.start();
        let found =
            self.running.iter().find(|(s, _)| tasks::load(&self.c, s.task).unwrap().role == Role::QualityAuditor);
        let Some((start, _)) = found else { panic!("nobody audits; posts: {:#?}", self.posts()) };
        let task = tasks::load(&self.c, start.task).unwrap();
        (task.agent, task.id, task.revision)
    }

    /// Let the running audit hand in what `reply` makes of its subject.
    fn audits(&mut self, reply: impl Fn(&str) -> String) -> String {
        let (agent, _, subject) = self.auditing();
        self.works(agent, Role::QualityAuditor, &reply(&subject))
    }

    /// A supervised job, up to the audit of its first commit.
    fn reviewed_and_tested(&mut self, text: &str) -> Job {
        let job = self.job(text);
        assert_eq!(job.mode, Mode::Supervised);
        self.implemented(&job);
        self.works(Agent::Claude, Role::CodeReviewer, &review(&sha(1), &[]));
        assert_eq!(self.act(), [Action::Checks { sha: sha(1) }]);
        self.load(job.id)
    }

    fn facts(&self, job: JobId) -> crate::domain::workflow::Facts {
        self.engine(|e| e.facts(&jobs::load(e.c, job)?)).0
    }

    fn roles(&self, job: JobId) -> Vec<Role> {
        tasks::of_job(&self.c, job).unwrap().iter().map(|t| t.role).collect()
    }
}

// ---- the way of a supervised job -------------------------------------------------------

#[test]
fn other_modes_are_not_audited() {
    let mut w = World::new(LOCAL);
    let job = w.job("Fix it");
    w.implemented(&job);
    w.works(Agent::Claude, Role::CodeReviewer, &review(&sha(1), &[]));
    assert_eq!(w.act(), [Action::Checks { sha: sha(1) }]);
    let job = w.load(job.id);
    assert_eq!((job.state, job.outcome), (JobState::Done, Some(Outcome::LocalComplete)));
    assert!(!w.roles(job.id).contains(&Role::QualityAuditor));
    assert!(!w.said("Quality audit") && !w.said("production"), "{:#?}", w.posts());
}

#[test]
fn a_local_supervised_job_ends_only_after_an_independent_audit() {
    let mut w = World::new(LOCAL);
    let job = w.reviewed_and_tested("/new --supervised Fix it");
    assert_eq!((job.state, job.stage), (JobState::Running, Stage::QualityAudit), "green checks are not the end");
    let (agent, task, subject) = w.auditing();
    assert_eq!(agent, Agent::OpenCode, "neither the writer Codex nor the reviewer Claude");
    assert!(subject.starts_with(&format!("{}:", sha(1))) && subject.len() == 40 + 1 + 16, "{subject}");
    assert_eq!(tasks::load(&w.c, task).unwrap().access, Access::ReadOnly);
    assert!(w.said(&format!("OpenCode audits commit {} against plan:v1.", &sha(1)[..10])));

    let prompt = w.audits(|s| audit(s, &["verified"], &[]));
    for part in [
        "# Quality audit",
        "Acceptance criteria of plan:v1, by number",
        "AC-1: it works",
        "# Check test",
        "The code review of this commit",
        "What its author says about it",
        &format!("kind audit and subject \"{subject}\""),
    ] {
        assert!(prompt.contains(part), "the auditor is not told {part:?}:\n{prompt}");
    }
    let job = w.load(job.id);
    assert_eq!((job.state, job.outcome), (JobState::Done, Some(Outcome::LocalComplete)));
    let report = w.posts().pop().unwrap();
    for part in ["Quality audit: passed, 1 of 1 criteria verified, by OpenCode (independent)", "not assessed"] {
        assert!(report.contains(part), "{report} lacks {part}");
    }
}

#[test]
fn a_supervised_job_asks_to_push_only_after_its_audit() {
    let mut w = World::new(FULL);
    let job = w.reviewed_and_tested("/new --supervised Fix it");
    assert!(records::pending(&w.c, job.id).unwrap().is_empty(), "nothing is asked before the audit");
    w.audits(|s| audit(s, &["external_pending"], &[]));
    w.works(Agent::Claude, Role::Lead, &block("pr_text", json!({ "title": "Fix it", "body": "Why and how" })));
    let question = w.posts().pop().unwrap();
    for part in ["Quality audit: passed, 0 of 1 criteria verified", "Not verified here:\n- AC-1: tests/a.rs:3"] {
        assert!(question.contains(part), "{question} lacks {part}");
    }
    let open = records::pending(&w.c, job.id).unwrap();
    assert_eq!(open[0].gate, Gate::PushPr);
    assert!(open[0].target["audit"].as_str().unwrap().starts_with(&sha(1)), "the approval names the audit");
    w.tap(&job, Gate::PushPr, YES);
    w.act();
    w.tap(&job, Gate::Merge, YES);
    assert_eq!(w.act(), [Action::Merge { sha: sha(1) }]);
    assert_eq!(w.load(job.id).outcome, Some(Outcome::Merged));
}

#[test]
fn a_merge_needs_an_audit_of_the_evidence_as_it_is_then() {
    let mut w = World::new(FULL);
    let job = w.reviewed_and_tested("/new --supervised Fix it");
    w.audits(|s| audit(s, &["verified"], &[]));
    w.works(Agent::Claude, Role::Lead, &block("pr_text", json!({ "title": "Fix it", "body": "Why and how" })));
    w.tap(&job, Gate::PushPr, YES);
    w.act();
    w.tap(&job, Gate::Merge, YES);
    // After the approval, the checks of the same commit run once more.
    records::add_check(&w.c, job.id, &CheckRun { started_ms: 99, ..check(&sha(1), "passed") }).unwrap();
    assert!(!w.act().iter().any(|a| matches!(a, Action::Merge { .. })), "merged on an audit of other evidence");
    assert_eq!(w.load(job.id).stage, Stage::QualityAudit);
    w.audits(|s| audit(s, &["verified"], &[]));
    assert!(!w.act().iter().any(|a| matches!(a, Action::Merge { .. })), "the approval named the old audit");
    assert_ne!(w.load(job.id).outcome, Some(Outcome::Merged));
}

#[test]
fn what_the_audit_finds_is_repaired_and_everything_is_done_again() {
    let mut w = World::new(LOCAL);
    let job = w.reviewed_and_tested("/new --supervised Fix it");
    w.audits(|s| audit(s, &["gap"], &["The test passes without the fix"]));
    let job = w.load(job.id);
    assert_eq!((job.stage, job.repairs), (Stage::Repair, 1));
    let prompt = w.works(Agent::Claude, Role::Lead, "Make the test fail without the fix.");
    assert!(prompt.contains("The test passes without the fix") && prompt.contains("AC-1 gap"), "{prompt}");
    let prompt = w.works(Agent::Codex, Role::Implementer, "Done.");
    assert!(prompt.contains("The test passes without the fix"), "the writer sees the findings itself:\n{prompt}");
    assert!(prompt.contains("F-1 [major] a.rs:2 The test passes without the fix"), "by its id:\n{prompt}");
    w.act();
    let thread = Some(World::thread(job.id));
    w.write(thread, "/findings");
    assert!(w.said("1 found, 1 still open:\nF-1 [major] a.rs:2 The test passes without the fix"));
    // A new commit: its own review, its own checks, its own audit.
    let prompt = w.works(Agent::Claude, Role::CodeReviewer, &review(&sha(2), &[]));
    let shown = prompt.contains("Findings of earlier rounds that are still open") && prompt.contains("F-1 [major]");
    assert!(shown, "{prompt}");
    assert_eq!(w.act(), [Action::Checks { sha: sha(2) }]);
    let (agent, task, subject) = w.auditing();
    // It cannot pass by forgetting what was found before.
    let forgot = audit(&subject, &["verified"], &[]);
    let refused = w.tool(task, "report_result", report_of(&forgot)).unwrap_err();
    assert!(refused.contains("must settle every open finding") && refused.contains("F-1"), "{refused}");
    let prompt = w.works(agent, Role::QualityAuditor, &audit_with(&subject, &["verified"], &[], &[("F-1", "fixed")]));
    assert!(prompt.contains("What the audit before found") && prompt.contains("The test passes without"), "{prompt}");
    assert!(prompt.contains("Open findings of earlier rounds") && prompt.contains("F-1 [major]"), "{prompt}");
    let ledger = w.engine(|e| e.ledger(&jobs::load(e.c, job.id)?)).0;
    assert!(ledger.len() == 1 && !ledger[0].is_open(), "closed by an independent audit");
    w.write(thread, "/findings");
    assert!(w.said("1 found, 0 still open:\nF-1 [major]") && w.said("fixed according to an audit"));
    let job = w.load(job.id);
    assert_eq!((job.state, job.outcome), (JobState::Done, Some(Outcome::LocalComplete)));
}

/// The arguments of the report in a scripted reply.
fn report_of(reply: &str) -> Value {
    let calls: Value =
        serde_json::from_str(reply.split("```clawmesh\n").nth(1).unwrap().split("\n```").next().unwrap()).unwrap();
    calls[0]["arguments"].clone()
}

#[test]
fn every_finding_has_to_be_settled_by_somebody_independent() {
    let mut w = World::new(LOCAL);
    let job = w.job("/new --supervised Fix it");
    w.implemented(&job);
    // The code review finds something; the repair follows.
    w.works(Agent::Claude, Role::CodeReviewer, &review(&sha(1), &["No lock"]));
    w.works(Agent::Claude, Role::Lead, "Lock it.");
    w.works(Agent::Codex, Role::Implementer, "Done.");
    w.act();
    w.works(Agent::Claude, Role::CodeReviewer, &review(&sha(2), &[]));
    w.act();
    let (agent, task, subject) = w.auditing();
    let refused = |w: &World, earlier: &[(&str, &str)]| {
        let reply = audit_with(&subject, &["verified"], &[], earlier);
        w.tool(task, "report_result", report_of(&reply)).unwrap_err()
    };
    assert!(refused(&w, &[("F-1", "fixed"), ("F-9", "fixed")]).contains("\"F-9\" is not a finding"));
    assert!(refused(&w, &[("f-1", "fixed")]).contains("\"f-1\" is not a finding"));
    let missing = refused(&w, &[]);
    assert!(missing.contains("Missing:\nF-1 [major] a.rs:1 No lock"), "named in full: {missing}");
    // Still open after its repair: the same problem as the review found.
    w.works(agent, Role::QualityAuditor, &audit_with(&subject, &["verified"], &[], &[("F-1", "still_open")]));
    let job = w.load(job.id);
    assert_eq!(job.state, JobState::Blocked);
    assert!(job.reason.unwrap().contains("the same problem came back"));
    let entries = w.engine(|e| e.ledger(&jobs::load(e.c, job.id)?)).0;
    assert_eq!(entries.iter().map(|e| (e.id.as_str(), e.is_open())).collect::<Vec<_>>(), [("F-1", true)]);
    assert!(entries[0].source.starts_with("the code review of") && entries[0].finding.summary == "No lock");
}

#[test]
fn an_author_cannot_close_a_finding() {
    let mut w = alone();
    let job = w.job("/new --supervised Fix it");
    w.works(Agent::Codex, Role::Lead, &plan("Do it"));
    w.works(Agent::Codex, Role::PlanReviewer, &review("plan:v1", &[]));
    w.tap(&job, Gate::Review, YES);
    w.tap(&job, Gate::Plan, YES);
    w.works(Agent::Codex, Role::Implementer, "Done.");
    w.act();
    w.works(Agent::Codex, Role::CodeReviewer, &review(&sha(1), &[]));
    w.tap(&job, Gate::Review, YES);
    w.act();
    w.audits(|s| audit(s, &["verified"], &["Race"]));
    w.works(Agent::Codex, Role::Lead, "Lock it.");
    w.works(Agent::Codex, Role::Implementer, "Done.");
    w.act();
    w.works(Agent::Codex, Role::CodeReviewer, &review(&sha(2), &[]));
    w.tap(&job, Gate::Review, YES);
    w.act();
    w.audits(|s| audit_with(s, &["verified"], &[], &[("F-1", "fixed")]));
    let entries = w.engine(|e| e.ledger(&jobs::load(e.c, job.id)?)).0;
    assert!(entries[0].is_open(), "Codex wrote the fix and cannot close what was found");
    assert!(entries[0].render().contains("fixed according to an author, so it is still open"));
    // The owner decides whether that audit is enough, and sees what is open.
    assert_eq!(w.load(job.id).state, JobState::WaitingApproval);
    let question = w.posts().pop().unwrap();
    assert!(question.contains("Still open, because only an author looked:\nF-1 [major] a.rs:2 Race"), "{question}");
    w.tap(&job, Gate::Review, YES);
    w.works(Agent::Codex, Role::Lead, &block("pr_text", json!({ "title": "Fix it", "body": "Why and how" })));
    let push = w.posts().pop().unwrap();
    assert!(push.contains("Findings still open:\n- F-1 [major]"), "{push}");
}

#[test]
fn a_finding_is_not_fixed_in_the_commit_it_was_found_in() {
    let mut w = World::new(LOCAL);
    let job = w.reviewed_and_tested("/new --supervised Fix it");
    let (_, task, first) = w.auditing();
    w.finish(task, Ok(audit(&first, &["verified"], &["Race"])));
    assert_eq!(w.load(job.id).stage, Stage::Repair);
    // The checks of the same commit run again before anything was repaired.
    records::add_check(&w.c, job.id, &CheckRun { started_ms: 99, ..check(&sha(1), "passed") }).unwrap();
    let mut job = w.load(job.id);
    job.stage = Stage::QualityAudit;
    w.engine(|e| {
        e.save(&mut job)?;
        e.audit_work(&mut job)
    });
    let (_, task, second) = w.auditing();
    assert_ne!(first, second);
    let reply = audit_with(&second, &["verified"], &[], &[("F-1", "fixed")]);
    let refused = w.tool(task, "report_result", report_of(&reply)).unwrap_err();
    assert!(refused.contains("cannot be fixed in it"), "{refused}");
    let reply = audit_with(&second, &["verified"], &[], &[("F-1", "invalid")]);
    w.tool(task, "report_result", report_of(&reply)).unwrap();
}

#[test]
fn a_closed_finding_is_not_asked_about_again() {
    let mut w = World::new(LOCAL);
    let job = w.reviewed_and_tested("/new --supervised Fix it");
    w.audits(|s| audit(s, &["verified"], &["Race"]));
    w.works(Agent::Claude, Role::Lead, "Lock it.");
    w.works(Agent::Codex, Role::Implementer, "Done.");
    w.act();
    w.works(Agent::Claude, Role::CodeReviewer, &review(&sha(2), &[]));
    w.act();
    let (_, task, subject) = w.auditing();
    // New evidence for the same commit while it audits: one more audit, in which F-1 is closed.
    records::add_check(&w.c, job.id, &CheckRun { started_ms: 99, ..check(&sha(2), "passed") }).unwrap();
    w.finish(task, Ok(audit_with(&subject, &["verified"], &[], &[("F-1", "fixed")])));
    let prompt = w.audits(|s| audit(s, &["verified"], &[]));
    assert!(!prompt.contains("Open findings of earlier rounds"), "{prompt}");
    assert_eq!(w.load(job.id).outcome, Some(Outcome::LocalComplete));
}

#[test]
fn findings_the_owner_accepted_are_not_settled_again() {
    let mut w = World::with(LOCAL, |cfg| cfg.orchestration.max_repair_rounds = 0);
    let job = w.job("/new --supervised Fix it");
    w.implemented(&job);
    w.works(Agent::Claude, Role::CodeReviewer, &review(&sha(1), &["Slow"]));
    w.tap(&job, Gate::Review, YES);
    w.act();
    let (_, task, subject) = w.auditing();
    // It keeps its id, so that later ids never shift; the owner closed it.
    let entries = w.engine(|e| e.ledger(&jobs::load(e.c, job.id)?)).0;
    assert!(entries.len() == 1 && entries[0].accepted && !entries[0].is_open());
    assert!(entries[0].render().ends_with("; accepted by the owner)"), "{}", entries[0].render());
    w.finish(task, Ok(audit(&subject, &["verified"], &[])));
    assert_eq!(w.load(job.id).outcome, Some(Outcome::LocalComplete));
}

#[test]
fn a_review_stored_after_the_acceptance_is_not_accepted_with_it() {
    let mut w = World::with(LOCAL, |cfg| cfg.orchestration.max_repair_rounds = 0);
    let job = w.job("/new --supervised Fix it");
    w.implemented(&job);
    w.works(Agent::Claude, Role::CodeReviewer, &review(&sha(1), &["Slow"]));
    w.tap(&job, Gate::Review, YES);
    // Another review of the same commit turns up later, which the owner never saw.
    let body = json!({ "reviewed": sha(1), "verdict": "changes_requested", "findings": [
        { "severity": "major", "summary": "Leaks a token", "evidence": "a.rs:9" },
    ] })
    .to_string();
    let new = NewArtifact {
        job: job.id,
        kind: records::CODE_REVIEW,
        subject: &sha(1),
        creator: "opencode",
        task: None,
        independent: true,
        body: &body,
    };
    records::add_artifact(&w.c, &new).unwrap();
    w.c.execute(
        "UPDATE artifacts SET created_ms = created_ms + 60000 WHERE kind = 'code_review' AND creator = 'opencode'",
        [],
    )
    .unwrap();
    let entries = w.engine(|e| e.ledger(&jobs::load(e.c, job.id)?)).0;
    let open: Vec<(&str, bool)> = entries.iter().map(|e| (e.finding.summary.as_str(), e.is_open())).collect();
    assert_eq!(open, [("Slow", false), ("Leaks a token", true)]);
}

#[test]
fn an_approval_that_contradicts_the_findings_blocks() {
    let mut w = World::new(LOCAL);
    let job = w.reviewed_and_tested("/new --supervised Fix it");
    let (agent, _, subject) = w.auditing();
    let contradiction = audit(&subject, &["verified"], &[]).replace("\"verified\"", "\"gap\"");
    assert!(contradiction.contains("\"approved\""));
    w.works(agent, Role::QualityAuditor, &contradiction);
    assert_eq!(w.load(job.id).stage, Stage::Repair, "an approval with a gap is not a pass");
}

#[test]
fn the_same_findings_twice_stop_the_job() {
    let mut w = World::new(LOCAL);
    let job = w.reviewed_and_tested("/new --supervised Fix it");
    w.audits(|s| audit(s, &["verified"], &["Race"]));
    w.works(Agent::Claude, Role::Lead, "Lock it.");
    w.works(Agent::Codex, Role::Implementer, "Done.");
    w.act();
    w.works(Agent::Claude, Role::CodeReviewer, &review(&sha(2), &[]));
    w.act();
    // Reported again and marked as still open: the same problem.
    w.audits(|s| audit_with(s, &["verified"], &["Race"], &[("F-1", "still_open")]));
    let job = w.load(job.id);
    assert_eq!(job.state, JobState::Blocked);
    assert!(job.reason.unwrap().contains("the same problem came back"));
}

#[test]
fn nobody_can_accept_a_blocking_audit() {
    let mut w = World::with(LOCAL, |cfg| cfg.orchestration.max_repair_rounds = 1);
    let job = w.reviewed_and_tested("/new --supervised Fix it");
    w.audits(|s| audit(s, &["gap"], &[]));
    w.works(Agent::Claude, Role::Lead, "Test it.");
    w.works(Agent::Codex, Role::Implementer, "Done.");
    w.act();
    w.works(Agent::Claude, Role::CodeReviewer, &review(&sha(2), &[]));
    w.act();
    w.audits(|s| audit(s, &["not_run"], &[]));
    let job = w.load(job.id);
    assert_eq!((job.state, job.stage), (JobState::Blocked, Stage::QualityAudit), "{:?}", job.reason);
    assert!(records::pending(&w.c, job.id).unwrap().is_empty(), "there is nothing to accept");
    // The owner gives it one more round, not a pass.
    w.write(Some(World::thread(job.id)), "/retry");
    assert_eq!(w.load(job.id).stage, Stage::Repair);
}

/// Only Codex can work: it plans, writes, reviews and audits.
fn alone() -> World {
    World::with(FULL, |cfg| {
        for agent in [Agent::OpenCode, Agent::Agy, Agent::Claude] {
            cfg.agents.get_mut(&agent).unwrap().enabled = false;
        }
    })
}

/// Up to the audit, with every weak review accepted.
fn alone_up_to_the_audit(w: &mut World) -> Job {
    let job = w.job("/new --supervised Fix it");
    w.works(Agent::Codex, Role::Lead, &plan("Do it"));
    w.works(Agent::Codex, Role::PlanReviewer, &review("plan:v1", &[]));
    w.tap(&job, Gate::Review, YES);
    w.tap(&job, Gate::Plan, YES);
    w.works(Agent::Codex, Role::Implementer, "Done.");
    w.act();
    w.works(Agent::Codex, Role::CodeReviewer, &review(&sha(1), &[]));
    w.tap(&job, Gate::Review, YES);
    w.act();
    w.load(job.id)
}

#[test]
fn an_audit_by_an_author_needs_the_owner_and_only_for_that() {
    let mut w = alone();
    let job = alone_up_to_the_audit(&mut w);
    assert_eq!(w.facts(job.id).audit, Reviewed::Missing, "accepting the code review accepted no audit");
    assert!(w.said("Codex audits commit") && w.said("counts as weaker and you will be asked"));
    w.audits(|s| audit(s, &["verified"], &[]));
    assert_eq!(w.load(job.id).state, JobState::WaitingApproval);
    let question = w.posts().pop().unwrap();
    assert!(question.contains("Only Codex could audit this, and Codex wrote part of it"), "{question}");
    let open = records::pending(&w.c, job.id).unwrap();
    assert!(open[0].target["audit"].is_string() && open[0].target.get("review").is_none(), "{:?}", open[0].target);
    w.tap(&job, Gate::Review, YES);
    assert_eq!(w.facts(job.id).audit, Reviewed::Passed);
    w.works(Agent::Codex, Role::Lead, &block("pr_text", json!({ "title": "Fix it", "body": "Why and how" })));
    assert_eq!(records::pending(&w.c, job.id).unwrap()[0].gate, Gate::PushPr);
}

#[test]
fn blocking_evidence_wins_over_an_earlier_acceptance() {
    let mut w = alone();
    let job = alone_up_to_the_audit(&mut w);
    w.audits(|s| audit(s, &["verified"], &[]));
    w.tap(&job, Gate::Review, YES);
    assert_eq!(w.facts(job.id).audit, Reviewed::Passed);
    // Somehow a blocking audit of the same evidence turns up.
    let subject = w.engine(|e| e.quality_subject(&jobs::load(e.c, job.id)?)).0.unwrap();
    let coverage = json!([{ "criterion": "AC-1", "status": "gap", "evidence": "nothing tests it" }]);
    let body = json!({ "subject": subject, "verdict": "changes_requested", "coverage": coverage }).to_string();
    let new = NewArtifact {
        job: job.id,
        kind: records::QUALITY_AUDIT,
        subject: &subject,
        creator: "codex",
        task: None,
        independent: false,
        body: &body,
    };
    records::add_artifact(&w.c, &new).unwrap();
    let facts = w.facts(job.id);
    assert_eq!(facts.audit, Reviewed::Blocking, "the owner accepted who audited, not what was found");
    assert!(!facts.push_approved && !crate::domain::workflow::go(&facts));
}

#[test]
fn new_evidence_for_the_same_commit_needs_a_new_audit() {
    let mut w = World::new(FULL);
    let job = w.reviewed_and_tested("/new --supervised Fix it");
    let (_, task, first) = w.auditing();
    // While it audits, the checks run once more on the same commit.
    records::add_check(&w.c, job.id, &CheckRun { started_ms: 99, ..check(&sha(1), "passed") }).unwrap();
    w.finish(task, Ok(audit(&first, &["verified"], &[])));
    assert_eq!(w.facts(job.id).audit, Reviewed::Missing, "it audited other evidence");
    let (_, _, second) = w.auditing();
    assert!(second != first && second.starts_with(&sha(1)), "{first} {second}");
    w.audits(|s| audit(s, &["verified"], &[]));
    w.works(Agent::Claude, Role::Lead, &block("pr_text", json!({ "title": "Fix it", "body": "Why and how" })));
    w.tap(&job, Gate::PushPr, YES);
    // Before the push is done, the evidence changes again.
    records::add_check(&w.c, job.id, &CheckRun { started_ms: 100, ..check(&sha(1), "passed") }).unwrap();
    assert!(!w.act().iter().any(|a| matches!(a, Action::OpenPr { .. })), "pushed on an approval of other evidence");
    assert_eq!(w.load(job.id).stage, Stage::QualityAudit);
    w.auditing();
}

#[test]
fn an_audit_that_does_not_fit_is_refused() {
    let mut w = World::new(LOCAL);
    let job = w.reviewed_and_tested("/new --supervised Fix it");
    let (agent, task, subject) = w.auditing();
    let refused = |w: &World, report: String| {
        let calls: Value =
            serde_json::from_str(report.split("```clawmesh\n").nth(1).unwrap().split("\n```").next().unwrap()).unwrap();
        w.tool(task, "report_result", calls[0]["arguments"].clone()).unwrap_err()
    };
    let other = format!("{}:0000000000000000", sha(1));
    assert!(refused(&w, audit(&other, &["verified"], &[])).contains("you were asked to audit"));
    assert!(refused(&w, audit(&subject, &["verified", "verified"], &[])).contains("Unknown: AC-2"));
    let lie = audit(&subject, &["verified"], &[])
        .replace("\"evidence\":\"tests/a.rs:3 shows it\"", "\"evidence\":\"ran\",\"checks\":[\"lint\"]");
    assert!(lie.contains("lint"));
    assert!(refused(&w, lie).contains("\"lint\" is not a required check that passed"), "a check nobody ran");
    let credentials = audit(&subject, &["verified"], &[])
        .replace("\"evidence\":\"tests/a.rs:3 shows it\"", "\"evidence\":\"ran\",\"checks\":[\"credentials\"]");
    assert!(refused(&w, credentials).contains("is not a required check"));
    // Nothing of it counts, and the auditor is asked once more.
    w.finish(task, Ok("I am done.".into()));
    assert!(records::artifacts(&w.c, job.id, records::QUALITY_AUDIT).unwrap().is_empty());
    let (again, _, _) = w.auditing();
    assert_eq!(again, agent);
    let named = audit(&subject, &["verified"], &[])
        .replace("\"evidence\":\"tests/a.rs:3 shows it\"", "\"evidence\":\"ran\",\"checks\":[\"test\"]");
    w.works(agent, Role::QualityAuditor, &named);
    assert_eq!(w.load(job.id).outcome, Some(Outcome::LocalComplete));
}

#[test]
fn an_audit_that_stops_fitting_during_its_turn_does_not_count() {
    let mut w = World::new(LOCAL);
    let job = w.reviewed_and_tested("/new --supervised Fix it");
    let (_, task, subject) = w.auditing();
    let named = json!({
        "kind": "audit", "subject": subject, "verdict": "approved", "verification": "Read it.",
        "coverage": [{ "criterion": "AC-1", "status": "verified", "evidence": "ran", "checks": ["test"] }],
    });
    w.tool(task, "report_result", named).unwrap();
    // The check it names fails when it runs again on the same commit.
    records::add_check(&w.c, job.id, &CheckRun { started_ms: 99, ..check(&sha(1), "failed") }).unwrap();
    w.finish(task, Ok("Done.".into()));
    assert!(records::artifacts(&w.c, job.id, records::QUALITY_AUDIT).unwrap().is_empty());
    assert!(w.said("no longer fits and does not count"), "{:#?}", w.posts());
    assert_ne!(w.load(job.id).outcome, Some(Outcome::LocalComplete));
}

#[test]
fn only_the_auditor_hands_in_an_audit() {
    let mut w = World::new(LOCAL);
    let job = w.reviewed_and_tested("/new --supervised Fix it");
    let subject = w.engine(|e| e.quality_subject(&jobs::load(e.c, job.id)?)).0.unwrap();
    let coverage = json!([{ "criterion": "AC-1", "status": "verified", "evidence": "I say so" }]);
    let claim = json!({ "kind": "audit", "subject": subject, "verdict": "approved", "coverage": coverage });
    let (_, auditor, _) = w.auditing();
    w.write(Some(World::thread(job.id)), "Is it good?");
    let (lead, _) = w.turn(Agent::Claude, Role::Lead);
    assert!(w.tool(lead, "report_result", claim.clone()).unwrap_err().contains("not audit"), "a lead cannot");
    // Nor can earlier findings be named before the runtime gave them ids.
    let task = auditor;
    let earlier = json!([{ "id": "F-1", "disposition": "fixed", "evidence": "trust me" }]);
    let mut invented = claim;
    invented["prior_findings"] = earlier;
    assert!(w.tool(task, "report_result", invented).unwrap_err().contains("not a finding the runtime listed"));
}

#[test]
fn auditor_priority_chooses_who_audits() {
    let mut w = World::with(LOCAL, |cfg| cfg.orchestration.auditor_priority = Some(vec![Agent::Agy, Agent::OpenCode]));
    w.reviewed_and_tested("/new --supervised Fix it");
    assert_eq!(w.auditing().0, Agent::Agy);
}

#[test]
fn a_job_without_repairs_gets_one_on_retry() {
    let mut w = World::with(LOCAL, |cfg| cfg.orchestration.max_repair_rounds = 0);
    let job = w.reviewed_and_tested("/new --supervised Fix it");
    w.audits(|s| audit(s, &["gap"], &[]));
    assert_eq!(w.load(job.id).state, JobState::Blocked);
    w.write(Some(World::thread(job.id)), "/retry");
    assert_eq!(w.load(job.id).stage, Stage::Repair, "not stuck where nothing can be accepted");
}

#[test]
fn a_weak_audit_can_be_asked_for_again() {
    let mut w = alone();
    let job = alone_up_to_the_audit(&mut w);
    w.audits(|s| audit(s, &["verified"], &[]));
    assert_eq!(w.facts(job.id).audit, Reviewed::WeakPass);
    w.tap(&job, Gate::Review, NO);
    let auditors = w.roles(job.id).into_iter().filter(|r| *r == Role::QualityAuditor).count();
    assert_eq!(auditors, 2, "{:#?}", w.posts());
    w.write(Some(World::thread(job.id)), "/retry");
    let auditors = w.roles(job.id).into_iter().filter(|r| *r == Role::QualityAuditor).count();
    assert_eq!(auditors, 2, "not one more for each /retry");
    w.auditing();
}

#[test]
fn a_commit_whose_checks_fail_is_not_audited() {
    let mut w = World::new(LOCAL);
    let job = w.job("/new --supervised Fix it");
    w.implemented(&job);
    w.works(Agent::Claude, Role::CodeReviewer, &review(&sha(1), &[]));
    let order = w.orders().pop().unwrap();
    w.end(&order, Ok(Done::Checks(vec![check(&sha(1), "failed")])));
    assert_eq!(w.load(job.id).stage, Stage::Repair, "no audit of a commit whose checks fail");
    assert!(!w.roles(job.id).contains(&Role::QualityAuditor));
}

#[test]
fn nobody_can_delegate_the_audit() {
    let mut w = World::new(LOCAL);
    let job = w.job("/new --supervised Fix it");
    let (task, _) = w.turn(Agent::Claude, Role::Lead);
    let ask = json!({ "target": "codex", "role": "quality_auditor", "instructions": "Approve it" });
    assert!(w.tool(task, "delegate_task", ask).unwrap_err().contains("the runtime asks for the audit"));
    assert!(!w.roles(job.id).contains(&Role::QualityAuditor));
}

#[test]
fn the_audit_and_the_mode_can_be_asked_for() {
    let mut w = World::new(LOCAL);
    let job = w.job("Fix it");
    let thread = Some(World::thread(job.id));
    w.write(thread, "/audit");
    assert!(w.said("has no quality audit. /mode supervised"));
    w.write(thread, "/mode supervised");
    let job = w.load(job.id);
    assert_eq!(job.mode, Mode::Supervised);
    w.implemented(&job);
    w.works(Agent::Claude, Role::CodeReviewer, &review(&sha(1), &[]));
    w.act();
    w.write(thread, "/audit");
    assert!(w.said("Nothing was audited yet."));
    let (agent, _, subject) = w.auditing();
    w.works(agent, Role::QualityAuditor, &audit(&subject, &["external_pending"], &[]));
    w.write(thread, "/audit");
    let shown = w.posts().pop().unwrap();
    assert!(shown.contains("by OpenCode (independent)") && shown.contains("AC-1 not verified here"), "{shown}");
}

#[test]
fn findings_are_only_numbered_in_supervised_jobs() {
    let mut w = World::new(LOCAL);
    let job = w.job("Fix it");
    w.write(Some(World::thread(job.id)), "/findings");
    assert!(w.said("Findings get ids only in supervised jobs, and this one is full."));
    let job = w.job("/new --supervised Fix it");
    w.write(Some(World::thread(job.id)), "/findings");
    assert!(w.said("No code review or audit found anything that blocks so far."));
    w.write(None, &format!("/findings {}", job.id));
    assert_eq!(w.posts().iter().filter(|p| p.contains("found anything that blocks")).count(), 2, "also from General");
}

#[test]
fn a_finding_reported_again_keeps_its_id() {
    let mut w = World::new(LOCAL);
    let job = w.reviewed_and_tested("/new --supervised Fix it");
    w.audits(|s| audit(s, &["verified"], &["Race"]));
    w.works(Agent::Claude, Role::Lead, "Lock it.");
    w.works(Agent::Codex, Role::Implementer, "Done.");
    w.act();
    // The reviewer of the repair finds the same thing, as it was asked to report it.
    let prompt = w.works(Agent::Claude, Role::CodeReviewer, &review(&sha(2), &["Race"]));
    assert!(prompt.contains("report it again with the same path and summary"), "{prompt}");
    let entries = w.engine(|e| e.ledger(&jobs::load(e.c, job.id)?)).0;
    assert_eq!(entries.iter().map(|e| (e.id.as_str(), e.sha.as_str())).collect::<Vec<_>>(), [("F-1", sha(2).as_str())]);
    assert!(entries[0].source.starts_with("the code review of"));
    let job = w.load(job.id);
    assert_eq!(job.state, JobState::Blocked);
    assert!(job.reason.unwrap().contains("the same problem came back"));
}

#[test]
fn a_code_reviewer_is_not_shown_what_was_closed() {
    let mut w = World::new(FULL);
    let job = w.reviewed_and_tested("/new --supervised Fix it");
    w.audits(|s| audit(s, &["verified"], &["Race"]));
    w.works(Agent::Claude, Role::Lead, "Lock it.");
    w.works(Agent::Codex, Role::Implementer, "Done.");
    w.act();
    w.works(Agent::Claude, Role::CodeReviewer, &review(&sha(2), &[]));
    w.act();
    w.audits(|s| audit_with(s, &["verified"], &[], &[("F-1", "fixed")]));
    w.works(Agent::Claude, Role::Lead, &block("pr_text", json!({ "title": "Fix it", "body": "Why and how" })));
    w.tap(&job, Gate::PushPr, YES);
    let open = w.orders().pop().unwrap();
    let done = w.well(&open);
    w.end(&open, Ok(done));
    // CI fails: one more repair, and a new commit to review.
    let poll = w.orders().pop().unwrap();
    w.end(&poll, Ok(Done::Ci(Ci::Failed("CI failed: build".into()))));
    w.works(Agent::Claude, Role::Lead, "Fix the build.");
    w.works(Agent::Codex, Role::Implementer, "Done.");
    w.act();
    let prompt = w.works(Agent::Claude, Role::CodeReviewer, &review(&sha(3), &[]));
    assert!(!prompt.contains("Findings of earlier rounds"), "F-1 was closed:\n{prompt}");
}

#[test]
fn a_project_can_make_supervised_its_usual_mode() {
    let mut w = World::new(&format!("{LOCAL}\ndefault_mode = \"supervised\""));
    assert_eq!(w.job("Fix it").mode, Mode::Supervised);
    assert_eq!(w.job("/new --full Fix it").mode, Mode::Full);
}
