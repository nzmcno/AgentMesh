//! Child processes: isolated process group, minimal environment, and a
//! shutdown that takes descendants along.

use anyhow::{Context, Result};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use crate::domain::now_ms;
use crate::redact::redact;

/// Largest single protocol line we accept.
pub const MAX_FRAME: usize = 8 * 1024 * 1024;
const STDERR_KEPT: usize = 8 * 1024;

/// Copied from our environment when set. Everything else, above all the bot
/// token, stays out of agent processes.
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
    /// Where to note that it runs.
    pub groups: Option<Groups>,
}

impl Spec {
    /// Something short that needs nothing of its own.
    pub fn plain(program: impl Into<PathBuf>, args: &[&str]) -> Self {
        let args = args.iter().map(ToString::to_string).collect();
        Self { program: program.into(), args, env_pass: vec![], env: vec![], groups: None }
    }

    fn command(&self, cwd: &Path) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.args).current_dir(cwd).process_group(0).kill_on_drop(true);
        clean_env(&mut command, &self.env_pass);
        command.envs(self.env.iter().map(|(k, v)| (k, v)));
        command
    }
}

/// A folder with one file for each process group that runs. If the service is
/// killed, its next start finds here what it left behind. (systemd ends all of
/// it by itself, but not everybody uses that.)
#[derive(Debug, Clone)]
pub struct Groups(PathBuf);

impl Groups {
    pub fn new(folder: PathBuf) -> Self {
        Self(folder)
    }

    fn file(&self, group: Pid) -> PathBuf {
        self.0.join(group.to_string())
    }

    fn note(&self, group: Pid) {
        let noted =
            std::fs::create_dir_all(&self.0).and_then(|()| std::fs::write(self.file(group), now_ms().to_string()));
        if let Err(e) = noted {
            tracing::warn!(error = %e, "cannot note a process group; it would not be ended after a crash");
        }
    }

    /// The group is empty. A file that stays behind does no harm: what it is
    /// about is checked before anything is ended.
    fn forget(&self, group: Pid) {
        let _ = std::fs::remove_file(self.file(group));
    }

    /// End what an earlier run of the service left behind, and return how many
    /// groups that were. Call it before anything is started.
    pub async fn end_leftovers(&self) -> Result<usize> {
        let mut noted = vec![];
        for entry in std::fs::read_dir(&self.0).into_iter().flatten().flatten() {
            let group = entry.file_name().to_str().and_then(|name| name.parse().ok()).filter(|group| *group > 1);
            let since = std::fs::read_to_string(entry.path()).ok().and_then(|text| text.trim().parse().ok());
            noted.extend(group.map(Pid::from_raw).zip(since));
        }
        if noted.is_empty() {
            return Ok(0);
        }
        let running = running().await?;
        let mut ended = 0;
        for (group, since) in noted {
            if is_ours(&running, group.as_raw(), since) {
                tracing::warn!(group = group.as_raw(), "ending programs that an earlier run left behind");
                end(group).await;
                ended += 1;
            }
            self.forget(group);
        }
        Ok(ended)
    }
}

/// One line of the process table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    pid: i32,
    group: i32,
    started_ms: i64,
}

async fn running() -> Result<Vec<Entry>> {
    let args = ["-A", "-o", "pid=", "-o", "pgid=", "-o", "etime="];
    let ended = run(&Spec::plain("ps", &args), Path::new("/"), Duration::from_secs(10), 16 * 1024 * 1024).await?;
    anyhow::ensure!(ended.code == Some(0), "ps did not work");
    let now = now_ms();
    Ok(String::from_utf8_lossy(&ended.output).lines().filter_map(|line| entry(line, now)).collect())
}

fn entry(line: &str, now: i64) -> Option<Entry> {
    let mut words = line.split_whitespace();
    let (pid, group) = (words.next()?.parse().ok()?, words.next()?.parse().ok()?);
    // [[days-]hours:]minutes:seconds
    let age = words.next()?;
    let (days, clock) = age.split_once('-').unwrap_or(("0", age));
    let seconds = clock.split(':').try_fold(0i64, |sum, part| Some(sum * 60 + part.parse::<i64>().ok()?))?;
    let age = days.parse::<i64>().ok()? * 86_400 + seconds;
    Some(Entry { pid, group, started_ms: now - age * 1_000 })
}

/// Whether the group with this id still is the one that was noted. Ids are used
/// again, so its times have to fit as well.
fn is_ours(running: &[Entry], group: i32, since: i64) -> bool {
    // `ps` knows only whole seconds.
    const SLACK: i64 = 3_000;
    // Started before the computer was: that group ended with the computer.
    if running.iter().any(|e| e.pid == 1 && since + SLACK < e.started_ms) {
        return false;
    }
    let mut members = running.iter().filter(|e| e.group == group).peekable();
    if members.peek().is_none() {
        return false;
    }
    match running.iter().find(|e| e.pid == group) {
        Some(leader) => (leader.started_ms - since).abs() <= SLACK,
        // An id is not given to another process as long as its group has members.
        None => members.all(|e| e.started_ms + SLACK >= since),
    }
}

/// End a whole group. One signal can miss a process that is being forked at
/// that moment, so it is repeated until the group is empty.
async fn end(group: Pid) {
    let mut tries = 0;
    while killpg(group, Signal::SIGKILL).is_ok() {
        tries += 1;
        if tries == 200 {
            tracing::warn!(group = group.as_raw(), "programs could not be ended");
            return;
        }
        sleep(Duration::from_millis(5)).await;
    }
}

pub struct Process {
    child: Child,
    group: Pid,
    groups: Option<Groups>,
    stderr: Arc<Mutex<VecDeque<u8>>>,
    stderr_reader: JoinHandle<()>,
    finished: bool,
}

/// Start `command` from the allowlist instead of our own environment. Use this
/// for every child process, not only for agents.
pub fn clean_env(command: &mut Command, extra: &[impl AsRef<OsStr>]) {
    command.env_clear();
    for name in ENV_ALLOWED.iter().map(OsStr::new).chain(extra.iter().map(AsRef::as_ref)) {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
}

pub fn spawn(spec: &Spec, cwd: &Path) -> Result<(Process, ChildStdin, ChildStdout)> {
    let mut command = spec.command(cwd);
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().with_context(|| format!("cannot start {}", spec.program.display()))?;
    let pid = child.id().context("the process ended before it could be used")?;
    let group = Pid::from_raw(i32::try_from(pid)?);
    let groups = spec.groups.clone();
    if let Some(groups) = &groups {
        groups.note(group);
    }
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
            push_tail(&mut tail, &chunk[..n], STDERR_KEPT);
        }
    });
    Ok((Process { child, group, groups, stderr, stderr_reader, finished: false }, stdin, stdout))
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
        end(self.group).await;
        if let Some(groups) = &self.groups {
            groups.forget(self.group);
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

/// How a command that only has to run ended.
#[derive(Debug)]
pub struct Ended {
    /// `None` if it was killed, also because of the time limit.
    pub code: Option<i32>,
    pub timed_out: bool,
    /// The last part of both outputs, as they were written.
    pub output: Vec<u8>,
}

/// Ends a whole process group, also if nobody waits for it any more.
struct Group(Option<Pid>);

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(group) = self.0.take() {
            let _ = killpg(group, Signal::SIGKILL);
        }
    }
}

/// Run one command to its end. Afterwards nothing it started is left, also if
/// the returned future is dropped.
pub async fn run(spec: &Spec, cwd: &Path, limit: Duration, keep: usize) -> Result<Ended> {
    let (from, to) = std::io::pipe()?;
    let mut command = spec.command(cwd);
    command.stdin(Stdio::null()).stdout(to.try_clone()?).stderr(to);
    let mut child = command.spawn().with_context(|| format!("cannot start {}", spec.program.display()))?;
    // It still holds the writing end, and the output would never end.
    drop(command);
    let id = Pid::from_raw(i32::try_from(child.id().context("the process has no id")?)?);
    let group = Group(Some(id));
    if let Some(groups) = &spec.groups {
        groups.note(id);
    }
    let mut pipe = pipe::Receiver::from_owned_fd(from.into())?;
    let mut tail = VecDeque::new();
    let deadline = tokio::time::Instant::now() + limit;
    let mut status = None;
    let mut timed_out = false;
    let mut open = true;
    let mut chunk = vec![0u8; 16 * 1024];
    while status.is_none() && !timed_out {
        tokio::select! {
            read = pipe.read(&mut chunk), if open => match read {
                Ok(n @ 1..) => push_tail(&mut tail, &chunk[..n], keep),
                _ => open = false,
            },
            ended = child.wait() => status = Some(ended?),
            () = tokio::time::sleep_until(deadline) => timed_out = true,
        }
    }
    drop(group);
    let _ = child.wait().await;
    end(id).await;
    if let Some(groups) = &spec.groups {
        groups.forget(id);
    }
    // What is still in the pipe. A process that left the group may hold it open,
    // and write without end.
    let rest = async {
        while let Ok(n @ 1..) = pipe.read(&mut chunk).await {
            push_tail(&mut tail, &chunk[..n], keep);
        }
    };
    let _ = timeout(Duration::from_millis(500), rest).await;
    Ok(Ended { code: status.and_then(|s| s.code()), timed_out, output: tail.into() })
}

fn push_tail(tail: &mut VecDeque<u8>, bytes: &[u8], keep: usize) {
    tail.extend(bytes);
    let extra = tail.len().saturating_sub(keep);
    tail.drain(..extra);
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
            groups: None,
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

    async fn run_sh(script: &str, limit: Duration) -> Ended {
        run(&sh(script), Path::new("/"), limit, 100).await.unwrap()
    }

    #[tokio::test]
    async fn a_command_reports_its_code_and_its_last_output() {
        let ended = run_sh("echo one; echo two >&2; exit 3", Duration::from_secs(10)).await;
        assert_eq!((ended.code, ended.timed_out), (Some(3), false));
        assert_eq!(String::from_utf8(ended.output).unwrap(), "one\ntwo\n");
        let ended =
            run_sh("i=0; while [ $i -lt 500 ]; do echo line $i; i=$((i+1)); done", Duration::from_secs(10)).await;
        assert!(ended.output.len() == 100 && ended.output.ends_with(b"line 499\n"));
    }

    #[tokio::test]
    async fn a_command_is_stopped_at_its_limit_with_everything_it_started() {
        let started = Instant::now();
        let ended = run_sh("sleep 60 & echo $!; sleep 60", Duration::from_millis(300)).await;
        assert!(ended.timed_out && started.elapsed() < Duration::from_secs(5));
        let child: i32 = String::from_utf8(ended.output).unwrap().trim().parse().unwrap();
        for _ in 0..50 {
            if !alive(child) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{child} survived");
    }

    #[tokio::test]
    async fn a_command_that_leaves_something_chatty_behind_still_ends() {
        // It leaves the group before it starts to write without end.
        let script = "perl -MPOSIX -e 'fork and exit; setsid; $| = 1; $SIG{PIPE} = sub { exit }; while (1) { print \"x\\n\" }' & sleep 0.5";
        let started = Instant::now();
        assert_eq!(run_sh(script, Duration::from_secs(10)).await.code, Some(0));
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn a_new_start_ends_only_what_the_last_one_left_behind() {
        let dir = tempfile::tempdir().unwrap();
        let groups = Groups::new(dir.path().join("running"));
        let spec = Spec { groups: Some(groups.clone()), ..sh("sleep 60 & echo $!") };
        // The leader ends by itself, as agents do when their input is closed.
        let (mut process, _stdin, stdout) = spawn(&spec, Path::new("/")).unwrap();
        let line = BufReader::new(stdout).lines().next_line().await.unwrap().unwrap();
        let child: i32 = line.trim().parse().unwrap();
        process.exited().await;
        let file = groups.file(process.group);
        let since = std::fs::read_to_string(&file).unwrap();

        // Another group got this number in the meantime.
        std::fs::write(&file, (now_ms() + 3_600_000).to_string()).unwrap();
        assert_eq!(groups.end_leftovers().await.unwrap(), 0);
        assert!(alive(child) && !file.exists());

        std::fs::write(&file, since).unwrap();
        assert_eq!(groups.end_leftovers().await.unwrap(), 1);
        assert!(killpg(process.group, None).is_err() && !file.exists());
        assert_eq!(groups.end_leftovers().await.unwrap(), 0);

        let (process, stdin, _stdout) =
            spawn(&Spec { groups: Some(groups.clone()), ..sh("cat") }, Path::new("/")).unwrap();
        let file = groups.file(process.group);
        assert!(file.exists());
        drop(stdin);
        process.shutdown(Duration::from_secs(1)).await;
        assert!(!file.exists(), "what ended properly is forgotten");
    }

    #[test]
    fn ages_of_processes_are_understood() {
        let now = 1_000_000_000;
        for (age, seconds) in [("00:07", 7), ("12:34", 754), ("01:00:00", 3_600), ("2-03:04:05", 183_845)] {
            let found = entry(&format!("  12  34 {age}"), now).unwrap();
            assert_eq!(found, Entry { pid: 12, group: 34, started_ms: now - seconds * 1_000 }, "{age}");
        }
        assert_eq!(entry("12 34 -", now), None);
        let boot = [Entry { pid: 1, group: 1, started_ms: now }, Entry { pid: 9, group: 8, started_ms: now }];
        assert!(is_ours(&boot, 8, now) && !is_ours(&boot, 8, now - 60_000), "that was before the computer started");
        assert!(!is_ours(&boot, 7, now));
    }
}
