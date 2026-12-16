//! Child processes: isolated process group, minimal environment, and a
//! shutdown that takes descendants along.

use anyhow::{Context, Result};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use crate::redact::redact;

/// Largest single protocol line we accept.
pub const MAX_FRAME: usize = 8 * 1024 * 1024;
const STDERR_KEPT: usize = 8 * 1024;

/// Copied from our environment when set. Everything else, above all the bot
/// tokens, stays out of agent processes.
const ENV_ALLOWED: [&str; 17] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "XDG_RUNTIME_DIR",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

#[derive(Debug, Clone)]
pub struct Spec {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Names copied from our environment in addition to the fixed list.
    pub env_pass: Vec<String>,
    pub env: Vec<(String, String)>,
}

pub struct Process {
    child: Child,
    group: Pid,
    stderr: Arc<Mutex<VecDeque<u8>>>,
    stderr_reader: JoinHandle<()>,
    finished: bool,
}

/// Start `command` from the allowlist instead of our own environment. Use this
/// for every child process, not only for agents.
pub fn clean_env(command: &mut Command, extra: &[String]) {
    command.env_clear();
    for name in ENV_ALLOWED.iter().copied().chain(extra.iter().map(String::as_str)) {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
}

pub fn spawn(spec: &Spec, cwd: &Path) -> Result<(Process, ChildStdin, ChildStdout)> {
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    clean_env(&mut command, &spec.env_pass);
    command.envs(spec.env.iter().map(|(k, v)| (k, v)));

    let mut child = command.spawn().with_context(|| format!("cannot start {}", spec.program.display()))?;
    let pid = child.id().context("the process ended before it could be used")?;
    let stdin = child.stdin.take().context("no stdin")?;
    let stdout = child.stdout.take().context("no stdout")?;
    let mut pipe = child.stderr.take().context("no stderr")?;

    // Always drained, or a chatty agent would block on a full pipe.
    let stderr = Arc::new(Mutex::new(VecDeque::new()));
    let kept = stderr.clone();
    let stderr_reader = tokio::spawn(async move {
        let mut chunk = [0u8; 4096];
        while let Ok(n @ 1..) = pipe.read(&mut chunk).await {
            let mut tail = kept.lock().unwrap_or_else(PoisonError::into_inner);
            tail.extend(&chunk[..n]);
            let extra = tail.len().saturating_sub(STDERR_KEPT);
            tail.drain(..extra);
        }
    });
    let group = Pid::from_raw(i32::try_from(pid)?);
    Ok((Process { child, group, stderr, stderr_reader, finished: false }, stdin, stdout))
}

impl Process {
    /// Resolves when the direct child has exited. Safe to call repeatedly and
    /// to cancel.
    pub async fn exited(&mut self) -> Option<ExitStatus> {
        self.child.wait().await.ok()
    }

    /// For a process that has ended or closed its output: the exit status and
    /// its last words on stderr.
    pub async fn last_words(&mut self) -> String {
        let status = timeout(Duration::from_millis(500), self.exited()).await.ok().flatten();
        let status = status.map_or_else(|| "closed its output".to_owned(), |s| s.to_string());
        // The exit can be seen before stderr was read to its end. A surviving
        // grandchild may hold the pipe open, hence the limit.
        if !self.stderr_reader.is_finished() {
            let _ = timeout(Duration::from_millis(500), &mut self.stderr_reader).await;
        }
        format!("{status}\n{}", self.stderr_tail())
    }

    /// Last lines of stderr, with secrets removed.
    fn stderr_tail(&self) -> String {
        let tail = self.stderr.lock().unwrap_or_else(PoisonError::into_inner);
        let bytes: Vec<u8> = tail.iter().copied().collect();
        let text = redact(&String::from_utf8_lossy(&bytes));
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        lines[lines.len().saturating_sub(3)..].join("\n")
    }

    /// Stop the whole group: wait for a voluntary exit (the caller has closed
    /// stdin), then SIGTERM, then SIGKILL. Returns once the child is reaped.
    pub async fn shutdown(mut self, grace: Duration) {
        if timeout(Duration::from_millis(500), self.child.wait()).await.is_err() {
            let _ = killpg(self.group, Signal::SIGTERM);
            let _ = timeout(grace, self.child.wait()).await;
        }
        // The leader may be gone while its descendants are not. Signalling the
        // group right after the reap is safe: a pid is not reused as long as a
        // group with that id has members.
        let _ = killpg(self.group, Signal::SIGKILL);
        let _ = self.child.wait().await;
        // One signal can miss a process that is being forked at that moment, so
        // repeat it until the group is empty.
        let mut tries = 0;
        while killpg(self.group, Signal::SIGKILL).is_ok() {
            tries += 1;
            if tries == 200 {
                tracing::warn!(group = self.group.as_raw(), "processes of an agent could not be ended");
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
        self.finished = true;
    }
}

impl Drop for Process {
    /// Fallback for panics and aborted tasks; the normal path is `shutdown`.
    fn drop(&mut self) {
        if !self.finished {
            let _ = killpg(self.group, Signal::SIGKILL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tokio::io::{AsyncBufReadExt, BufReader};

    fn sh(script: &str) -> Spec {
        Spec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env_pass: vec![],
            env: vec![("EXTRA".into(), "yes".into())],
        }
    }

    fn alive(pid: i32) -> bool {
        nix::sys::signal::kill(Pid::from_raw(pid), None).is_ok()
    }

    #[tokio::test]
    async fn shutdown_kills_grandchildren_that_ignore_sigterm() {
        let spec = sh("trap '' TERM; (trap '' TERM; sleep 60) & echo $!; sleep 60");
        let (process, stdin, stdout) = spawn(&spec, Path::new("/")).unwrap();
        let line = BufReader::new(stdout).lines().next_line().await.unwrap().unwrap();
        let grandchild: i32 = line.trim().parse().unwrap();
        assert!(alive(grandchild));
        drop(stdin);
        let started = Instant::now();
        process.shutdown(Duration::from_millis(200)).await;
        assert!(started.elapsed() < Duration::from_secs(5));
        for _ in 0..50 {
            if !alive(grandchild) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("grandchild {grandchild} survived");
    }

    #[tokio::test]
    async fn shutdown_catches_processes_that_are_just_being_started() {
        for round in 0..6 {
            let (process, stdin, _stdout) =
                spawn(&sh("trap '' TERM; while :; do sleep 0.3 & done"), Path::new("/")).unwrap();
            let group = process.group;
            drop(stdin);
            process.shutdown(Duration::from_millis(1)).await;
            assert!(killpg(group, None).is_err(), "round {round}: something survived");
        }
    }

    #[tokio::test]
    async fn the_environment_is_an_allowlist() {
        let (process, _stdin, mut stdout) = spawn(&sh("env"), Path::new("/")).unwrap();
        let mut text = String::new();
        stdout.read_to_string(&mut text).await.unwrap();
        process.shutdown(Duration::from_secs(1)).await;
        assert!(text.contains("EXTRA=yes") && text.contains("PATH="));
        // Cargo sets plenty of variables for tests; none may leak through.
        assert!(!text.contains("CARGO"), "{text}");
    }
}
