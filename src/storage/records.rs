//! Evidence and decisions: artifacts, approvals, check results, and the things
//! done outside the database.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::{json_col, to_json};
use crate::domain::{ActionId, ActionState, Agent, Gate, GateState, JobId, Stage, TaskId, hash, new_id, now_ms};

// ---- artifacts -------------------------------------------------------------------

pub const PLAN: &str = "plan";
pub const PLAN_REVIEW: &str = "plan_review";
pub const CODE_REVIEW: &str = "code_review";
/// The quality audit of a commit and its evidence, in a supervised job.
pub const QUALITY_AUDIT: &str = "quality_audit";
/// Files a commit changes that the checks or CI run, so that a check could pass
/// because of the change itself.
pub const CHECK_FILES: &str = "check_files";
pub const RESEARCH: &str = "research";
pub const COMMIT: &str = "commit";
/// Files a commit changes although the plan does not name them.
pub const EXTRA: &str = "extra";
pub const PR_TEXT: &str = "pr_text";
pub const CI: &str = "ci";
/// What one round of repairs is about.
pub const PROBLEM: &str = "problem";
pub const REPORT: &str = "report";

#[derive(Debug, Clone)]
pub struct Artifact {
    /// Tells the order of artifacts of different kinds.
    pub id: i64,
    pub kind: String,
    pub revision: i64,
    pub subject: String,
    pub hash: String,
    pub creator: String,
    pub independent: bool,
    pub body: String,
    pub created_ms: i64,
}

impl Artifact {
    pub fn parse<T: DeserializeOwned>(&self) -> Result<T> {
        Ok(serde_json::from_str(&self.body)?)
    }
}

pub struct NewArtifact<'a> {
    pub job: JobId,
    pub kind: &'a str,
    pub subject: &'a str,
    pub creator: &'a str,
    pub task: Option<TaskId>,
    pub independent: bool,
    pub body: &'a str,
}

/// Stores it as the next revision of its kind, which it returns.
pub fn add_artifact(c: &Connection, new: &NewArtifact<'_>) -> Result<i64> {
    let sql = "SELECT coalesce(max(revision), 0) + 1 FROM artifacts WHERE job = ?1 AND kind = ?2";
    let revision: i64 = c.query_row(sql, params![new.job, new.kind], |r| r.get(0))?;
    // The revision of a plan is part of its name.
    let is_plan = new.kind == PLAN || new.kind == RESEARCH;
    let subject = if is_plan { format!("{}:v{revision}", new.kind) } else { new.subject.to_owned() };
    c.execute(
        "INSERT INTO artifacts (job, kind, revision, subject, hash, creator, task, independent, body, created_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            new.job,
            new.kind,
            revision,
            subject,
            hash(new.body),
            new.creator,
            new.task,
            new.independent,
            new.body,
            now_ms(),
        ],
    )?;
    Ok(revision)
}

fn artifact_from(r: &Row<'_>) -> rusqlite::Result<Artifact> {
    Ok(Artifact {
        id: r.get("id")?,
        kind: r.get("kind")?,
        revision: r.get("revision")?,
        subject: r.get("subject")?,
        hash: r.get("hash")?,
        creator: r.get("creator")?,
        independent: r.get("independent")?,
        body: r.get("body")?,
        created_ms: r.get("created_ms")?,
    })
}

/// The newest of its kind, about `subject` if one is given.
pub fn latest(c: &Connection, job: JobId, kind: &str, subject: Option<&str>) -> Result<Option<Artifact>> {
    let sql = "SELECT * FROM artifacts WHERE job = ?1 AND kind = ?2 AND (?3 IS NULL OR subject = ?3)
               ORDER BY revision DESC LIMIT 1";
    Ok(c.query_row(sql, params![job, kind, subject], artifact_from).optional()?)
}

pub fn artifacts(c: &Connection, job: JobId, kind: &str) -> Result<Vec<Artifact>> {
    let mut stmt = c.prepare("SELECT * FROM artifacts WHERE job = ?1 AND kind = ?2 ORDER BY revision")?;
    Ok(stmt.query_map(params![job, kind], artifact_from)?.collect::<Result<_, _>>()?)
}

// ---- approvals -------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Approval {
    pub id: String,
    pub job: Option<JobId>,
    pub chat_id: i64,
    pub thread_id: Option<i32>,
    pub gate: Gate,
    pub stage: Option<Stage>,
    pub target: Value,
    pub hash: String,
    pub state: GateState,
    pub choice: Option<String>,
    pub expires_ms: i64,
}

fn approval_from(r: &Row<'_>) -> rusqlite::Result<Approval> {
    Ok(Approval {
        id: r.get("id")?,
        job: r.get("job")?,
        chat_id: r.get("chat_id")?,
        thread_id: r.get("thread_id")?,
        gate: r.get("gate")?,
        stage: r.get("stage")?,
        target: json_col(r, "target")?,
        hash: r.get("hash")?,
        state: r.get("state")?,
        choice: r.get("choice")?,
        expires_ms: r.get("expires_ms")?,
    })
}

pub struct NewApproval<'a> {
    pub job: Option<JobId>,
    pub chat_id: i64,
    pub thread_id: Option<i32>,
    pub gate: Gate,
    pub stage: Option<Stage>,
    pub target: &'a Value,
    pub expires_ms: i64,
}

/// Ask for a decision. Returns its opaque id.
pub fn ask(c: &Connection, new: &NewApproval<'_>) -> Result<String> {
    let (id, target) = (new_id(), new.target.to_string());
    c.execute(
        "INSERT INTO approvals (id, job, chat_id, thread_id, gate, stage, target, hash, state, expires_ms, created_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9, ?10)",
        params![
            id,
            new.job,
            new.chat_id,
            new.thread_id,
            new.gate,
            new.stage,
            target,
            hash(&target),
            new.expires_ms,
            now_ms(),
        ],
    )?;
    Ok(id)
}

pub fn approval(c: &Connection, id: &str) -> Result<Option<Approval>> {
    Ok(c.query_row("SELECT * FROM approvals WHERE id = ?1", [id], approval_from).optional()?)
}

pub fn pending(c: &Connection, job: JobId) -> Result<Vec<Approval>> {
    let mut stmt =
        c.prepare("SELECT * FROM approvals WHERE job = ?1 AND state = 'pending' ORDER BY created_ms, rowid")?;
    Ok(stmt.query_map([job], approval_from)?.collect::<Result<_, _>>()?)
}

/// Close a pending approval. False if somebody was faster: each one is used
/// once.
pub fn decide(c: &Connection, id: &str, state: GateState, choice: Option<&str>, by: Option<u64>) -> Result<bool> {
    let by = by.and_then(|id| i64::try_from(id).ok());
    let changed = c.execute(
        "UPDATE approvals SET state = ?2, choice = ?3, decided_by = ?4, decided_ms = ?5
         WHERE id = ?1 AND state = 'pending'",
        params![id, state, choice, by, now_ms()],
    )?;
    Ok(changed == 1)
}

/// Whether the owner approved exactly this target.
pub fn is_approved(c: &Connection, job: JobId, gate: Gate, target: &Value) -> Result<bool> {
    // What is published or merged cannot be taken back, so an approval for that
    // does not keep.
    let sql = "SELECT count(*) FROM approvals WHERE job = ?1 AND gate = ?2 AND hash = ?3 AND state = 'approved'
               AND (gate NOT IN ('push_pr', 'merge') OR expires_ms > ?4)";
    let hash = hash(&target.to_string());
    Ok(c.query_row(sql, params![job, gate, hash, now_ms()], |r| r.get::<_, i64>(0))? > 0)
}

/// When exactly this was approved, if it was and the approval still holds.
pub fn approved_ms(c: &Connection, job: JobId, gate: Gate, target: &Value) -> Result<Option<i64>> {
    if !is_approved(c, job, gate, target)? {
        return Ok(None);
    }
    let sql = "SELECT max(decided_ms) FROM approvals WHERE job = ?1 AND gate = ?2 AND hash = ?3 AND state = 'approved'";
    Ok(c.query_row(sql, params![job, gate, hash(&target.to_string())], |r| r.get(0))?)
}

pub fn expired(c: &Connection, now: i64) -> Result<Vec<Approval>> {
    let mut stmt = c.prepare("SELECT * FROM approvals WHERE state = 'pending' AND expires_ms <= ?1")?;
    Ok(stmt.query_map([now], approval_from)?.collect::<Result<_, _>>()?)
}

// ---- checks ------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRun {
    pub name: String,
    pub sha: String,
    pub argv: Vec<String>,
    /// `passed`, `failed`, `timeout` or `error`.
    pub result: String,
    pub exit_code: Option<i32>,
    pub output_file: Option<String>,
    /// The last lines, redacted.
    pub tail: String,
    pub started_ms: i64,
    pub ended_ms: i64,
}

impl CheckRun {
    pub fn passed(&self) -> bool {
        self.result == "passed"
    }

    pub fn render(&self) -> String {
        let seconds = (self.ended_ms - self.started_ms) / 1_000;
        let code = self.exit_code.map(|c| format!(", exit code {c}")).unwrap_or_default();
        format!("{}: {}{code} ({seconds} s)", self.name, self.result)
    }
}

pub fn add_check(c: &Connection, job: JobId, run: &CheckRun) -> Result<()> {
    c.execute(
        "INSERT INTO checks (job, name, sha, argv, result, exit_code, output_file, tail, started_ms, ended_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            job,
            run.name,
            run.sha,
            to_json(&run.argv)?,
            run.result,
            run.exit_code,
            run.output_file,
            run.tail,
            run.started_ms,
            run.ended_ms,
        ],
    )?;
    Ok(())
}

/// The last run of each check for a commit.
pub fn checks_for(c: &Connection, job: JobId, sha: &str) -> Result<Vec<CheckRun>> {
    let mut stmt = c.prepare(
        "SELECT * FROM checks WHERE id IN (SELECT max(id) FROM checks WHERE job = ?1 AND sha = ?2 GROUP BY name)
         ORDER BY id",
    )?;
    let rows = stmt.query_map(params![job, sha], |r| {
        Ok(CheckRun {
            name: r.get("name")?,
            sha: r.get("sha")?,
            argv: json_col(r, "argv")?,
            result: r.get("result")?,
            exit_code: r.get("exit_code")?,
            output_file: r.get("output_file")?,
            tail: r.get("tail")?,
            started_ms: r.get("started_ms")?,
            ended_ms: r.get("ended_ms")?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

// ---- actions ------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Action {
    pub id: ActionId,
    pub job: JobId,
    pub target: String,
    pub attempts: i64,
    pub state: ActionState,
}

/// Write down what is going to be done, before it is done.
pub fn intend(c: &Connection, job: JobId, target: &str, pause_ms: i64) -> Result<ActionId> {
    let now = now_ms();
    c.execute(
        "INSERT INTO actions (job, target, state, not_before_ms, created_ms, updated_ms)
         VALUES (?1, ?2, 'queued', ?3, ?4, ?4)",
        params![job, target, now.saturating_add(pause_ms), now],
    )?;
    Ok(ActionId(c.last_insert_rowid()))
}

fn actions(c: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Action>> {
    let mut stmt = c.prepare(sql)?;
    let rows = stmt.query_map(params, |r| {
        Ok(Action {
            id: r.get("id")?,
            job: r.get("job")?,
            target: r.get("target")?,
            attempts: r.get("attempts")?,
            state: r.get("state")?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// What a job still has to do, or is doing.
pub fn open_actions(c: &Connection, job: JobId) -> Result<Vec<Action>> {
    actions(c, "SELECT * FROM actions WHERE job = ?1 AND state IN ('queued', 'running') ORDER BY id", [job])
}

/// Everything a job ever did, or is going to do.
pub fn actions_of(c: &Connection, job: JobId) -> Result<Vec<Action>> {
    actions(c, "SELECT * FROM actions WHERE job = ?1 ORDER BY id", [job])
}

pub fn due_actions(c: &Connection, now: i64) -> Result<Vec<Action>> {
    actions(c, "SELECT * FROM actions WHERE state = 'queued' AND not_before_ms <= ?1 ORDER BY id", [now])
}

pub fn action_started(c: &Connection, id: ActionId) -> Result<()> {
    let sql = "UPDATE actions SET state = 'running', attempts = attempts + 1, updated_ms = ?2 WHERE id = ?1";
    c.execute(sql, params![id, now_ms()])?;
    Ok(())
}

pub fn action_ended(c: &Connection, id: ActionId, ok: bool, result: &str) -> Result<()> {
    let state = if ok { "done" } else { "failed" };
    let sql = "UPDATE actions SET state = ?2, result = ?3, updated_ms = ?4 WHERE id = ?1";
    c.execute(sql, params![id, state, result, now_ms()])?;
    Ok(())
}

/// It did not work, or is not over yet: do it again after a pause.
pub fn action_again(c: &Connection, id: ActionId, pause_ms: i64, why: &str) -> Result<()> {
    let now = now_ms();
    let sql = "UPDATE actions SET state = 'queued', not_before_ms = ?2, result = ?3, updated_ms = ?4 WHERE id = ?1";
    c.execute(sql, params![id, now.saturating_add(pause_ms), why, now])?;
    Ok(())
}

pub fn drop_queued_actions(c: &Connection, job: JobId) -> Result<()> {
    c.execute("UPDATE actions SET state = 'failed', result = 'withdrawn' WHERE job = ?1 AND state = 'queued'", [job])?;
    Ok(())
}

/// After a crash: they are done again, and each one first looks at what is
/// already there.
pub fn restart_actions(c: &Connection) -> Result<usize> {
    Ok(c.execute("UPDATE actions SET state = 'queued', not_before_ms = 0 WHERE state = 'running'", [])?)
}

// ---- skills ------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PinnedSkill {
    pub name: String,
    pub source: String,
    pub hash: String,
    pub body: String,
}

pub fn pinned_skill(c: &Connection, job: JobId, name: &str) -> Result<Option<PinnedSkill>> {
    let sql = "SELECT name, source, hash, body FROM job_skills WHERE job = ?1 AND name = ?2";
    let row = c.query_row(sql, params![job, name], |r| {
        Ok(PinnedSkill { name: r.get(0)?, source: r.get(1)?, hash: r.get(2)?, body: r.get(3)? })
    });
    Ok(row.optional()?)
}

pub fn pin_skill(c: &Connection, job: JobId, skill: &PinnedSkill) -> Result<()> {
    c.execute(
        "INSERT OR IGNORE INTO job_skills (job, name, source, hash, body) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![job, skill.name, skill.source, skill.hash, skill.body],
    )?;
    Ok(())
}

pub fn trust_skill(c: &Connection, project: &str, name: &str, hash: &str) -> Result<()> {
    c.execute(
        "INSERT OR IGNORE INTO trusted_skills (project, name, hash, trusted_ms) VALUES (?1, ?2, ?3, ?4)",
        params![project, name, hash, now_ms()],
    )?;
    Ok(())
}

pub fn is_trusted_skill(c: &Connection, project: &str, name: &str, hash: &str) -> Result<bool> {
    let sql = "SELECT count(*) FROM trusted_skills WHERE project = ?1 AND name = ?2 AND hash = ?3";
    Ok(c.query_row(sql, [project, name, hash], |r| r.get::<_, i64>(0))? > 0)
}

/// Who wrote an artifact, if it was an agent.
pub fn creator(artifact: &Artifact) -> Option<Agent> {
    Agent::parse(&artifact.creator)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{in_memory, jobs};
    use serde_json::json;

    #[test]
    fn an_approval_is_used_once_and_only_for_its_target() {
        let c = in_memory();
        let job = jobs::sample(&c).id;
        let target = json!({ "sha": "aaa", "base": "main" });
        let new = NewApproval {
            job: Some(job),
            chat_id: -100,
            thread_id: Some(5),
            gate: Gate::Merge,
            stage: Some(Stage::Ci),
            target: &target,
            expires_ms: now_ms() + 60_000,
        };
        let id = ask(&c, &new).unwrap();
        assert!(!is_approved(&c, job, Gate::Merge, &target).unwrap());
        assert_eq!(expired(&c, new.expires_ms).unwrap().len(), 1);
        assert!(decide(&c, &id, GateState::Approved, None, Some(7)).unwrap());
        assert!(!decide(&c, &id, GateState::Rejected, None, Some(7)).unwrap(), "a second tap changes nothing");
        assert!(is_approved(&c, job, Gate::Merge, &target).unwrap());
        assert!(!is_approved(&c, job, Gate::Merge, &json!({ "sha": "bbb", "base": "main" })).unwrap());
        assert!(!is_approved(&c, job, Gate::PushPr, &target).unwrap());
    }

    #[test]
    fn an_old_approval_does_not_merge() {
        let c = in_memory();
        let job = jobs::sample(&c).id;
        let target = json!({ "sha": "aaa" });
        for (gate, still_counts) in [(Gate::Merge, false), (Gate::Plan, true)] {
            let expires_ms = 1_000;
            let new = NewApproval {
                job: Some(job),
                chat_id: -100,
                thread_id: None,
                gate,
                stage: None,
                target: &target,
                expires_ms,
            };
            let id = ask(&c, &new).unwrap();
            decide(&c, &id, GateState::Approved, None, Some(7)).unwrap();
            assert_eq!(is_approved(&c, job, gate, &target).unwrap(), still_counts, "{gate}");
        }
    }

    #[test]
    fn artifacts_count_their_revisions_and_keep_their_subject() {
        let c = in_memory();
        let job = jobs::sample(&c).id;
        let add = |kind, subject, body| {
            let new = NewArtifact { job, kind, subject, creator: "codex", task: None, independent: true, body };
            add_artifact(&c, &new).unwrap()
        };
        assert_eq!((add(PLAN, "", "{}"), add(PLAN, "", "[]")), (1, 2));
        assert_eq!(latest(&c, job, PLAN, None).unwrap().unwrap().subject, "plan:v2");
        add(CODE_REVIEW, "aaa", "{}");
        assert!(latest(&c, job, CODE_REVIEW, Some("bbb")).unwrap().is_none(), "an old review does not count");
    }

    #[test]
    fn only_the_last_run_of_a_check_counts() {
        let c = in_memory();
        let job = jobs::sample(&c).id;
        let run = |sha: &str, result: &str| CheckRun {
            name: "test".into(),
            sha: sha.into(),
            argv: vec!["true".into()],
            result: result.into(),
            exit_code: Some(0),
            output_file: None,
            tail: String::new(),
            started_ms: 0,
            ended_ms: 2_000,
        };
        add_check(&c, job, &run("aaa", "failed")).unwrap();
        add_check(&c, job, &run("aaa", "passed")).unwrap();
        add_check(&c, job, &run("bbb", "failed")).unwrap();
        let checks = checks_for(&c, job, "aaa").unwrap();
        assert_eq!(checks, [run("aaa", "passed")]);
        assert!(checks_for(&c, job, "ccc").unwrap().is_empty());
    }
}
