//! SQLite storage: one thread owns the only connection, everyone else sends it
//! closures over a bounded queue.
//!
//! The functions taking `&Connection` are meant to be combined inside one
//! [`Store::tx`] call, so a state change and the messages it causes are
//! committed together or not at all.

use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use std::path::Path;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

use crate::model::{ApprovalStatus, DecisionStatus, DeliveryState, Kind, Mode, Room, TaskState, new_id, now_ms};

const MIGRATIONS: [&str; 2] =
    [include_str!("../migrations/0001_init.sql"), include_str!("../migrations/0002_rooms_and_inbox.sql")];

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

#[derive(Clone)]
pub struct Store {
    jobs: mpsc::Sender<Job>,
}

impl Store {
    /// Open or create the database and start its thread. The thread ends when
    /// the last `Store` is dropped.
    pub fn open(path: &Path) -> Result<Self> {
        let mut conn = Connection::open(path).with_context(|| format!("cannot open database {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        migrate(&mut conn)?;

        let (jobs, mut queue) = mpsc::channel::<Job>(256);
        std::thread::Builder::new().name("store".into()).spawn(move || {
            while let Some(job) = queue.blocking_recv() {
                job(&mut conn);
            }
            let _ = conn.execute_batch("PRAGMA optimize");
        })?;
        Ok(Self { jobs })
    }

    /// Run `f` in one write transaction. An error rolls everything back.
    pub async fn tx<R, F>(&self, f: F) -> Result<R>
    where
        R: Send + 'static,
        F: FnOnce(&Connection) -> Result<R> + Send + 'static,
    {
        self.run(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let out = f(&tx)?;
            tx.commit()?;
            Ok(out)
        })
        .await
    }

    /// A consistent copy of the live database.
    pub async fn backup_to(&self, target: std::path::PathBuf) -> Result<()> {
        self.run(move |conn| Ok(conn.backup("main", &target, None::<fn(rusqlite::backup::Progress)>)?)).await
    }

    /// False once the database thread has ended, which cannot be repaired.
    pub fn is_alive(&self) -> bool {
        !self.jobs.is_closed()
    }

    async fn run<R, F>(&self, f: F) -> Result<R>
    where
        R: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<R> + Send + 'static,
    {
        let (reply, answer) = oneshot::channel();
        let job: Job = Box::new(move |conn| {
            let _ = reply.send(f(conn));
        });
        self.jobs.send(job).await.map_err(|_| anyhow!("the database thread has stopped"))?;
        answer.await.context("the database thread dropped a request")?
    }
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let done = usize::try_from(conn.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))?)?;
    anyhow::ensure!(done <= MIGRATIONS.len(), "the database was written by a newer version (schema {done})");
    for (version, sql) in (1u32..).zip(MIGRATIONS).skip(done) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql).with_context(|| format!("migration {version}"))?;
        tx.pragma_update(None, "user_version", version)?;
        tx.commit()?;
    }
    Ok(())
}

#[cfg(test)]
pub fn in_memory() -> Connection {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    migrate(&mut conn).unwrap();
    conn
}

// ---- conversations and settings ------------------------------------------

#[derive(Debug, Clone)]
pub struct Conversation {
    pub id: String,
    pub chat_id: i64,
    pub topic_id: Option<i32>,
    pub project: String,
    pub mode: Mode,
    pub last_agents: Vec<String>,
    pub context_from: i64,
}

pub fn conversation_id(chat_id: i64, topic_id: Option<i32>) -> String {
    format!("{chat_id}:{}", topic_id.unwrap_or(0))
}

pub fn conversation(c: &Connection, id: &str) -> Result<Option<Conversation>> {
    Ok(c.query_row(
        "SELECT id, chat_id, topic_id, project, mode, last_agents, context_from
         FROM conversations WHERE id = ?1",
        [id],
        |r| {
            Ok(Conversation {
                id: r.get(0)?,
                chat_id: r.get(1)?,
                topic_id: r.get(2)?,
                project: r.get(3)?,
                mode: r.get(4)?,
                last_agents: json_col(r, 5)?,
                context_from: r.get(6)?,
            })
        },
    )
    .optional()?)
}

pub fn save_conversation(c: &Connection, v: &Conversation) -> Result<()> {
    c.execute(
        "INSERT INTO conversations (id, chat_id, topic_id, project, mode, last_agents, context_from)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (id) DO UPDATE SET project = ?4, mode = ?5, last_agents = ?6, context_from = ?7",
        params![v.id, v.chat_id, v.topic_id, v.project, v.mode, serde_json::to_string(&v.last_agents)?, v.context_from],
    )?;
    Ok(())
}

pub fn setting(c: &Connection, key: &str) -> Result<Option<String>> {
    Ok(c.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| r.get(0)).optional()?)
}

pub fn set_setting(c: &Connection, key: &str, value: &str) -> Result<()> {
    c.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = ?2",
        [key, value],
    )?;
    Ok(())
}

pub fn offset(c: &Connection, bot: &str) -> Result<i64> {
    Ok(c.query_row("SELECT next_offset FROM telegram_offsets WHERE bot = ?1", [bot], |r| r.get(0))
        .optional()?
        .unwrap_or(0))
}

pub fn set_offset(c: &Connection, bot: &str, next: i64) -> Result<()> {
    c.execute(
        "INSERT INTO telegram_offsets (bot, next_offset) VALUES (?1, ?2)
         ON CONFLICT (bot) DO UPDATE SET next_offset = max(next_offset, ?2)",
        params![bot, next],
    )?;
    Ok(())
}

// ---- messages and deliveries ---------------------------------------------

#[derive(Debug, Clone)]
pub struct Message {
    pub seq: i64,
    pub id: String,
    pub conversation_id: String,
    pub root_id: Option<String>,
    /// A delegated task's id, "D3 v2" for a vote, or "part 2" of some work.
    pub subject: Option<String>,
    pub parent_id: Option<String>,
    pub sender: String,
    pub recipients: Vec<String>,
    pub kind: Kind,
    pub body: String,
    pub generation: i64,
}

impl Message {
    pub fn new(conversation_id: &str, sender: &str, kind: Kind, body: impl Into<String>) -> Self {
        Self {
            seq: 0,
            id: new_id(),
            conversation_id: conversation_id.to_owned(),
            root_id: None,
            subject: None,
            parent_id: None,
            sender: sender.to_owned(),
            recipients: vec![],
            kind,
            body: body.into(),
            generation: 0,
        }
    }

    pub fn root(mut self, root_id: &str) -> Self {
        self.root_id = Some(root_id.to_owned());
        self
    }

    pub fn parent(mut self, parent: &Message) -> Self {
        self.parent_id = Some(parent.id.clone());
        self.generation = parent.generation + 1;
        self
    }

    pub fn about(mut self, subject: Option<String>) -> Self {
        self.subject = subject;
        self
    }

    pub fn to<S: AsRef<str>>(mut self, recipients: &[S]) -> Self {
        self.recipients = recipients.iter().map(|s| s.as_ref().to_owned()).collect();
        self
    }
}

const MESSAGE_COLS: &str = "m.seq, m.id, m.conversation_id, m.root_id, m.subject, m.parent_id, \
                            m.sender, m.recipients, m.kind, m.body, m.generation";

fn message_row(r: &Row<'_>) -> rusqlite::Result<Message> {
    Ok(Message {
        seq: r.get(0)?,
        id: r.get(1)?,
        conversation_id: r.get(2)?,
        root_id: r.get(3)?,
        subject: r.get(4)?,
        parent_id: r.get(5)?,
        sender: r.get(6)?,
        recipients: json_col(r, 7)?,
        kind: r.get(8)?,
        body: r.get(9)?,
        generation: r.get(10)?,
    })
}

/// Returns false, and stores nothing, if `dedupe_key` was already used.
pub fn insert_message(c: &Connection, m: &Message, dedupe_key: Option<&str>) -> Result<bool> {
    let added = c.execute(
        "INSERT INTO messages (id, conversation_id, root_id, subject, parent_id, sender, recipients,
                               kind, body, generation, dedupe_key, created_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT (dedupe_key) DO NOTHING",
        params![
            m.id,
            m.conversation_id,
            m.root_id,
            m.subject,
            m.parent_id,
            m.sender,
            serde_json::to_string(&m.recipients)?,
            m.kind,
            m.body,
            m.generation,
            dedupe_key,
            now_ms()
        ],
    )?;
    Ok(added == 1)
}

/// Link an owner message to the task it started or changed.
pub fn attach_to_root(c: &Connection, message_id: &str, root_id: &str) -> Result<()> {
    c.execute("UPDATE messages SET root_id = ?2 WHERE id = ?1", [message_id, root_id])?;
    Ok(())
}

pub fn message(c: &Connection, id: &str) -> Result<Option<Message>> {
    let sql = format!("SELECT {MESSAGE_COLS} FROM messages m WHERE m.id = ?1");
    Ok(c.query_row(&sql, [id], message_row).optional()?)
}

/// Queue a turn for `agent`.
pub fn queue_turn(c: &Connection, message_id: &str, agent: &str) -> Result<()> {
    queue(c, message_id, "agent", agent, Room::Main)
}

/// Queue a Telegram post through `bot`.
pub fn queue_post(c: &Connection, message_id: &str, bot: &str, room: Room) -> Result<()> {
    queue(c, message_id, "telegram", bot, room)
}

fn queue(c: &Connection, message_id: &str, channel: &str, recipient: &str, room: Room) -> Result<()> {
    c.execute(
        "INSERT INTO deliveries (message_id, channel, recipient, updated_ms, room) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT DO NOTHING",
        params![message_id, channel, recipient, now_ms(), room],
    )?;
    Ok(())
}

/// Show a message in another room. False if it was posted already.
pub fn move_post(c: &Connection, message_id: &str, room: Room) -> Result<bool> {
    let n = c.execute(
        "UPDATE deliveries SET room = ?2 WHERE message_id = ?1 AND channel = 'telegram' AND state = 'queued'",
        params![message_id, room],
    )?;
    Ok(n > 0)
}

/// The last thing each agent said to the owner in this task, if it went only to
/// the inner room.
pub fn unseen_last_words(c: &Connection, root_id: &str) -> Result<Vec<Message>> {
    let sql = format!(
        "SELECT {MESSAGE_COLS} FROM messages m JOIN deliveries d ON d.message_id = m.id AND d.channel = 'telegram'
         WHERE d.room = 'inner' AND m.seq IN (
               SELECT max(seq) FROM messages
               WHERE root_id = ?1 AND kind = 'answer' AND recipients = json_array('owner') GROUP BY sender)
         ORDER BY m.seq"
    );
    Ok(c.prepare(&sql)?.query_map([root_id], message_row)?.collect::<rusqlite::Result<_>>()?)
}

#[derive(Debug, Clone)]
pub struct QueuedTurn {
    pub delivery_id: i64,
    pub agent: String,
    pub attempts: i64,
    pub message: Message,
}

/// Turns that could start now, oldest first. Answers to a question that went to
/// several agents wait until all of them are in, so the asker gets one turn
/// with every answer rather than one turn per answer.
pub fn startable_turns(c: &Connection) -> Result<Vec<QueuedTurn>> {
    let sql = format!(
        "SELECT {MESSAGE_COLS}, d.id, d.recipient, d.attempts
         FROM deliveries d
         JOIN messages m ON m.id = d.message_id
         JOIN tasks r ON r.id = m.root_id
         WHERE d.channel = 'agent' AND d.state = 'queued' AND d.not_before_ms <= ?1
           AND r.state = 'running'
           AND NOT (m.kind = 'answer' AND EXISTS (
                 SELECT 1 FROM deliveries p
                 WHERE p.message_id = m.parent_id AND p.channel = 'agent'
                   AND p.state IN ('queued','active')))
         ORDER BY d.id LIMIT 200"
    );
    let mut stmt = c.prepare_cached(&sql)?;
    let rows = stmt.query_map([now_ms()], |r| {
        Ok(QueuedTurn { message: message_row(r)?, delivery_id: r.get(11)?, agent: r.get(12)?, attempts: r.get(13)? })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn set_delivery(c: &Connection, id: i64, state: DeliveryState, error: Option<&str>) -> Result<()> {
    c.execute(
        "UPDATE deliveries SET state = ?2, error = ?3, updated_ms = ?4 WHERE id = ?1",
        params![id, state, error, now_ms()],
    )?;
    Ok(())
}

/// Put a delivery back in the queue after `delay_ms`.
pub fn requeue(c: &Connection, id: i64, delay_ms: i64, error: &str) -> Result<()> {
    c.execute(
        "UPDATE deliveries SET state = 'queued', attempts = attempts + 1, not_before_ms = ?2,
                error = ?3, updated_ms = ?4 WHERE id = ?1",
        params![id, now_ms() + delay_ms, error, now_ms()],
    )?;
    Ok(())
}

/// Agent deliveries of a root that are waiting or running.
pub fn open_turns(c: &Connection, root_id: &str) -> Result<i64> {
    Ok(c.query_row(
        "SELECT count(*) FROM deliveries d JOIN messages m ON m.id = d.message_id
         WHERE d.channel = 'agent' AND d.state IN ('queued','active') AND m.root_id = ?1",
        [root_id],
        |r| r.get(0),
    )?)
}

/// What the helper of a part still has to do or waits for: turns of its own, and
/// questions of its that nobody has answered yet.
pub fn open_for_helper(c: &Connection, root_id: &str, subject: &str, agent: &str) -> Result<i64> {
    Ok(c.query_row(
        "SELECT count(*) FROM deliveries d JOIN messages m ON m.id = d.message_id
         WHERE d.channel = 'agent' AND d.state IN ('queued','active') AND m.root_id = ?1 AND m.subject = ?2
           AND (m.kind IN ('implement','answer') AND d.recipient = ?3 OR m.kind = 'question' AND m.sender = ?3)",
        [root_id, subject, agent],
        |r| r.get(0),
    )?)
}

/// Drop what waits for the helper of a part, or was asked by it.
pub fn cancel_helper(c: &Connection, root_id: &str, subject: &str) -> Result<()> {
    c.execute(
        "UPDATE deliveries SET state = 'cancelled', updated_ms = ?3
         WHERE channel = 'agent' AND state = 'queued' AND message_id IN
               (SELECT id FROM messages
                WHERE root_id = ?1 AND subject = ?2 AND kind IN ('implement','answer','question'))",
        params![root_id, subject, now_ms()],
    )?;
    Ok(())
}

pub fn queued_turns(c: &Connection) -> Result<usize> {
    let sql = "SELECT count(*) FROM deliveries WHERE channel = 'agent' AND state = 'queued'";
    Ok(usize::try_from(c.query_row(sql, [], |r| r.get::<_, i64>(0))?)?)
}

/// Posts that were refused, or that Telegram may or may not have delivered.
pub fn undelivered_posts(c: &Connection) -> Result<i64> {
    Ok(c.query_row(
        "SELECT count(*) FROM deliveries WHERE channel = 'telegram' AND state IN ('uncertain','failed')",
        [],
        |r| r.get(0),
    )?)
}

/// Drop waiting vote requests of a root; their text has been replaced.
pub fn cancel_vote_requests(c: &Connection, root_id: &str) -> Result<()> {
    c.execute(
        "UPDATE deliveries SET state = 'cancelled', updated_ms = ?2
         WHERE channel = 'agent' AND state = 'queued' AND message_id IN
               (SELECT id FROM messages WHERE root_id = ?1 AND kind = 'vote_request')",
        params![root_id, now_ms()],
    )?;
    Ok(())
}

/// Drop the waiting turns of a root. Running ones are cancelled separately.
pub fn cancel_queued(c: &Connection, root_id: &str) -> Result<usize> {
    Ok(c.execute(
        "UPDATE deliveries SET state = 'cancelled', updated_ms = ?2
         WHERE channel = 'agent' AND state = 'queued'
           AND message_id IN (SELECT id FROM messages WHERE root_id = ?1)",
        params![root_id, now_ms()],
    )?)
}

/// Visible messages after `after_seq`, oldest first, newest `limit` only.
/// Commands and their answers belong to no task and are left out, and so is
/// what helpers say about their parts.
pub fn recent_messages(c: &Connection, conversation_id: &str, after_seq: i64, limit: i64) -> Result<Vec<Message>> {
    let sql = format!(
        "SELECT {MESSAGE_COLS} FROM messages m
         WHERE m.conversation_id = ?1 AND m.seq > ?2
           AND m.root_id IS NOT NULL AND m.kind <> 'approval_request'
           AND coalesce(m.subject, '') NOT LIKE 'part %'
           AND (m.kind = 'user' OR EXISTS (
                SELECT 1 FROM deliveries d WHERE d.message_id = m.id AND d.channel = 'telegram'))
         ORDER BY m.seq DESC LIMIT ?3"
    );
    let mut stmt = c.prepare_cached(&sql)?;
    let rows = stmt.query_map(params![conversation_id, after_seq, limit], message_row)?;
    let mut out: Vec<Message> = rows.collect::<rusqlite::Result<_>>()?;
    out.reverse();
    Ok(out)
}

/// Everything said about one part of some work, oldest first.
pub fn messages_about(c: &Connection, root_id: &str, subject: &str, limit: i64) -> Result<Vec<Message>> {
    let sql = format!(
        "SELECT {MESSAGE_COLS} FROM messages m WHERE m.root_id = ?1 AND m.subject = ?2 ORDER BY m.seq DESC LIMIT ?3"
    );
    let mut stmt = c.prepare(&sql)?;
    let rows = stmt.query_map(params![root_id, subject, limit], message_row)?;
    let mut out: Vec<Message> = rows.collect::<rusqlite::Result<_>>()?;
    out.reverse();
    Ok(out)
}

/// What was said anywhere but in `except`, oldest first, newest `limit` only.
pub fn said_since(c: &Connection, after_seq: i64, except: &str, limit: i64) -> Result<Vec<Message>> {
    let sql = format!(
        "SELECT {MESSAGE_COLS} FROM messages m
         WHERE m.seq > ?1 AND m.conversation_id <> ?2 AND m.root_id IS NOT NULL AND m.kind <> 'approval_request'
           AND (m.kind = 'user' OR EXISTS (
                SELECT 1 FROM deliveries d WHERE d.message_id = m.id AND d.channel = 'telegram'))
         ORDER BY m.seq DESC LIMIT ?3"
    );
    let mut stmt = c.prepare(&sql)?;
    let rows = stmt.query_map(params![after_seq, except, limit], message_row)?;
    let mut out: Vec<Message> = rows.collect::<rusqlite::Result<_>>()?;
    out.reverse();
    Ok(out)
}

pub fn last_seq(c: &Connection) -> Result<i64> {
    Ok(c.query_row("SELECT coalesce(max(seq), 0) FROM messages", [], |r| r.get(0))?)
}

// ---- inbox ------------------------------------------------------------------

/// Leave a message of the owner for the service.
pub fn add_to_inbox(c: &Connection, topic_id: Option<i32>, text: &str) -> Result<i64> {
    c.execute("INSERT INTO inbox (topic_id, text, created_ms) VALUES (?1, ?2, ?3)", params![topic_id, text, now_ms()])?;
    Ok(c.last_insert_rowid())
}

/// Remove and return what `team say` left: number, topic, text.
pub fn take_inbox(c: &Connection) -> Result<Vec<(i64, Option<i32>, String)>> {
    let mut stmt = c.prepare_cached("SELECT id, topic_id, text FROM inbox ORDER BY id")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let out: Vec<_> = rows.collect::<rusqlite::Result<_>>()?;
    if !out.is_empty() {
        c.execute("DELETE FROM inbox", [])?;
    }
    Ok(out)
}

pub fn in_inbox(c: &Connection, id: i64) -> Result<bool> {
    Ok(c.query_row("SELECT count(*) FROM inbox WHERE id = ?1", [id], |r| r.get::<_, i64>(0))? > 0)
}

// ---- outbox ---------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Post {
    pub delivery_id: i64,
    pub message_id: String,
    pub bot: String,
    pub sender: String,
    pub room: Room,
    /// The conversation's place; the inner room has its own in the config.
    pub chat_id: i64,
    pub topic_id: Option<i32>,
    pub project: String,
    pub subject: Option<String>,
    pub kind: Kind,
    pub recipients: Vec<String>,
    pub body: String,
    pub created_ms: i64,
    /// Approval id and action hash, for messages that carry buttons.
    pub approval: Option<(String, String)>,
}

const SELECT_POST: &str = "
    SELECT d.id, m.id, d.recipient, m.sender, v.chat_id, v.topic_id, m.body, a.id, a.action_hash,
           m.kind, m.recipients, d.room, coalesce(r.project, v.project), m.subject, m.created_ms
    FROM deliveries d
    JOIN messages m ON m.id = d.message_id
    JOIN conversations v ON v.id = m.conversation_id
    LEFT JOIN tasks r ON r.id = m.root_id
    LEFT JOIN approvals a ON a.message_id = m.id AND a.status = 'pending'
    WHERE d.channel = 'telegram'";

fn post_row(r: &Row<'_>) -> rusqlite::Result<Post> {
    let approval: Option<String> = r.get(7)?;
    let hash: Option<String> = r.get(8)?;
    Ok(Post {
        delivery_id: r.get(0)?,
        message_id: r.get(1)?,
        bot: r.get(2)?,
        sender: r.get(3)?,
        chat_id: r.get(4)?,
        topic_id: r.get(5)?,
        body: r.get(6)?,
        kind: r.get(9)?,
        recipients: json_col(r, 10)?,
        approval: approval.zip(hash),
        room: r.get(11)?,
        project: r.get(12)?,
        subject: r.get(13)?,
        created_ms: r.get(14)?,
    })
}

/// The oldest post for this room whose bot is not in `cooling_down`.
pub fn next_post(c: &Connection, room: Room, cooling_down: &[String]) -> Result<Option<Post>> {
    let sql = format!(
        "{SELECT_POST} AND d.state = 'queued' AND d.not_before_ms <= ?1
           AND d.recipient NOT IN (SELECT value FROM json_each(?2)) AND d.room = ?3
         ORDER BY d.id LIMIT 1"
    );
    let mut stmt = c.prepare_cached(&sql)?;
    Ok(stmt.query_row(params![now_ms(), serde_json::to_string(cooling_down)?, room], post_row).optional()?)
}

/// Posts after a delivery id, oldest first, whether Telegram has them or not.
pub fn posts_after(c: &Connection, delivery_id: i64) -> Result<Vec<Post>> {
    let mut stmt = c.prepare_cached(&format!("{SELECT_POST} AND d.id > ?1 ORDER BY d.id LIMIT 200"))?;
    Ok(stmt.query_map([delivery_id], post_row)?.collect::<rusqlite::Result<_>>()?)
}

/// The id before the newest `n` posts.
pub fn posts_before_last(c: &Connection, n: i64) -> Result<i64> {
    let sql = "SELECT id FROM deliveries WHERE channel = 'telegram' ORDER BY id DESC LIMIT 1 OFFSET ?1";
    Ok(c.query_row(sql, [n], |r| r.get(0)).optional()?.unwrap_or(0))
}

pub fn record_post(c: &Connection, chat_id: i64, tg_message_id: i32, message_id: &str) -> Result<()> {
    c.execute(
        "INSERT INTO telegram_posts (chat_id, tg_message_id, message_id) VALUES (?1, ?2, ?3)
         ON CONFLICT DO NOTHING",
        params![chat_id, tg_message_id, message_id],
    )?;
    Ok(())
}

/// Telegram ids of everything posted for a message.
pub fn posts_of(c: &Connection, message_id: &str) -> Result<Vec<(i64, i32)>> {
    let mut stmt =
        c.prepare("SELECT chat_id, tg_message_id FROM telegram_posts WHERE message_id = ?1 ORDER BY tg_message_id")?;
    let rows = stmt.query_map([message_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn message_for_post(c: &Connection, chat_id: i64, tg_message_id: i32) -> Result<Option<Message>> {
    let sql = format!(
        "SELECT {MESSAGE_COLS} FROM telegram_posts p JOIN messages m ON m.id = p.message_id
         WHERE p.chat_id = ?1 AND p.tg_message_id = ?2"
    );
    Ok(c.query_row(&sql, params![chat_id, tg_message_id], message_row).optional()?)
}

// ---- tasks ----------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Task {
    pub id: String,
    pub root_id: String,
    pub parent_id: Option<String>,
    pub conversation_id: String,
    pub project: String,
    pub mode: Mode,
    pub creator: String,
    pub assignee: Option<String>,
    pub state: TaskState,
    pub description: String,
    pub max_turns: i64,
    pub turns_used: i64,
    pub deadline_ms: i64,
    pub data: serde_json::Value,
}

const TASK_COLS: &str = "id, root_id, parent_id, conversation_id, project, mode, creator, assignee, \
                         state, description, max_turns, turns_used, deadline_ms, data";

fn task_row(r: &Row<'_>) -> rusqlite::Result<Task> {
    Ok(Task {
        id: r.get(0)?,
        root_id: r.get(1)?,
        parent_id: r.get(2)?,
        conversation_id: r.get(3)?,
        project: r.get(4)?,
        mode: r.get(5)?,
        creator: r.get(6)?,
        assignee: r.get(7)?,
        state: r.get(8)?,
        description: r.get(9)?,
        max_turns: r.get(10)?,
        turns_used: r.get(11)?,
        deadline_ms: r.get(12)?,
        data: json_col(r, 13)?,
    })
}

pub fn insert_task(c: &Connection, t: &Task) -> Result<()> {
    c.execute(
        "INSERT INTO tasks (id, root_id, parent_id, conversation_id, project, mode, creator, assignee,
                            state, description, max_turns, turns_used, deadline_ms, data,
                            created_ms, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15)",
        params![
            t.id,
            t.root_id,
            t.parent_id,
            t.conversation_id,
            t.project,
            t.mode,
            t.creator,
            t.assignee,
            t.state,
            t.description,
            t.max_turns,
            t.turns_used,
            t.deadline_ms,
            t.data.to_string(),
            now_ms()
        ],
    )?;
    Ok(())
}

pub fn task(c: &Connection, id: &str) -> Result<Option<Task>> {
    let sql = format!("SELECT {TASK_COLS} FROM tasks WHERE id = ?1");
    Ok(c.query_row(&sql, [id], task_row).optional()?)
}

/// How a task ended; empty while it runs.
pub fn result(c: &Connection, id: &str) -> Result<String> {
    let result = c.query_row("SELECT result FROM tasks WHERE id = ?1", [id], |r| r.get::<_, Option<String>>(0));
    Ok(result.optional()?.flatten().unwrap_or_default())
}

/// Running root tasks, newest first; of one conversation or of all.
pub fn running_roots(c: &Connection, conversation_id: Option<&str>) -> Result<Vec<Task>> {
    let sql = format!(
        "SELECT {TASK_COLS} FROM tasks
         WHERE state = 'running' AND id = root_id AND (?1 IS NULL OR conversation_id = ?1)
         ORDER BY created_ms DESC, rowid DESC"
    );
    let mut stmt = c.prepare(&sql)?;
    let rows = stmt.query_map([conversation_id], task_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Root tasks outside `except` that run or changed since `since_ms`, oldest first.
pub fn roots_since(c: &Connection, since_ms: i64, except: &str) -> Result<Vec<Task>> {
    let sql = format!(
        "SELECT {TASK_COLS} FROM tasks
         WHERE id = root_id AND conversation_id <> ?2 AND (state = 'running' OR updated_ms > ?1)
         ORDER BY created_ms, rowid"
    );
    let mut stmt = c.prepare(&sql)?;
    Ok(stmt.query_map(params![since_ms, except], task_row)?.collect::<rusqlite::Result<_>>()?)
}

/// Only a running task can change state, so a late result never revives one.
pub fn finish_task(c: &Connection, id: &str, state: TaskState, result: &str) -> Result<bool> {
    Ok(c.execute(
        "UPDATE tasks SET state = ?2, result = ?3, updated_ms = ?4 WHERE id = ?1 AND state = 'running'",
        params![id, state, result, now_ms()],
    )? == 1)
}

/// End a root together with its children and its waiting turns.
pub fn finish_root(c: &Connection, root_id: &str, state: TaskState, result: &str) -> Result<bool> {
    let changed = finish_task(c, root_id, state, result)?;
    if changed {
        c.execute(
            "UPDATE tasks SET state = ?2, updated_ms = ?3 WHERE root_id = ?1 AND state = 'running'",
            params![root_id, state, now_ms()],
        )?;
        c.execute(
            "UPDATE decisions SET status = 'unresolved', updated_ms = ?2
             WHERE root_id = ?1 AND status = 'voting'",
            params![root_id, now_ms()],
        )?;
        cancel_queued(c, root_id)?;
    }
    Ok(changed)
}

pub fn set_task_data(c: &Connection, id: &str, data: &serde_json::Value) -> Result<()> {
    c.execute("UPDATE tasks SET data = ?2, updated_ms = ?3 WHERE id = ?1", params![id, data.to_string(), now_ms()])?;
    Ok(())
}

pub fn count_children(c: &Connection, root_id: &str) -> Result<i64> {
    Ok(c.query_row("SELECT count(*) FROM tasks WHERE root_id = ?1 AND id <> root_id", [root_id], |r| r.get(0))?)
}

/// Give back a turn whose prompt never reached the agent.
pub fn refund_turn(c: &Connection, root_id: &str) -> Result<()> {
    c.execute("UPDATE tasks SET turns_used = max(turns_used - 1, 0) WHERE id = ?1", [root_id])?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum Claim {
    Claimed,
    /// The root ended, or the delivery is no longer queued.
    Gone,
    OutOfBudget(&'static str),
}

/// Take one turn from the root's budget and mark its deliveries active. This
/// is the only place a turn can start, so no path around the budget exists.
pub fn claim_turn(c: &Connection, root_id: &str, deliveries: &[i64]) -> Result<Claim> {
    let Some(root) = task(c, root_id)?.filter(|t| t.state == TaskState::Running) else {
        return Ok(Claim::Gone);
    };
    if root.turns_used >= root.max_turns {
        return Ok(Claim::OutOfBudget("turn limit"));
    }
    if now_ms() >= root.deadline_ms {
        return Ok(Claim::OutOfBudget("time limit"));
    }
    // What started before it may have made this turn unnecessary.
    let queued = "SELECT count(*) FROM deliveries WHERE id = ?1 AND state = 'queued'";
    for id in deliveries {
        if c.query_row(queued, [id], |r| r.get::<_, i64>(0))? == 0 {
            return Ok(Claim::Gone);
        }
    }
    for id in deliveries {
        c.execute("UPDATE deliveries SET state = 'active', updated_ms = ?2 WHERE id = ?1", params![id, now_ms()])?;
    }
    c.execute("UPDATE tasks SET turns_used = turns_used + 1 WHERE id = ?1", [root_id])?;
    Ok(Claim::Claimed)
}

/// After a crash nobody knows how far a running turn or send got, so neither is
/// repeated. Returns the interrupted agent turns.
pub fn mark_interrupted(c: &Connection) -> Result<Vec<QueuedTurn>> {
    let sql = format!(
        "SELECT {MESSAGE_COLS}, d.id, d.recipient, d.attempts
         FROM deliveries d JOIN messages m ON m.id = d.message_id
         WHERE d.channel = 'agent' AND d.state = 'active' ORDER BY d.id"
    );
    let turns: Vec<QueuedTurn> = c
        .prepare(&sql)?
        .query_map([], |r| {
            Ok(QueuedTurn {
                message: message_row(r)?,
                delivery_id: r.get(11)?,
                agent: r.get(12)?,
                attempts: r.get(13)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    c.execute(
        "UPDATE deliveries SET updated_ms = ?1,
                state = CASE channel WHEN 'agent' THEN 'interrupted' ELSE 'uncertain' END
         WHERE state = 'active'",
        [now_ms()],
    )?;
    c.execute("UPDATE approvals SET status = 'cancelled', updated_ms = ?1 WHERE status = 'pending'", [now_ms()])?;
    Ok(turns)
}

// ---- sessions ---------------------------------------------------------------

/// Runtime session id and the last message that session has been shown.
pub fn session(c: &Connection, conv: &str, agent: &str, workspace: &str) -> Result<Option<(String, i64)>> {
    Ok(c.query_row(
        "SELECT native_id, seen_seq FROM sessions
         WHERE conversation_id = ?1 AND agent = ?2 AND workspace = ?3",
        [conv, agent, workspace],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()?)
}

pub fn save_session(c: &Connection, conv: &str, agent: &str, workspace: &str, native_id: &str) -> Result<()> {
    c.execute(
        "INSERT INTO sessions (conversation_id, agent, workspace, native_id, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (conversation_id, agent, workspace) DO UPDATE SET native_id = ?4, updated_ms = ?5",
        params![conv, agent, workspace, native_id, now_ms()],
    )?;
    Ok(())
}

pub fn set_seen(c: &Connection, conv: &str, agent: &str, workspace: &str, seq: i64) -> Result<()> {
    c.execute(
        "UPDATE sessions SET seen_seq = max(seen_seq, ?4), updated_ms = ?5
         WHERE conversation_id = ?1 AND agent = ?2 AND workspace = ?3",
        params![conv, agent, workspace, seq, now_ms()],
    )?;
    Ok(())
}

pub fn forget_sessions(c: &Connection, conv: &str) -> Result<()> {
    c.execute("DELETE FROM sessions WHERE conversation_id = ?1", [conv])?;
    Ok(())
}

// ---- decisions --------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Decision {
    pub id: String,
    pub version: i64,
    pub root_id: String,
    pub conversation_id: String,
    pub project: String,
    pub proposer: String,
    pub proposal: String,
    pub rationale: String,
    pub voters: Vec<String>,
    pub votes: std::collections::BTreeMap<String, crate::council::Ballot>,
    pub status: DecisionStatus,
}

const DECISION_COLS: &str = "id, version, root_id, conversation_id, project, proposer, proposal, \
                             rationale, voters, votes, status";

fn decision_row(r: &Row<'_>) -> rusqlite::Result<Decision> {
    Ok(Decision {
        id: r.get(0)?,
        version: r.get(1)?,
        root_id: r.get(2)?,
        conversation_id: r.get(3)?,
        project: r.get(4)?,
        proposer: r.get(5)?,
        proposal: r.get(6)?,
        rationale: r.get(7)?,
        voters: json_col(r, 8)?,
        votes: json_col(r, 9)?,
        status: r.get(10)?,
    })
}

pub fn next_decision_id(c: &Connection) -> Result<String> {
    let n: i64 = c.query_row("SELECT count(DISTINCT id) FROM decisions", [], |r| r.get(0))?;
    Ok(format!("D{}", n + 1))
}

/// Store a new version. Earlier versions of the same decision, and their votes,
/// stop counting.
pub fn insert_decision(c: &Connection, d: &Decision) -> Result<()> {
    c.execute(
        "UPDATE decisions SET status = 'superseded', updated_ms = ?2 WHERE id = ?1 AND status <> 'superseded'",
        params![d.id, now_ms()],
    )?;
    c.execute(
        "INSERT INTO decisions (id, version, root_id, conversation_id, project, proposer, proposal,
                                rationale, voters, votes, status, created_ms, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)",
        params![
            d.id,
            d.version,
            d.root_id,
            d.conversation_id,
            d.project,
            d.proposer,
            d.proposal,
            d.rationale,
            serde_json::to_string(&d.voters)?,
            serde_json::to_string(&d.votes)?,
            d.status,
            now_ms()
        ],
    )?;
    Ok(())
}

pub fn open_decision(c: &Connection, root_id: &str) -> Result<Option<Decision>> {
    let sql = format!(
        "SELECT {DECISION_COLS} FROM decisions WHERE root_id = ?1 AND status = 'voting'
         ORDER BY created_ms DESC, version DESC LIMIT 1"
    );
    Ok(c.query_row(&sql, [root_id], decision_row).optional()?)
}

pub fn save_votes(c: &Connection, d: &Decision) -> Result<()> {
    c.execute(
        "UPDATE decisions SET votes = ?3, status = ?4, updated_ms = ?5 WHERE id = ?1 AND version = ?2",
        params![d.id, d.version, serde_json::to_string(&d.votes)?, d.status, now_ms()],
    )?;
    Ok(())
}

pub fn list_decisions(c: &Connection, project: &str, limit: i64) -> Result<Vec<Decision>> {
    let sql = format!(
        "SELECT {DECISION_COLS} FROM decisions WHERE project = ?1 AND status <> 'superseded'
         ORDER BY created_ms DESC, rowid DESC LIMIT ?2"
    );
    let mut stmt = c.prepare(&sql)?;
    let rows = stmt.query_map(params![project, limit], decision_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

// ---- memory -----------------------------------------------------------------

pub fn remember(c: &Connection, project: &str, author: &str, note: &str, message_id: &str) -> Result<()> {
    c.execute(
        "INSERT INTO memory (project, author, note, message_id, created_ms) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT DO NOTHING",
        params![project, author, note, message_id, now_ms()],
    )?;
    Ok(())
}

/// Newest notes first: id, author, note.
pub fn notes(c: &Connection, project: &str, limit: i64) -> Result<Vec<(i64, String, String)>> {
    let mut stmt = c.prepare("SELECT id, author, note FROM memory WHERE project = ?1 ORDER BY id DESC LIMIT ?2")?;
    let rows = stmt.query_map(params![project, limit], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn forget_note(c: &Connection, project: &str, id: i64) -> Result<bool> {
    Ok(c.execute("DELETE FROM memory WHERE project = ?1 AND id = ?2", params![project, id])? == 1)
}

// ---- approvals --------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Approval {
    pub id: String,
    pub root_id: String,
    pub message_id: String,
    pub agent: String,
    pub action_hash: String,
    pub expires_ms: i64,
}

pub fn insert_approval(c: &Connection, a: &Approval) -> Result<()> {
    c.execute(
        "INSERT INTO approvals (id, root_id, message_id, agent, action_hash, status, expires_ms, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?7)",
        params![a.id, a.root_id, a.message_id, a.agent, a.action_hash, a.expires_ms, now_ms()],
    )?;
    Ok(())
}

/// Moves a pending approval to its final status. False if it was not pending,
/// has expired, or the hash does not belong to it.
pub fn decide_approval(
    c: &Connection,
    id: &str,
    hash_prefix: &str,
    status: ApprovalStatus,
    by: Option<u64>,
) -> Result<bool> {
    Ok(c.execute(
        "UPDATE approvals SET status = ?3, decided_by = ?4, updated_ms = ?5
         WHERE id = ?1 AND status = 'pending' AND length(?2) >= 12
           AND substr(action_hash, 1, length(?2)) = ?2
           AND (?3 NOT IN ('approved','denied') OR expires_ms > ?5)",
        params![id, hash_prefix, status, by.map(i64::try_from).transpose()?, now_ms()],
    )? == 1)
}

// ---- schedules ---------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Schedule {
    pub id: i64,
    pub conversation_id: String,
    pub cron: String,
    pub prompt: String,
    pub next_ms: i64,
    pub last_root: Option<String>,
}

/// Schedules due at `due_ms`, or all of one conversation.
pub fn schedules(c: &Connection, due_ms: Option<i64>, conversation: Option<&str>) -> Result<Vec<Schedule>> {
    let mut stmt = c.prepare(
        "SELECT id, conversation_id, cron, prompt, next_ms, last_root FROM schedules
         WHERE (?1 IS NULL OR next_ms <= ?1) AND (?2 IS NULL OR conversation_id = ?2) ORDER BY id",
    )?;
    let rows = stmt.query_map(params![due_ms, conversation], |r| {
        Ok(Schedule {
            id: r.get(0)?,
            conversation_id: r.get(1)?,
            cron: r.get(2)?,
            prompt: r.get(3)?,
            next_ms: r.get(4)?,
            last_root: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn add_schedule(c: &Connection, conversation: &str, cron: &str, prompt: &str, next_ms: i64) -> Result<i64> {
    c.execute(
        "INSERT INTO schedules (conversation_id, cron, prompt, next_ms, created_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![conversation, cron, prompt, next_ms, now_ms()],
    )?;
    Ok(c.last_insert_rowid())
}

pub fn remove_schedule(c: &Connection, conversation: &str, id: i64) -> Result<bool> {
    Ok(c.execute("DELETE FROM schedules WHERE id = ?1 AND conversation_id = ?2", params![id, conversation])? == 1)
}

pub fn advance_schedule(c: &Connection, id: i64, next_ms: i64, last_root: Option<&str>) -> Result<()> {
    c.execute(
        "UPDATE schedules SET next_ms = ?2, last_root = coalesce(?3, last_root) WHERE id = ?1",
        params![id, next_ms, last_root],
    )?;
    Ok(())
}

/// Delete tasks that ended before `before_ms` with everything said in them.
/// Returns the number of deleted messages.
pub fn purge(c: &Connection, before_ms: i64) -> Result<usize> {
    const OLD: &str = "SELECT id FROM messages WHERE created_ms < ?1
         AND (root_id IS NULL OR root_id NOT IN (SELECT id FROM tasks WHERE state = 'running'))";
    for table in ["telegram_posts", "approvals", "deliveries"] {
        c.execute(&format!("DELETE FROM {table} WHERE message_id IN ({OLD})"), [before_ms])?;
    }
    let deleted = c.execute(&format!("DELETE FROM messages WHERE id IN ({OLD})"), [before_ms])?;
    c.execute(
        "DELETE FROM tasks WHERE updated_ms < ?1 AND root_id NOT IN (SELECT id FROM tasks WHERE state = 'running')",
        [before_ms],
    )?;
    Ok(deleted)
}

fn json_col<T: serde::de::DeserializeOwned>(r: &Row<'_>, i: usize) -> rusqlite::Result<T> {
    let text: String = r.get(i)?;
    serde_json::from_str(&text)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(i, rusqlite::types::Type::Text, Box::new(e)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let c = in_memory();
        let conv = Conversation {
            id: "c".into(),
            chat_id: -1,
            topic_id: None,
            project: "p".into(),
            mode: Mode::Auto,
            last_agents: vec![],
            context_from: 0,
        };
        save_conversation(&c, &conv).unwrap();
        c
    }

    fn root(c: &Connection, max_turns: i64, deadline_ms: i64) -> Task {
        let id = new_id();
        let t = Task {
            id: id.clone(),
            root_id: id,
            parent_id: None,
            conversation_id: "c".into(),
            project: "p".into(),
            mode: Mode::Auto,
            creator: "owner".into(),
            assignee: None,
            state: TaskState::Running,
            description: "x".into(),
            max_turns,
            turns_used: 0,
            deadline_ms,
            data: serde_json::json!({}),
        };
        insert_task(c, &t).unwrap();
        t
    }

    fn turn(c: &Connection, root: &Task, kind: Kind, parent: Option<&Message>, agents: &[&str]) -> Message {
        let mut m = Message::new("c", "claude", kind, "hi").root(&root.id);
        if let Some(p) = parent {
            m = m.parent(p);
        }
        assert!(insert_message(c, &m, None).unwrap());
        for a in agents {
            queue_turn(c, &m.id, a).unwrap();
        }
        m
    }

    #[test]
    fn migrations_run_once() {
        let mut c = db();
        migrate(&mut c).unwrap();
        c.pragma_update(None, "user_version", 99).unwrap();
        assert!(migrate(&mut c).is_err());
    }

    #[test]
    fn a_database_of_the_first_version_keeps_its_waiting_posts() {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch(MIGRATIONS[0]).unwrap();
        c.pragma_update(None, "user_version", 1).unwrap();
        c.execute_batch(
            "INSERT INTO conversations (id, chat_id, project, mode, last_agents) VALUES ('c', -1, 'p', 'auto', '[]');
             INSERT INTO messages (id, conversation_id, sender, kind, recipients, body, created_ms)
             VALUES ('m', 'c', 'claude', 'answer', '[]', 'hello', 1);
             INSERT INTO deliveries (message_id, channel, recipient, updated_ms) VALUES ('m', 'telegram', 'claude', 1);",
        )
        .unwrap();
        migrate(&mut c).unwrap();
        let post = next_post(&c, Room::Main, &[]).unwrap().unwrap();
        assert_eq!((post.body.as_str(), post.room, post.project.as_str()), ("hello", Room::Main, "p"));
        assert!(take_inbox(&c).unwrap().is_empty());
    }

    #[test]
    fn the_same_dedupe_key_is_stored_once() {
        let c = db();
        let a = Message::new("c", "owner", Kind::User, "one");
        let b = Message::new("c", "owner", Kind::User, "two");
        assert!(insert_message(&c, &a, Some("tg:1")).unwrap());
        assert!(!insert_message(&c, &b, Some("tg:1")).unwrap());
        assert!(message(&c, &b.id).unwrap().is_none());
    }

    #[test]
    fn a_turn_needs_budget_time_and_a_running_root() {
        let c = db();
        let later = now_ms() + 60_000;
        let r = root(&c, 1, later);
        turn(&c, &r, Kind::Question, None, &["codex", "agy"]);
        let q = startable_turns(&c).unwrap();
        assert_eq!(q.len(), 2);
        assert_eq!(claim_turn(&c, &r.id, &[q[0].delivery_id]).unwrap(), Claim::Claimed);
        assert_eq!(claim_turn(&c, &r.id, &[q[1].delivery_id]).unwrap(), Claim::OutOfBudget("turn limit"));

        let expired = root(&c, 5, now_ms() - 1);
        assert_eq!(claim_turn(&c, &expired.id, &[]).unwrap(), Claim::OutOfBudget("time limit"));

        assert!(finish_root(&c, &r.id, TaskState::Cancelled, "stopped").unwrap());
        assert!(startable_turns(&c).unwrap().is_empty(), "queued turns die with the root");
        assert_eq!(claim_turn(&c, &r.id, &[]).unwrap(), Claim::Gone);
        assert!(!finish_root(&c, &r.id, TaskState::Completed, "late").unwrap());
    }

    #[test]
    fn answers_wait_until_every_asked_agent_is_done() {
        let c = db();
        let r = root(&c, 9, now_ms() + 60_000);
        let q = turn(&c, &r, Kind::Question, None, &["codex", "agy"]);
        let asked = startable_turns(&c).unwrap();
        set_delivery(&c, asked[0].delivery_id, DeliveryState::Done, None).unwrap();
        turn(&c, &r, Kind::Answer, Some(&q), &["claude"]);
        assert!(startable_turns(&c).unwrap().iter().all(|t| t.agent != "claude"));
        set_delivery(&c, asked[1].delivery_id, DeliveryState::Failed, Some("x")).unwrap();
        assert_eq!(startable_turns(&c).unwrap()[0].agent, "claude");
    }

    #[test]
    fn a_restart_interrupts_running_work_but_keeps_the_queue() {
        let c = db();
        let r = root(&c, 9, now_ms() + 60_000);
        let m = turn(&c, &r, Kind::Question, None, &["codex", "agy"]);
        queue_post(&c, &m.id, "claude", Room::Main).unwrap();
        let q = startable_turns(&c).unwrap();
        claim_turn(&c, &r.id, &[q[0].delivery_id]).unwrap();
        let post = next_post(&c, Room::Main, &[]).unwrap().unwrap();
        set_delivery(&c, post.delivery_id, DeliveryState::Active, None).unwrap();

        let hit = mark_interrupted(&c).unwrap();
        assert_eq!(hit.iter().map(|t| t.agent.as_str()).collect::<Vec<_>>(), ["codex"]);
        assert!(next_post(&c, Room::Main, &[]).unwrap().is_none(), "an uncertain post is not repeated");
        assert_eq!(startable_turns(&c).unwrap().len(), 1);
    }

    #[test]
    fn approvals_are_single_use_and_bound_to_their_hash() {
        let c = db();
        let r = root(&c, 9, now_ms() + 60_000);
        let new = |id: &str, expires_ms| {
            let m = turn(&c, &r, Kind::ApprovalRequest, None, &[]);
            let hash = "a".repeat(64);
            let a = Approval {
                id: id.into(),
                root_id: r.id.clone(),
                message_id: m.id,
                agent: "codex".into(),
                action_hash: hash,
                expires_ms,
            };
            insert_approval(&c, &a).unwrap();
        };
        let good = "a".repeat(16);
        new("one", now_ms() + 60_000);
        assert!(
            !decide_approval(&c, "one", &"b".repeat(16), ApprovalStatus::Approved, Some(1)).unwrap(),
            "other action"
        );
        assert!(!decide_approval(&c, "one", "a", ApprovalStatus::Approved, Some(1)).unwrap(), "hash too short");
        assert!(decide_approval(&c, "one", &good, ApprovalStatus::Approved, Some(1)).unwrap());
        assert!(!decide_approval(&c, "one", &good, ApprovalStatus::Approved, Some(1)).unwrap(), "replay");
        new("old", now_ms() - 1);
        assert!(!decide_approval(&c, "old", &good, ApprovalStatus::Approved, Some(1)).unwrap(), "expired");
        assert!(decide_approval(&c, "old", &good, ApprovalStatus::Expired, None).unwrap());
    }
}
