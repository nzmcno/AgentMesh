//! What still has to be told to Telegram. Rows of one job go out in order.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::{json_col, to_json};
use crate::domain::{JobId, now_ms};
use crate::redact::redact;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Button {
    pub text: String,
    pub data: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Message,
    CreateTopic,
    CloseTopic,
    ReopenTopic,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Message => "message",
            Kind::CreateTopic => "create_topic",
            Kind::CloseTopic => "close_topic",
            Kind::ReopenTopic => "reopen_topic",
        }
    }
}

/// Where a row goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum To {
    /// The topic of its job, as soon as that exists.
    Job,
    General,
    Thread(i32),
}

pub struct NewPost<'a> {
    /// The same key is never sent twice.
    pub key: &'a str,
    pub job: Option<JobId>,
    pub kind: Kind,
    pub chat_id: i64,
    pub to: To,
    pub body: &'a str,
    pub buttons: &'a [Button],
    pub silent: bool,
}

#[derive(Debug, Clone)]
pub struct Post {
    pub id: i64,
    pub job: Option<JobId>,
    pub kind: Kind,
    pub chat_id: i64,
    /// `None` is General.
    pub thread_id: Option<i32>,
    pub body: String,
    pub buttons: Vec<Button>,
    pub silent: bool,
    pub attempts: i64,
}

pub fn add(c: &Connection, new: &NewPost<'_>) -> Result<()> {
    let thread = match new.to {
        To::Job => None,
        To::General => Some(0),
        To::Thread(id) => Some(id),
    };
    c.execute(
        "INSERT OR IGNORE INTO outbox (key, job, kind, chat_id, thread_id, body, buttons, silent, state, created_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'queued', ?9)",
        params![
            new.key,
            new.job,
            new.kind.as_str(),
            new.chat_id,
            thread,
            redact(new.body),
            to_json(&new.buttons)?,
            new.silent,
            now_ms(),
        ],
    )?;
    Ok(())
}

/// The next row that can go out. One that waits for a retry holds back the
/// later ones of its job, and nothing else.
pub fn next(c: &Connection, now: i64) -> Result<Option<Post>> {
    let sql = "
        SELECT outbox.*, jobs.thread_id AS job_thread FROM outbox LEFT JOIN jobs ON jobs.id = outbox.job
        WHERE outbox.state = 'queued' AND outbox.next_ms <= ?1
          AND (outbox.thread_id IS NOT NULL OR outbox.kind = 'create_topic' OR jobs.thread_id IS NOT NULL)
          AND NOT EXISTS (
              SELECT 1 FROM outbox AS earlier
              WHERE earlier.job = outbox.job AND earlier.id < outbox.id AND earlier.state = 'queued'
                AND earlier.next_ms > ?1)
        ORDER BY outbox.id LIMIT 1";
    let row = c.query_row(sql, [now], |r| {
        let kind: String = r.get("kind")?;
        let own: Option<i32> = r.get("thread_id")?;
        let of_job: Option<i32> = r.get("job_thread")?;
        Ok(Post {
            id: r.get("id")?,
            job: r.get("job")?,
            kind: match kind.as_str() {
                "create_topic" => Kind::CreateTopic,
                "close_topic" => Kind::CloseTopic,
                "reopen_topic" => Kind::ReopenTopic,
                _ => Kind::Message,
            },
            chat_id: r.get("chat_id")?,
            thread_id: own.or(of_job).filter(|id| *id != 0),
            body: r.get("body")?,
            buttons: json_col(r, "buttons")?,
            silent: r.get("silent")?,
            attempts: r.get("attempts")?,
        })
    });
    Ok(row.optional()?)
}

pub fn sending(c: &Connection, id: i64) -> Result<()> {
    c.execute("UPDATE outbox SET state = 'sending', attempts = attempts + 1 WHERE id = ?1", [id])?;
    Ok(())
}

pub fn sent(c: &Connection, id: i64, message_id: Option<i32>) -> Result<()> {
    c.execute(
        "UPDATE outbox SET state = 'sent', message_id = ?2, error = NULL WHERE id = ?1",
        params![id, message_id],
    )?;
    Ok(())
}

pub fn later(c: &Connection, id: i64, at_ms: i64, why: &str) -> Result<()> {
    c.execute("UPDATE outbox SET state = 'queued', next_ms = ?2, error = ?3 WHERE id = ?1", params![id, at_ms, why])?;
    Ok(())
}

pub fn refused(c: &Connection, id: i64, why: &str) -> Result<()> {
    c.execute("UPDATE outbox SET state = 'refused', error = ?2 WHERE id = ?1", params![id, why])?;
    Ok(())
}

pub fn uncertain(c: &Connection, id: i64, why: &str) -> Result<()> {
    c.execute("UPDATE outbox SET state = 'uncertain', error = ?2 WHERE id = ?1", params![id, why])?;
    Ok(())
}

/// Keep the posts of a job whose topic is gone until it has another one.
pub fn hold(c: &Connection, job: JobId, id: i64) -> Result<()> {
    c.execute(
        "UPDATE outbox SET state = 'held' WHERE job = ?1 AND thread_id IS NULL AND kind = 'message'
         AND (state = 'queued' OR id = ?2)",
        params![job, id],
    )?;
    Ok(())
}

/// Send a post once more, with the same buttons.
pub fn repeat(c: &Connection, key: &str) -> Result<()> {
    c.execute(
        "UPDATE outbox SET state = 'queued', next_ms = 0, attempts = 0, message_id = NULL
         WHERE key = ?1 AND state = 'sent'",
        [key],
    )?;
    Ok(())
}

pub fn release(c: &Connection, job: JobId) -> Result<()> {
    c.execute("UPDATE outbox SET state = 'queued', next_ms = 0 WHERE job = ?1 AND state = 'held'", [job])?;
    Ok(())
}

/// After a crash: what was being sent. A message may appear twice, which is
/// harmless; a topic must not.
pub fn interrupted(c: &Connection) -> Result<Vec<(i64, Kind, Option<JobId>)>> {
    let mut stmt = c.prepare("SELECT id, kind, job FROM outbox WHERE state = 'sending' ORDER BY id")?;
    let rows = stmt.query_map([], |r| {
        let kind: String = r.get(1)?;
        Ok((r.get(0)?, if kind == "create_topic" { Kind::CreateTopic } else { Kind::Message }, r.get(2)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Messages after the post `last`, with the job they belong to. All, or those
/// of one job.
pub fn after(c: &Connection, job: Option<JobId>, last: i64) -> Result<Vec<(i64, Option<JobId>, String)>> {
    let mut stmt = c.prepare(
        "SELECT id, job, body FROM outbox WHERE kind = 'message' AND id > ?1 AND (?2 IS NULL OR job = ?2)
         ORDER BY id LIMIT 100",
    )?;
    let rows = stmt.query_map(params![last, job], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The post after which `count` messages follow.
pub fn before_last(c: &Connection, job: Option<JobId>, count: u32) -> Result<i64> {
    let sql = "SELECT id FROM outbox WHERE kind = 'message' AND (?1 IS NULL OR job = ?1)
               ORDER BY id DESC LIMIT 1 OFFSET ?2";
    Ok(c.query_row(sql, params![job, count], |r| r.get(0)).optional()?.unwrap_or(0))
}

/// The Telegram message that shows the post with this key.
pub fn message_of(c: &Connection, key: &str) -> Result<Option<(i64, i32)>> {
    let sql = "SELECT chat_id, message_id FROM outbox WHERE key = ?1 AND message_id IS NOT NULL";
    Ok(c.query_row(sql, [key], |r| Ok((r.get(0)?, r.get(1)?))).optional()?)
}

pub fn body_of(c: &Connection, key: &str) -> Result<Option<String>> {
    Ok(c.query_row("SELECT body FROM outbox WHERE key = ?1", [key], |r| r.get(0)).optional()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{in_memory, jobs};

    fn post(c: &Connection, key: &str, job: Option<JobId>, kind: Kind, to: To) {
        add(c, &NewPost { key, job, kind, chat_id: -100, to, body: key, buttons: &[], silent: false }).unwrap();
    }

    #[test]
    fn posts_wait_for_their_topic_and_keep_their_order() {
        let c = in_memory();
        let mut job = jobs::sample(&c);
        post(&c, "topic", Some(job.id), Kind::CreateTopic, To::General);
        post(&c, "one", Some(job.id), Kind::Message, To::Job);
        post(&c, "one", Some(job.id), Kind::Message, To::Job);
        post(&c, "two", Some(job.id), Kind::Message, To::Job);
        post(&c, "general", None, Kind::Message, To::General);
        let take = |now| {
            let post = next(&c, now).unwrap()?;
            sending(&c, post.id).unwrap();
            Some(post)
        };
        assert_eq!(take(1).unwrap().kind, Kind::CreateTopic);
        let general = take(1).unwrap();
        assert_eq!((general.body.as_str(), general.thread_id), ("general", None));
        assert!(take(1).is_none(), "the others have no topic yet");

        job.thread_id = Some(12);
        jobs::save(&c, &mut job).unwrap();
        let one = take(1).unwrap();
        assert_eq!((one.body.as_str(), one.thread_id), ("one", Some(12)));
        later(&c, one.id, 50, "429").unwrap();
        assert!(take(1).is_none(), "a pause does not change the order");
        assert_eq!(take(50).unwrap().body, "one");
        assert_eq!(take(50).unwrap().body, "two");
        assert!(take(50).is_none(), "the same key is sent once");
    }

    #[test]
    fn posts_of_a_lost_topic_are_kept() {
        let c = in_memory();
        let mut job = jobs::sample(&c);
        job.thread_id = Some(12);
        jobs::save(&c, &mut job).unwrap();
        post(&c, "one", Some(job.id), Kind::Message, To::Job);
        post(&c, "two", Some(job.id), Kind::Message, To::Job);
        let one = next(&c, 1).unwrap().unwrap();
        sending(&c, one.id).unwrap();
        hold(&c, job.id, one.id).unwrap();
        assert!(next(&c, 1).unwrap().is_none());
        release(&c, job.id).unwrap();
        assert_eq!(next(&c, 1).unwrap().unwrap().body, "one");
    }
}
