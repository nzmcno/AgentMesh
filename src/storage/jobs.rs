//! Jobs and their journal.

use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, Row, named_params, params};

use super::records;
use crate::domain::{Agent, Completion, JobId, JobState, Mode, Outcome, Stage, TaskId, now_ms};
use crate::workspace::Folders;

/// One row of `jobs`. It is read, changed and saved as a whole, inside one
/// transaction.
#[derive(Debug, Clone)]
pub struct Job {
    pub id: JobId,
    pub project: Option<String>,
    pub chat_id: i64,
    pub thread_id: Option<i32>,
    pub topic: Topic,
    pub title: String,
    pub brief: String,
    pub mode: Mode,
    pub completion: Completion,
    pub state: JobState,
    pub stage: Stage,
    pub outcome: Option<Outcome>,
    pub reason: Option<String>,
    pub resume_state: Option<JobState>,
    pub version: i64,
    pub lead: Option<Agent>,
    pub lead_epoch: i64,
    pub next_lead: Option<Agent>,
    pub plan_rev: i64,
    pub plan_wanted: i64,
    pub plan_rounds: i64,
    pub replan: Option<String>,
    pub rework: Option<String>,
    pub work_round: i64,
    pub head_round: i64,
    pub repairs: i64,
    pub base_sha: Option<String>,
    pub head_sha: Option<String>,
    pub work_dir: Option<String>,
    /// The writer whose changes lie in the folder of the job and are not
    /// committed yet. Nobody else builds on them without a decision.
    pub left_by: Option<TaskId>,
    pub view_sha: Option<String>,
    pub pr_number: Option<i64>,
    pub pr_url: Option<String>,
    pub pushed_sha: Option<String>,
    pub ci: Option<String>,
    pub merge_sha: Option<String>,
    pub turns: i64,
    pub turn_limit: i64,
    pub last_turn_ms: i64,
    pub created_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Topic {
    /// Not created yet.
    Pending,
    /// It may or may not exist.
    Unknown,
    Open,
    Closed,
    /// Deleted, or the bot cannot write there any more.
    Lost,
}

impl Topic {
    const ALL: [(Topic, &'static str); 5] = [
        (Topic::Pending, "pending"),
        (Topic::Unknown, "unknown"),
        (Topic::Open, "open"),
        (Topic::Closed, "closed"),
        (Topic::Lost, "lost"),
    ];

    fn as_str(self) -> &'static str {
        Self::ALL.iter().find(|(t, _)| *t == self).map_or("lost", |(_, name)| name)
    }
}

impl Job {
    /// What the job plans: a change, or for research the answer itself.
    pub fn plan_kind(&self) -> &'static str {
        if self.mode == Mode::Research { records::RESEARCH } else { records::PLAN }
    }

    /// `plan:v2`, the name under which a plan is reviewed and approved.
    pub fn plan_subject(&self) -> String {
        format!("{}:v{}", self.plan_kind(), self.plan_rev)
    }

    /// Name of the current round of writing, for its tasks.
    pub fn round(&self) -> String {
        format!("work:{}", self.work_round)
    }

    /// The owner wanted something to change, never said what, and lets the job
    /// go on instead. The next message is not the missing words.
    pub fn forget_open_wishes(&mut self) {
        for wish in [&mut self.replan, &mut self.rework] {
            wish.take_if(|words| words.is_empty());
        }
    }

    pub fn folders(&self) -> Option<Folders> {
        self.work_dir.as_ref().map(|dir| Folders::of(dir.as_ref()))
    }

    pub fn branch(&self) -> String {
        format!("job/{}", self.id)
    }

    /// The commit that readers are shown.
    pub fn visible_sha(&self) -> Option<&str> {
        self.head_sha.as_deref().or(self.base_sha.as_deref())
    }

    /// Name of the topic, within Telegram's limit of 128 characters.
    pub fn topic_name(&self) -> String {
        format!("{} | {}", self.id, crate::domain::clip(&self.title, 100))
    }
}

fn from_row(r: &Row<'_>) -> rusqlite::Result<Job> {
    let topic: String = r.get("topic")?;
    Ok(Job {
        id: r.get("id")?,
        project: r.get("project")?,
        chat_id: r.get("chat_id")?,
        thread_id: r.get("thread_id")?,
        topic: Topic::ALL.iter().find(|(_, name)| *name == topic).map_or(Topic::Lost, |(t, _)| *t),
        title: r.get("title")?,
        brief: r.get("brief")?,
        mode: r.get("mode")?,
        completion: r.get("completion")?,
        state: r.get("state")?,
        stage: r.get("stage")?,
        outcome: r.get("outcome")?,
        reason: r.get("reason")?,
        resume_state: r.get("resume_state")?,
        version: r.get("version")?,
        lead: r.get("lead")?,
        lead_epoch: r.get("lead_epoch")?,
        next_lead: r.get("next_lead")?,
        plan_rev: r.get("plan_rev")?,
        plan_wanted: r.get("plan_wanted")?,
        plan_rounds: r.get("plan_rounds")?,
        replan: r.get("replan")?,
        rework: r.get("rework")?,
        work_round: r.get("work_round")?,
        head_round: r.get("head_round")?,
        repairs: r.get("repairs")?,
        base_sha: r.get("base_sha")?,
        head_sha: r.get("head_sha")?,
        work_dir: r.get("work_dir")?,
        left_by: r.get("left_by")?,
        view_sha: r.get("view_sha")?,
        pr_number: r.get("pr_number")?,
        pr_url: r.get("pr_url")?,
        pushed_sha: r.get("pushed_sha")?,
        ci: r.get("ci")?,
        merge_sha: r.get("merge_sha")?,
        turns: r.get("turns")?,
        turn_limit: r.get("turn_limit")?,
        last_turn_ms: r.get("last_turn_ms")?,
        created_ms: r.get("created_ms")?,
    })
}

pub struct NewJob<'a> {
    pub project: Option<&'a str>,
    pub chat_id: i64,
    pub title: &'a str,
    pub brief: &'a str,
    pub mode: Mode,
    pub completion: Completion,
    pub turn_limit: i64,
}

pub fn create(c: &Connection, new: &NewJob<'_>) -> Result<Job> {
    c.execute(
        "INSERT INTO jobs (project, chat_id, title, brief, mode, completion, state, stage, turn_limit,
                           created_ms, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
        params![
            new.project,
            new.chat_id,
            new.title,
            new.brief,
            new.mode,
            new.completion,
            JobState::CreatingTopic,
            Stage::Plan,
            new.turn_limit,
            now_ms(),
        ],
    )?;
    load(c, JobId(c.last_insert_rowid()))
}

pub fn load(c: &Connection, id: JobId) -> Result<Job> {
    Ok(c.query_row("SELECT * FROM jobs WHERE id = ?1", [id], from_row)?)
}

pub fn find(c: &Connection, id: JobId) -> Result<Option<Job>> {
    Ok(c.query_row("SELECT * FROM jobs WHERE id = ?1", [id], from_row).optional()?)
}

pub fn by_topic(c: &Connection, chat_id: i64, thread_id: i32) -> Result<Option<Job>> {
    let sql = "SELECT * FROM jobs WHERE chat_id = ?1 AND thread_id = ?2";
    Ok(c.query_row(sql, params![chat_id, thread_id], from_row).optional()?)
}

/// Jobs that are not over, the one that waited longest for a turn first.
pub fn open(c: &Connection) -> Result<Vec<Job>> {
    let mut stmt =
        c.prepare("SELECT * FROM jobs WHERE state NOT IN ('done', 'cancelled', 'failed') ORDER BY last_turn_ms, id")?;
    Ok(stmt.query_map([], from_row)?.collect::<Result<_, _>>()?)
}

pub fn recent(c: &Connection, limit: u32) -> Result<Vec<Job>> {
    let mut stmt = c.prepare("SELECT * FROM jobs ORDER BY updated_ms DESC, id DESC LIMIT ?1")?;
    Ok(stmt.query_map([limit], from_row)?.collect::<Result<_, _>>()?)
}

/// Write the row back. Fails if somebody else changed it since it was read.
pub fn save(c: &Connection, job: &mut Job) -> Result<()> {
    let changed = c.execute(
        "UPDATE jobs SET thread_id = :thread_id, topic = :topic, mode = :mode, completion = :completion,
            state = :state, stage = :stage, outcome = :outcome, reason = :reason, resume_state = :resume_state,
            version = version + 1, lead = :lead, lead_epoch = :lead_epoch, next_lead = :next_lead,
            plan_rev = :plan_rev, plan_wanted = :plan_wanted, plan_rounds = :plan_rounds, replan = :replan,
            rework = :rework, work_round = :work_round, head_round = :head_round, repairs = :repairs,
            base_sha = :base_sha, head_sha = :head_sha, work_dir = :work_dir, left_by = :left_by,
            view_sha = :view_sha,
            pr_number = :pr_number, pr_url = :pr_url, pushed_sha = :pushed_sha, ci = :ci, merge_sha = :merge_sha,
            turns = :turns, turn_limit = :turn_limit, last_turn_ms = :last_turn_ms, updated_ms = :now
         WHERE id = :id AND version = :version",
        named_params! {
            ":id": job.id, ":version": job.version, ":thread_id": job.thread_id, ":topic": job.topic.as_str(),
            ":mode": job.mode, ":completion": job.completion, ":state": job.state, ":stage": job.stage,
            ":outcome": job.outcome, ":reason": job.reason, ":resume_state": job.resume_state, ":lead": job.lead,
            ":lead_epoch": job.lead_epoch, ":next_lead": job.next_lead, ":plan_rev": job.plan_rev,
            ":plan_wanted": job.plan_wanted, ":plan_rounds": job.plan_rounds, ":replan": job.replan,
            ":rework": job.rework, ":work_round": job.work_round, ":head_round": job.head_round,
            ":repairs": job.repairs, ":base_sha": job.base_sha, ":head_sha": job.head_sha,
            ":work_dir": job.work_dir, ":left_by": job.left_by, ":view_sha": job.view_sha, ":pr_number": job.pr_number,
            ":pr_url": job.pr_url, ":pushed_sha": job.pushed_sha, ":ci": job.ci, ":merge_sha": job.merge_sha,
            ":turns": job.turns, ":turn_limit": job.turn_limit, ":last_turn_ms": job.last_turn_ms, ":now": now_ms(),
        },
    )?;
    ensure!(changed == 1, "{} was changed by somebody else", job.id);
    job.version += 1;
    Ok(())
}

/// Add a line to the journal. It is never changed afterwards.
pub fn note(c: &Connection, job: JobId, kind: &str, detail: &str) -> Result<()> {
    c.execute(
        "INSERT INTO events (job, at_ms, kind, detail) VALUES (?1, ?2, ?3, ?4)",
        params![job, now_ms(), kind, detail],
    )?;
    Ok(())
}

pub fn journal(c: &Connection, job: JobId) -> Result<Vec<(String, String)>> {
    let mut stmt = c.prepare("SELECT kind, detail FROM events WHERE job = ?1 ORDER BY seq")?;
    Ok(stmt.query_map([job], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?)
}

#[cfg(test)]
pub fn sample(c: &Connection) -> Job {
    let new = NewJob {
        project: None,
        chat_id: -100,
        title: "Fix it",
        brief: "Fix it, please",
        mode: Mode::Full,
        completion: Completion::LocalOnly,
        turn_limit: 60,
    };
    create(c, &new).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::in_memory;

    #[test]
    fn a_stale_copy_cannot_be_saved() {
        let c = in_memory();
        let mut job = sample(&c);
        let mut old = job.clone();
        job.state = JobState::Running;
        job.topic = Topic::Open;
        job.thread_id = Some(12);
        save(&c, &mut job).unwrap();
        old.state = JobState::Done;
        assert!(save(&c, &mut old).is_err());
        let now = load(&c, job.id).unwrap();
        assert_eq!((now.state, now.topic, now.version), (JobState::Running, Topic::Open, 2));
        assert_eq!(by_topic(&c, -100, 12).unwrap().unwrap().id, job.id);
        assert!(by_topic(&c, -101, 12).unwrap().is_none());
    }

    #[test]
    fn a_topic_belongs_to_one_job() {
        let c = in_memory();
        let (mut a, mut b) = (sample(&c), sample(&c));
        a.thread_id = Some(5);
        b.thread_id = Some(5);
        save(&c, &mut a).unwrap();
        assert!(save(&c, &mut b).is_err());
    }
}
