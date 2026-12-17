//! Tasks, the messages between their agents, and the sessions they run in.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Row, params};

use super::{json_col, to_json};
use crate::domain::evidence::Report;
use crate::domain::{Access, Agent, JobId, Lane, Role, Stage, TaskId, TaskState, now_ms};

#[derive(Debug, Clone)]
pub struct Task {
    pub id: TaskId,
    pub job: JobId,
    pub parent: Option<TaskId>,
    pub origin: Origin,
    pub role: Role,
    pub agent: Agent,
    pub access: Access,
    pub stage: Stage,
    pub epoch: i64,
    pub revision: String,
    pub depth: i64,
    pub instructions: String,
    pub criteria: Vec<String>,
    pub inputs: Vec<String>,
    pub state: TaskState,
    pub turns: i64,
    pub attempts: i64,
    pub nudged: bool,
    pub report: Option<Report>,
    pub reply: Option<String>,
    pub error: Option<String>,
}

/// Who made a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The fixed course of a job. Its result decides what comes next.
    Workflow,
    Agent,
    Owner,
}

impl Origin {
    fn as_str(self) -> &'static str {
        match self {
            Origin::Workflow => "workflow",
            Origin::Agent => "agent",
            Origin::Owner => "owner",
        }
    }
}

impl Task {
    pub fn who(&self) -> String {
        format!("{} • {}", self.agent.label(), self.role.label())
    }
}

fn from_row(r: &Row<'_>) -> rusqlite::Result<Task> {
    let origin: String = r.get("origin")?;
    let report: Option<String> = r.get("report")?;
    Ok(Task {
        id: r.get("id")?,
        job: r.get("job")?,
        parent: r.get("parent")?,
        origin: match origin.as_str() {
            "agent" => Origin::Agent,
            "owner" => Origin::Owner,
            _ => Origin::Workflow,
        },
        role: r.get("role")?,
        agent: r.get("agent")?,
        access: r.get("access")?,
        stage: r.get("stage")?,
        epoch: r.get("epoch")?,
        revision: r.get("revision")?,
        depth: r.get("depth")?,
        instructions: r.get("instructions")?,
        criteria: json_col(r, "criteria")?,
        inputs: json_col(r, "inputs")?,
        state: r.get("state")?,
        turns: r.get("turns")?,
        attempts: r.get("attempts")?,
        nudged: r.get("nudged")?,
        report: report.and_then(|text| serde_json::from_str(&text).ok()),
        reply: r.get("reply")?,
        error: r.get("error")?,
    })
}

pub struct NewTask<'a> {
    pub job: JobId,
    pub parent: Option<TaskId>,
    pub origin: Origin,
    /// The same key gives the same task.
    pub key: &'a str,
    pub role: Role,
    pub agent: Agent,
    pub access: Access,
    pub stage: Stage,
    pub epoch: i64,
    pub revision: &'a str,
    pub depth: i64,
    pub instructions: &'a str,
    pub criteria: &'a [String],
    pub inputs: &'a [String],
    pub needs: &'a [TaskId],
}

/// Returns the task and whether it is new.
pub fn create(c: &Connection, new: &NewTask<'_>) -> Result<(Task, bool)> {
    let now = now_ms();
    let added = c.execute(
        "INSERT OR IGNORE INTO tasks (job, parent, origin, key, role, agent, access, stage, epoch, revision, depth,
                                      instructions, criteria, inputs, state, created_ms, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?16)",
        params![
            new.job,
            new.parent,
            new.origin.as_str(),
            new.key,
            new.role,
            new.agent,
            new.access,
            new.stage,
            new.epoch,
            new.revision,
            new.depth,
            new.instructions,
            to_json(&new.criteria)?,
            to_json(&new.inputs)?,
            TaskState::Queued,
            now,
        ],
    )? == 1;
    let sql = "SELECT * FROM tasks WHERE job = ?1 AND key = ?2";
    let task = c.query_row(sql, params![new.job, new.key], from_row)?;
    if added {
        for needs in new.needs {
            c.execute("INSERT OR IGNORE INTO task_needs (task, needs) VALUES (?1, ?2)", params![task.id, needs])?;
        }
    }
    Ok((task, added))
}

pub fn load(c: &Connection, id: TaskId) -> Result<Task> {
    Ok(c.query_row("SELECT * FROM tasks WHERE id = ?1", [id], from_row)?)
}

pub fn find(c: &Connection, job: JobId, id: TaskId) -> Result<Option<Task>> {
    let sql = "SELECT * FROM tasks WHERE id = ?1 AND job = ?2";
    Ok(c.query_row(sql, params![id, job], from_row).optional()?)
}

fn list(c: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Task>> {
    let mut stmt = c.prepare(sql)?;
    Ok(stmt.query_map(params, from_row)?.collect::<Result<_, _>>()?)
}

pub fn of_job(c: &Connection, job: JobId) -> Result<Vec<Task>> {
    list(c, "SELECT * FROM tasks WHERE job = ?1 ORDER BY id", [job])
}

/// Tasks of a job that are not over.
pub fn open(c: &Connection, job: JobId) -> Result<Vec<Task>> {
    list(c, "SELECT * FROM tasks WHERE job = ?1 AND state IN ('queued', 'running', 'waiting') ORDER BY id", [job])
}

pub fn children(c: &Connection, parent: TaskId) -> Result<Vec<Task>> {
    list(c, "SELECT * FROM tasks WHERE parent = ?1 ORDER BY id", [parent])
}

pub fn needs(c: &Connection, task: TaskId) -> Result<Vec<Task>> {
    list(
        c,
        "SELECT tasks.* FROM tasks JOIN task_needs ON task_needs.needs = tasks.id WHERE task_needs.task = ?1 ORDER BY id",
        [task],
    )
}

/// Queued tasks whose requirements are over. Questions of the owner go first,
/// then whatever has waited longest.
pub fn ready(c: &Connection, job: JobId, now: i64) -> Result<Vec<Task>> {
    list(
        c,
        "SELECT * FROM tasks WHERE job = ?1 AND state = 'queued' AND not_before_ms <= ?2
         AND NOT EXISTS (
             SELECT 1 FROM task_needs JOIN tasks AS first ON first.id = task_needs.needs
             WHERE task_needs.task = tasks.id AND first.state IN ('queued', 'running', 'waiting'))
         ORDER BY origin <> 'owner', id",
        params![job, now],
    )
}

pub fn by_key(c: &Connection, job: JobId, key: &str) -> Result<Option<Task>> {
    Ok(c.query_row("SELECT * FROM tasks WHERE job = ?1 AND key = ?2", params![job, key], from_row).optional()?)
}

/// How many tasks have a key that starts with `prefix`.
pub fn count_keys(c: &Connection, job: JobId, prefix: &str) -> Result<i64> {
    let sql = "SELECT count(*) FROM tasks WHERE job = ?1 AND substr(key, 1, length(?2)) = ?2";
    Ok(c.query_row(sql, params![job, prefix], |r| r.get(0))?)
}

/// Whether a part of this round of writing was not done. Its commits are not
/// the whole work then.
pub fn has_gap(c: &Connection, job: JobId, round: &str) -> Result<bool> {
    let sql = "SELECT count(*) FROM tasks WHERE job = ?1 AND revision = ?2 AND origin = 'workflow'
               AND access = 'write' AND state <> 'done'";
    Ok(c.query_row(sql, params![job, round], |r| r.get::<_, i64>(0))? > 0)
}

/// Tasks created by agents, which have a budget.
pub fn count_by_agents(c: &Connection, job: JobId) -> Result<i64> {
    Ok(c.query_row("SELECT count(*) FROM tasks WHERE job = ?1 AND origin = 'agent'", [job], |r| r.get(0))?)
}

/// The agent has a turn in which it can change files.
pub fn add_author(c: &Connection, job: JobId, agent: Agent) -> Result<()> {
    c.execute("INSERT OR IGNORE INTO authors (job, agent) VALUES (?1, ?2)", params![job, agent])?;
    Ok(())
}

/// Agents that changed files in this job. They cannot review it.
pub fn authors(c: &Connection, job: JobId) -> Result<Vec<Agent>> {
    let mut stmt = c.prepare("SELECT agent FROM authors WHERE job = ?1 ORDER BY agent")?;
    Ok(stmt.query_map([job], |r| r.get(0))?.collect::<Result<_, _>>()?)
}

/// Whether `task` waits for `other`, directly or through others.
pub fn waits_for(c: &Connection, task: TaskId, other: TaskId) -> Result<bool> {
    let sql = "WITH RECURSIVE chain (id) AS (
                   SELECT ?1
                   UNION SELECT task_needs.needs FROM task_needs JOIN chain ON task_needs.task = chain.id
                   UNION SELECT tasks.id FROM tasks JOIN chain ON tasks.parent = chain.id)
               SELECT count(*) FROM chain WHERE id = ?2";
    Ok(c.query_row(sql, params![task, other], |r| r.get::<_, i64>(0))? > 0)
}

pub fn set_state(c: &Connection, id: TaskId, state: TaskState, error: Option<&str>) -> Result<()> {
    c.execute(
        "UPDATE tasks SET state = ?2, error = coalesce(?3, error), updated_ms = ?4 WHERE id = ?1",
        params![id, state, error, now_ms()],
    )?;
    Ok(())
}

pub fn started(c: &Connection, id: TaskId, contract: &str) -> Result<()> {
    c.execute(
        "UPDATE tasks SET state = 'running', turns = turns + 1, error = NULL, contract = ?2, updated_ms = ?3
         WHERE id = ?1",
        params![id, contract, now_ms()],
    )?;
    Ok(())
}

/// Put a task back into the queue after `pause_ms`.
pub fn requeue(c: &Connection, id: TaskId, pause_ms: i64, error: Option<&str>) -> Result<()> {
    let now = now_ms();
    c.execute(
        "UPDATE tasks SET state = 'queued', attempts = attempts + ?2, not_before_ms = ?3, error = ?4, updated_ms = ?5
         WHERE id = ?1",
        params![id, error.is_some(), now.saturating_add(pause_ms), error, now],
    )?;
    Ok(())
}

/// Give a task to another agent, which starts without the results of the one
/// before. A task that waits for something goes on waiting.
pub fn reassign(c: &Connection, id: TaskId, agent: Agent, epoch: i64) -> Result<()> {
    c.execute(
        "UPDATE tasks SET agent = ?2, epoch = ?3, state = iif(state = 'waiting', 'waiting', 'queued'), attempts = 0,
             not_before_ms = 0, report = NULL, reply = NULL, nudged = 0, updated_ms = ?4
         WHERE id = ?1",
        params![id, agent, epoch, now_ms()],
    )?;
    Ok(())
}

/// Do a task again that is over but was never done, as if it were new.
pub fn revive(c: &Connection, id: TaskId, agent: Agent, epoch: i64) -> Result<()> {
    reassign(c, id, agent, epoch)?;
    let sql = "UPDATE tasks SET state = 'queued', turns = 0, error = NULL WHERE id = ?1";
    c.execute(sql, [id])?;
    Ok(())
}

/// The owner lets the job go on: what is open may be tried as often as before.
pub fn forget_attempts(c: &Connection, job: JobId) -> Result<()> {
    let sql = "UPDATE tasks SET attempts = 0 WHERE job = ?1 AND state IN ('queued', 'running', 'waiting')";
    c.execute(sql, [job])?;
    Ok(())
}

/// What was handed in during a turn that does not count.
pub fn clear_report(c: &Connection, id: TaskId) -> Result<()> {
    c.execute("UPDATE tasks SET report = NULL WHERE id = ?1", [id])?;
    Ok(())
}

pub fn set_report(c: &Connection, id: TaskId, report: &Report) -> Result<()> {
    c.execute("UPDATE tasks SET report = ?2 WHERE id = ?1", params![id, to_json(report)?])?;
    Ok(())
}

pub fn set_reply(c: &Connection, id: TaskId, reply: &str) -> Result<()> {
    c.execute("UPDATE tasks SET reply = ?2 WHERE id = ?1", params![id, reply])?;
    Ok(())
}

pub fn set_nudged(c: &Connection, id: TaskId) -> Result<()> {
    c.execute("UPDATE tasks SET nudged = 1 WHERE id = ?1", [id])?;
    Ok(())
}

// ---- messages --------------------------------------------------------------------

/// Target of messages for whoever leads the job at that moment.
pub const LEAD: &str = "lead";
pub const OWNER: &str = "owner";
pub const CONTROLLER: &str = "controller";

#[derive(Debug, Clone)]
pub struct Message {
    pub id: i64,
    pub source: String,
    pub target: String,
    pub body: String,
}

fn message_from(r: &Row<'_>) -> rusqlite::Result<Message> {
    Ok(Message { id: r.get("id")?, source: r.get("source")?, target: r.get("target")?, body: r.get("body")? })
}

pub struct NewMessage<'a> {
    pub job: JobId,
    pub source: &'a str,
    /// An agent, or [`LEAD`].
    pub target: &'a str,
    /// Set if it is meant for one task only.
    pub task: Option<TaskId>,
    /// The same key gives the same message.
    pub key: &'a str,
    pub body: &'a str,
}

/// Returns false if a message with this key was sent before.
pub fn send(c: &Connection, new: &NewMessage<'_>) -> Result<bool> {
    let added = c.execute(
        "INSERT OR IGNORE INTO messages (job, source, target, task, key, body, created_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![new.job, new.source, new.target, new.task, new.key, new.body, now_ms()],
    )?;
    Ok(added == 1)
}

/// What was said under this key before.
pub fn body_of(c: &Connection, job: JobId, key: &str) -> Result<Option<String>> {
    let sql = "SELECT body FROM messages WHERE job = ?1 AND key = ?2";
    Ok(c.query_row(sql, params![job, key], |r| r.get(0)).optional()?)
}

pub fn count_messages(c: &Connection, job: JobId) -> Result<i64> {
    let sql = "SELECT count(*) FROM messages WHERE job = ?1 AND source NOT IN ('owner', 'controller')";
    Ok(c.query_row(sql, [job], |r| r.get(0))?)
}

/// Unread messages for whoever works on `task`: those for exactly this task, for
/// the agent or, if it leads, for the lead.
pub fn unread(c: &Connection, task: &Task) -> Result<Vec<Message>> {
    let mut stmt = c.prepare(
        "SELECT * FROM messages WHERE job = ?1 AND read_ms IS NULL
         AND (task = ?4 OR (task IS NULL AND (target = ?2 OR (?3 AND target = 'lead')))) ORDER BY id LIMIT 50",
    )?;
    let leads = task.role == Role::Lead;
    Ok(stmt.query_map(params![task.job, task.agent, leads, task.id], message_from)?.collect::<Result<_, _>>()?)
}

/// Whether something arrived for exactly this task, such as a result it asked
/// for.
pub fn has_mail(c: &Connection, task: TaskId) -> Result<bool> {
    let sql = "SELECT count(*) FROM messages WHERE task = ?1 AND read_ms IS NULL";
    Ok(c.query_row(sql, [task], |r| r.get::<_, i64>(0))? > 0)
}

/// Whether the owner wrote something that no lead has read yet.
pub fn owner_waits(c: &Connection, job: JobId) -> Result<bool> {
    let sql = "SELECT count(*) FROM messages WHERE job = ?1 AND source = 'owner' AND target = 'lead' AND task IS NULL
               AND read_ms IS NULL";
    Ok(c.query_row(sql, [job], |r| r.get::<_, i64>(0))? > 0)
}

/// Remember which task has taken the messages. They come back if its turn never
/// reached the agent.
pub fn mark_read(c: &Connection, messages: &[Message], task: TaskId) -> Result<()> {
    for m in messages {
        c.execute("UPDATE messages SET read_by = ?2, read_ms = ?3 WHERE id = ?1", params![m.id, task, now_ms()])?;
    }
    Ok(())
}

/// The last turn of `task` did not happen: what it took since `since_ms` is
/// unread again.
pub fn unread_again(c: &Connection, task: TaskId, since_ms: i64) -> Result<()> {
    c.execute(
        "UPDATE messages SET read_by = NULL, read_ms = NULL WHERE read_by = ?1 AND read_ms >= ?2",
        params![task, since_ms],
    )?;
    Ok(())
}

/// The last messages of the owner and to the owner, for a new session.
pub fn recent(c: &Connection, job: JobId, limit: u32) -> Result<Vec<Message>> {
    let mut stmt = c.prepare("SELECT * FROM messages WHERE job = ?1 ORDER BY id DESC LIMIT ?2")?;
    let mut all: Vec<Message> = stmt.query_map(params![job, limit], message_from)?.collect::<Result<_, _>>()?;
    all.reverse();
    Ok(all)
}

// ---- sessions --------------------------------------------------------------------

/// The provider's own session id, if this lane has one in this folder.
pub fn session(c: &Connection, job: JobId, agent: Agent, lane: Lane, workspace: &str) -> Result<Option<String>> {
    let sql = "SELECT native_id FROM sessions WHERE job = ?1 AND agent = ?2 AND lane = ?3 AND workspace = ?4";
    Ok(c.query_row(sql, params![job, agent, lane, workspace], |r| r.get(0)).optional()?)
}

pub fn save_session(
    c: &Connection,
    job: JobId,
    agent: Agent,
    lane: Lane,
    workspace: &str,
    native_id: &str,
) -> Result<()> {
    c.execute(
        "INSERT INTO sessions (job, agent, lane, native_id, workspace, updated_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (job, agent, lane) DO UPDATE SET native_id = ?4, workspace = ?5, updated_ms = ?6",
        params![job, agent, lane, native_id, workspace, now_ms()],
    )?;
    Ok(())
}

pub fn forget_session(c: &Connection, job: JobId, agent: Agent, lane: Lane) -> Result<()> {
    c.execute("DELETE FROM sessions WHERE job = ?1 AND agent = ?2 AND lane = ?3", params![job, agent, lane])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{in_memory, jobs};

    fn add(c: &Connection, job: JobId, key: &str, needs: &[TaskId]) -> Task {
        let new = NewTask {
            job,
            parent: None,
            origin: Origin::Agent,
            key,
            role: Role::Advisor,
            agent: Agent::Codex,
            access: Access::ReadOnly,
            stage: Stage::Plan,
            epoch: 1,
            revision: "plan:v0",
            depth: 1,
            instructions: "look",
            criteria: &[],
            inputs: &[],
            needs,
        };
        create(c, &new).unwrap().0
    }

    #[test]
    fn tasks_wait_for_what_they_need_and_exist_once() {
        let c = in_memory();
        let job = jobs::sample(&c).id;
        let first = add(&c, job, "a", &[]);
        let second = add(&c, job, "b", &[first.id]);
        assert_eq!(add(&c, job, "a", &[]).id, first.id, "the same key is the same task");
        let ready_now = || ready(&c, job, now_ms()).unwrap().iter().map(|t| t.id).collect::<Vec<_>>();
        assert_eq!(ready_now(), [first.id]);
        assert!(waits_for(&c, second.id, first.id).unwrap() && !waits_for(&c, first.id, second.id).unwrap());
        set_state(&c, first.id, TaskState::Failed, Some("no")).unwrap();
        assert_eq!(ready_now(), [second.id], "also after a failure, so nothing waits for ever");
        requeue(&c, second.id, 60_000, Some("busy")).unwrap();
        assert!(ready_now().is_empty());
    }

    #[test]
    fn messages_reach_their_target_once() {
        let c = in_memory();
        let job = jobs::sample(&c).id;
        let (advice, other) = (add(&c, job, "a", &[]), add(&c, job, "b", &[]));
        let lead = Task { role: Role::Lead, ..advice.clone() };
        let say =
            |source, target, task, key, body| send(&c, &NewMessage { job, source, target, task, key, body }).unwrap();
        assert!(say("agy", "codex", None, "k1", "hello"));
        assert!(!say("agy", "codex", None, "k1", "hello"));
        assert!(say(OWNER, LEAD, None, "k2", "faster"));
        assert!(say(CONTROLLER, "codex", Some(other.id), "k3", "only for b"));
        let bodies = |task: &Task| unread(&c, task).unwrap().into_iter().map(|m| m.body).collect::<Vec<_>>();
        assert_eq!(bodies(&advice), ["hello"]);
        assert_eq!(bodies(&lead), ["hello", "faster"]);
        assert_eq!(bodies(&other), ["hello", "only for b"]);
        assert!(bodies(&Task { agent: Agent::Agy, ..advice.clone() }).is_empty());
        let before = now_ms();
        mark_read(&c, &unread(&c, &lead).unwrap(), lead.id).unwrap();
        assert!(bodies(&lead).is_empty());
        unread_again(&c, lead.id, before).unwrap();
        assert_eq!(bodies(&lead).len(), 2);
    }
}
