//! SQLite storage: one thread owns the only connection, everyone else sends it
//! closures over a bounded queue.
//!
//! The functions taking `&Connection` are meant to be combined inside one
//! [`Store::tx`] call, so a change and everything it causes are committed
//! together or not at all. Nothing in there may wait for a network or a
//! process.

pub mod jobs;
pub mod outbox;
pub mod records;
pub mod tasks;

use anyhow::{Context, Result, anyhow, ensure};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

use crate::domain::{JobId, now_ms};
use crate::redact::redact;

/// Forward only. A released file is never changed, only followed by another.
const MIGRATIONS: [&str; 1] = [include_str!("../../migrations/0001_init.sql")];
/// "Claw": marks the file as ours, so another database is not touched.
const APPLICATION_ID: i32 = 0x436c_6177;

type Work = Box<dyn FnOnce(&mut Connection) + Send>;

#[derive(Clone)]
pub struct Store {
    work: mpsc::Sender<Work>,
}

impl Store {
    /// Open or create the database and start its thread. The thread ends when
    /// the last `Store` is dropped.
    pub fn open(path: &Path) -> Result<Self> {
        let what = || format!("cannot open database {}", path.display());
        if !path.exists() {
            private_file(path).with_context(what)?;
        }
        let mut conn = Connection::open(path).with_context(what)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        migrate(&mut conn, Some(path))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // Telegram forgets a message once we say that we have it, so a commit
        // has to survive a power cut.
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", true)?;

        let (work, mut queue) = mpsc::channel::<Work>(256);
        std::thread::Builder::new().name("store".into()).spawn(move || {
            while let Some(work) = queue.blocking_recv() {
                work(&mut conn);
            }
            let _ = conn.execute_batch("PRAGMA optimize");
        })?;
        Ok(Self { work })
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

    /// A consistent copy of the live database, in a new file.
    pub async fn backup_to(&self, target: PathBuf) -> Result<()> {
        private_file(&target)?;
        self.run(move |conn| Ok(conn.backup("main", &target, None::<fn(rusqlite::backup::Progress)>)?)).await
    }

    /// False once the database thread has ended, which cannot be repaired.
    pub fn is_alive(&self) -> bool {
        !self.work.is_closed()
    }

    async fn run<R, F>(&self, f: F) -> Result<R>
    where
        R: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<R> + Send + 'static,
    {
        let (reply, answer) = oneshot::channel();
        let work: Work = Box::new(move |conn| {
            let _ = reply.send(f(conn));
        });
        self.work.send(work).await.map_err(|_| anyhow!("the database thread has stopped"))?;
        answer.await.context("the database thread dropped a request")?
    }
}

/// Create an empty file that only this user can read. SQLite gives the files
/// it adds the same rights.
fn private_file(path: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path);
    file.with_context(|| format!("cannot create {}", path.display()))?;
    Ok(())
}

/// Refuses a damaged file and one that belongs to another program. An older
/// version of our own is copied before it is changed.
fn migrate(conn: &mut Connection, path: Option<&Path>) -> Result<()> {
    let number = |name: &str| conn.pragma_query_value(None, name, |r| r.get::<_, i32>(0));
    let (owner, done) = (number("application_id")?, usize::try_from(number("user_version")?)?);
    let tables: i64 = conn.query_row("SELECT count(*) FROM sqlite_schema", [], |r| r.get(0))?;
    ensure!(
        owner == APPLICATION_ID || (owner == 0 && tables == 0),
        "this is not a ClawMesh database; choose another storage.path"
    );
    ensure!(done <= MIGRATIONS.len(), "the database was written by a newer version (schema {done})");
    if done > 0 {
        let state: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        ensure!(state == "ok", "the database is damaged ({state}); restore a backup");
    }
    if done == MIGRATIONS.len() {
        return Ok(());
    }
    if let Some(path) = path.filter(|_| done > 0) {
        let copy = path.with_extension(format!("before-{}", done + 1));
        if !copy.exists() {
            private_file(&copy)?;
            conn.backup("main", &copy, None::<fn(rusqlite::backup::Progress)>)
                .with_context(|| format!("cannot write the backup {}", copy.display()))?;
        }
    }
    for (version, sql) in (1u32..).zip(MIGRATIONS).skip(done) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql).with_context(|| format!("migration {version}"))?;
        tx.pragma_update(None, "user_version", version)?;
        tx.pragma_update(None, "application_id", APPLICATION_ID)?;
        tx.commit()?;
    }
    Ok(())
}

#[cfg(test)]
pub fn in_memory() -> Connection {
    let mut conn = Connection::open_in_memory().unwrap();
    migrate(&mut conn, None).unwrap();
    conn.pragma_update(None, "foreign_keys", true).unwrap();
    conn
}

/// A column that holds JSON.
fn json_col<T: DeserializeOwned>(r: &Row<'_>, name: &str) -> rusqlite::Result<T> {
    let text: String = r.get(name)?;
    serde_json::from_str(&text)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e)))
}

fn to_json<T: Serialize>(value: &T) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

// ---- settings and input ----------------------------------------------------------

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

pub fn save_project(c: &Connection, id: &str, path: &Path) -> Result<()> {
    c.execute(
        "INSERT INTO projects (id, path, updated_ms) VALUES (?1, ?2, ?3)
         ON CONFLICT (id) DO UPDATE SET path = ?2, updated_ms = ?3",
        params![id, path.to_string_lossy(), now_ms()],
    )?;
    Ok(())
}

/// New jobs get higher numbers than this one. Its folder and branch may still
/// be there although this database, an older copy or a new one, does not know
/// it.
pub fn number_after(c: &Connection, last: JobId) -> Result<()> {
    let known = c.execute("UPDATE sqlite_sequence SET seq = max(seq, ?1) WHERE name = 'jobs'", [last])?;
    if known == 0 {
        c.execute("INSERT INTO sqlite_sequence (name, seq) VALUES ('jobs', ?1)", [last])?;
    }
    Ok(())
}

/// Note an update before anything is done about it. False if it was handled
/// before, in which case nothing may be done.
pub fn first_time(c: &Connection, bot: i64, update: i64, message: Option<i32>) -> Result<bool> {
    let new = c.execute(
        "INSERT OR IGNORE INTO ingress (bot_id, update_id, message_id, disposition, received_ms)
         VALUES (?1, ?2, ?3, 'taken', ?4)",
        params![bot, update, message, now_ms()],
    )?;
    Ok(new == 1)
}

pub fn dispose(c: &Connection, bot: i64, update: i64, job: Option<JobId>, what: &str) -> Result<()> {
    c.execute(
        "UPDATE ingress SET job = ?3, disposition = ?4 WHERE bot_id = ?1 AND update_id = ?2",
        params![bot, update, job, what],
    )?;
    Ok(())
}

#[derive(Debug)]
pub struct LocalInput {
    pub id: i64,
    pub job: Option<JobId>,
    pub text: String,
}

pub fn add_local_input(c: &Connection, job: Option<JobId>, text: &str) -> Result<i64> {
    let sql = "INSERT INTO local_input (job, text, created_ms) VALUES (?1, ?2, ?3)";
    c.execute(sql, params![job, redact(text), now_ms()])?;
    Ok(c.last_insert_rowid())
}

pub fn has_local_input(c: &Connection, id: i64) -> Result<bool> {
    Ok(c.query_row("SELECT count(*) FROM local_input WHERE id = ?1", [id], |r| r.get::<_, i64>(0))? > 0)
}

pub fn take_local_input(c: &Connection) -> Result<Option<LocalInput>> {
    let row = c
        .query_row("SELECT id, job, text FROM local_input ORDER BY id LIMIT 1", [], |r| {
            Ok(LocalInput { id: r.get(0)?, job: r.get(1)?, text: r.get(2)? })
        })
        .optional()?;
    if let Some(row) = &row {
        c.execute("DELETE FROM local_input WHERE id = ?1", [row.id])?;
    }
    Ok(row)
}

/// Delete finished jobs last touched before `before_ms`, and old input records.
/// Returns the deleted jobs, whose files the caller removes.
pub fn purge(c: &Connection, before_ms: i64) -> Result<Vec<JobId>> {
    let mut stmt =
        c.prepare("SELECT id FROM jobs WHERE state IN ('done', 'cancelled', 'failed') AND updated_ms < ?1")?;
    let jobs = stmt.query_map([before_ms], |r| r.get(0))?.collect::<Result<Vec<JobId>, _>>()?;
    for job in &jobs {
        c.execute("DELETE FROM jobs WHERE id = ?1", [job])?;
    }
    c.execute("DELETE FROM ingress WHERE received_ms < ?1", [before_ms])?;
    c.execute(
        "DELETE FROM outbox WHERE job IS NULL AND state NOT IN ('queued', 'held') AND created_ms < ?1",
        [before_ms],
    )?;
    Ok(jobs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_update_is_taken_once() {
        let c = in_memory();
        assert!(first_time(&c, 1, 10, Some(5)).unwrap());
        assert!(!first_time(&c, 1, 10, Some(5)).unwrap());
        assert!(first_time(&c, 2, 10, None).unwrap(), "another bot counts for itself");
    }

    #[tokio::test]
    async fn a_commit_survives_a_power_cut() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("s.db")).unwrap();
        let level = store.tx(|c| Ok(c.pragma_query_value(None, "synchronous", |r| r.get::<_, i64>(0))?)).await;
        assert_eq!(level.unwrap(), 2, "FULL: the disk has it before we say so");
    }

    #[tokio::test]
    async fn other_and_damaged_databases_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("other.db");
        Connection::open(&path).unwrap().execute_batch("CREATE TABLE t (x)").unwrap();
        let error = Store::open(&path).err().unwrap();
        assert!(error.to_string().contains("not a ClawMesh database"), "{error:#}");

        let path = dir.path().join("newer.db");
        drop(Store::open(&path).unwrap());
        Connection::open(&path).unwrap().pragma_update(None, "user_version", 99).unwrap();
        assert!(Store::open(&path).err().unwrap().to_string().contains("newer version"));
    }

    #[tokio::test]
    async fn a_failed_transaction_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("s.db")).unwrap();
        let failed: Result<()> = store
            .tx(|c| {
                set_setting(c, "a", "1")?;
                anyhow::bail!("stop")
            })
            .await;
        assert!(failed.is_err());
        assert_eq!(store.tx(|c| setting(c, "a")).await.unwrap(), None);
        store.tx(|c| set_setting(c, "a", "2")).await.unwrap();

        let copy = dir.path().join("copy.db");
        store.backup_to(copy.clone()).await.unwrap();
        let restored = Store::open(&copy).unwrap();
        assert_eq!(restored.tx(|c| setting(c, "a")).await.unwrap().as_deref(), Some("2"));
    }
}
