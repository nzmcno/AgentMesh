//! Git worktrees of jobs, and the check that a path stays inside one.
//!
//! Every job has a folder of its own with up to three worktrees: `work`, on the
//! branch of the job, where one agent at a time writes, `view`, which shows one
//! exact commit to everybody who only reads, and `check`, where the checks run
//! on a commit and nothing else. The owner's checkout is never touched.
//!
//! What is in these folders comes from agents, and Git runs programs that a
//! repository names. So before Git works in a folder, [`is_ours`] looks whether
//! it still is the worktree we made, and a repository inside it is refused.

use anyhow::{Context, Result, bail, ensure};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::agents::process::clean_env;
use crate::domain::{JobId, clip};
use crate::redact::redact;

const GIT_LIMIT: Duration = Duration::from_secs(60);
/// Talking to a server takes longer.
const REMOTE_LIMIT: Duration = Duration::from_secs(300);
/// Output of one Git command that we keep in memory.
const MAX_OUTPUT: u64 = 64 * 1024 * 1024;

/// What programs of agents read when they start in a folder. It can make them
/// run something without asking: hooks, tool servers, plugins, scripts.
const AGENT_FILES: [&str; 8] =
    [".claude", ".codex", ".opencode", ".agents", ".gemini", ".mcp.json", "opencode.json", "opencode.jsonc"];

/// Where the files of a job are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folders {
    pub work: PathBuf,
    pub view: PathBuf,
    pub check: PathBuf,
    /// For a job without a project.
    pub scratch: PathBuf,
}

impl Folders {
    pub fn of(job_dir: &Path) -> Self {
        let [work, view, check, scratch] = ["work", "view", "check", "scratch"].map(|name| job_dir.join(name));
        Self { work, view, check, scratch }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub head: String,
    /// Against the starting commit of the job.
    pub stat: String,
    /// What the job has changed so far.
    pub files: Vec<String>,
}

/// What an interrupted writer left behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remains {
    pub head: String,
    /// Files that are not committed.
    pub files: Vec<String>,
}

/// The commit of the owner's own branch. Jobs of a project without a server
/// start from it.
pub async fn base_commit(project: &Path, base_branch: &str) -> Result<String> {
    check_top(project).await?;
    let name = format!("refs/heads/{base_branch}^{{commit}}");
    git(project, ["rev-parse", "--verify", &name]).await.with_context(|| format!("there is no branch {base_branch}"))
}

async fn check_top(project: &Path) -> Result<()> {
    let top = git(project, ["rev-parse", "--show-toplevel"]).await.context("not a Git repository")?;
    ensure!(
        Path::new(&top).canonicalize()? == project.canonicalize()?,
        "the project path must be the top folder of its Git repository"
    );
    Ok(())
}

/// The last job that left a branch in this repository, also one that was pushed
/// from another computer.
pub async fn last_job(project: &Path) -> Result<Option<JobId>> {
    let names = git(project, ["for-each-ref", "--format=%(refname)", "refs/heads/job", "refs/remotes"]).await?;
    let id = |name: &str| name.rsplit_once("/job/")?.1.parse::<JobId>().ok();
    Ok(names.lines().filter_map(id).max_by_key(|id| id.0))
}

/// Make the branch and the folder a job writes in. Can be repeated after a
/// crash, also if Git was killed halfway.
pub async fn create(project: &Path, path: &Path, branch: &str, base: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    remove_leftovers(project, path, branch, base).await?;
    let args = ["worktree", "add", "--quiet", "-b", branch].map(OsStr::new);
    git(project, args.into_iter().chain([path.as_os_str(), OsStr::new(base)])).await?;
    Ok(())
}

/// A crash while the branch and its folder were made can leave one without the
/// other, or a folder with half of the files. Nobody has worked there yet, so
/// it is made again. Anything else is left alone.
async fn remove_leftovers(project: &Path, path: &Path, branch: &str, base: &str) -> Result<()> {
    if path.join(".git").exists()
        && let Ok(found) = git(path, ["symbolic-ref", "--short", "HEAD"]).await
    {
        ensure!(found == branch, "{} already exists", path.display());
    }
    let full = format!("refs/heads/{branch}");
    let exists = git(project, ["rev-parse", "--quiet", "--verify", &full]).await.is_ok();
    if exists {
        let untouched = git(project, ["merge-base", "--is-ancestor", &full, base]).await.is_ok();
        ensure!(untouched, "the branch {branch} already exists and has commits");
    }
    forget(project, path).await?;
    if exists {
        git(project, ["branch", "--quiet", "-D", branch]).await?;
    }
    Ok(())
}

/// Remove a worktree of ours, whatever state it is in.
pub async fn forget(project: &Path, path: &Path) -> Result<()> {
    // A Git command that outlived us may still be writing into it for a moment.
    for attempt in 1.. {
        match tokio::fs::remove_dir_all(path).await {
            Err(e) if e.kind() == ErrorKind::NotFound => break,
            Err(e) if attempt == 20 => return Err(e).with_context(|| format!("cannot remove {}", path.display())),
            Err(e) if e.kind() == ErrorKind::PermissionDenied && attempt == 1 => unlock(path).await?,
            Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
            Ok(()) => {}
        }
    }
    // Twice, because a folder in the making is locked. Fails if Git did not get
    // as far as knowing the folder.
    let remove = ["worktree", "remove", "--force", "--force"].map(OsStr::new);
    let _ = git(project, remove.into_iter().chain([path.as_os_str()])).await;
    Ok(())
}

/// Whether `dir` still is a worktree that we made of `project`. Whoever can
/// write its `.git` file could otherwise point Git to settings of their own.
pub async fn is_ours(project: &Path, dir: &Path) -> bool {
    let file = dir.join(".git");
    if !std::fs::symlink_metadata(&file).is_ok_and(|found| found.is_file()) {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(&file) else { return false };
    let Ok(common) = git(project, ["rev-parse", "--git-common-dir"]).await else { return false };
    let Some(target) = text.strip_prefix("gitdir: ").map(|path| dir.join(path.trim_end())) else { return false };
    let (Ok(target), Ok(common)) = (target.canonicalize(), project.join(common).canonicalize()) else { return false };
    // What Git noted there leads back to this folder, or it belongs to another job.
    let back = std::fs::read_to_string(target.join("gitdir")).map(|path| target.join(path.trim_end()).canonicalize());
    let is_for_us = matches!((back, file.canonicalize()), (Ok(Ok(back)), Ok(file)) if back == file);
    target.parent() == Some(&common.join("worktrees")) && is_for_us
}

async fn ensure_ours(project: &Path, dir: &Path) -> Result<()> {
    ensure!(is_ours(project, dir).await, "{} is not the folder that was made for this job any more", dir.display());
    Ok(())
}

/// Show exactly `sha` in a folder for readers or checks, without anything else.
pub async fn show(project: &Path, dir: &Path, sha: &str) -> Result<()> {
    if is_ours(project, dir).await && restore(project, dir, sha).await.is_ok() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    forget(project, dir).await?;
    let args = ["worktree", "add", "--quiet", "--detach"].map(OsStr::new);
    git(project, args.into_iter().chain([dir.as_os_str(), OsStr::new(sha)])).await?;
    Ok(())
}

async fn restore(project: &Path, dir: &Path, sha: &str) -> Result<()> {
    release_lock(dir).await?;
    git(dir, ["checkout", "--quiet", "--detach", "--force", sha]).await?;
    clean(dir).await?;
    ensure!(changes(project, dir, sha).await?.is_empty(), "the folder still differs from {sha}");
    Ok(())
}

/// Remove everything that is not in Git: also what it ignores, which can change
/// how the files are built, and whole repositories.
async fn clean(dir: &Path) -> Result<()> {
    let args = ["clean", "-d", "-x", "--force", "--force", "--quiet"];
    if git(dir, args).await.is_err() {
        unlock(dir).await?;
        git(dir, args).await?;
    }
    Ok(())
}

/// Some tools make folders that nobody may write to, such as the module cache
/// of Go. What is in them could not be deleted.
async fn unlock(dir: &Path) -> Result<()> {
    fn open(dir: &Path) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let mut rights = dir.symlink_metadata()?.permissions();
        if rights.mode() & 0o700 != 0o700 {
            rights.set_mode(rights.mode() | 0o700);
            std::fs::set_permissions(dir, rights)?;
        }
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            // Not through links: they can lead to the files of the owner.
            if entry.file_type()?.is_dir() {
                open(&entry.path())?;
            }
        }
        Ok(())
    }
    let folder = dir.to_owned();
    let opened = tokio::task::spawn_blocking(move || open(&folder)).await?;
    opened.with_context(|| format!("cannot get access to all of {}", dir.display()))
}

/// What differs from `sha` in a worktree: files, and the commit itself if it is
/// another one. Ignored files do not count, such as build output.
pub async fn changes(project: &Path, dir: &Path, sha: &str) -> Result<Vec<String>> {
    if !is_ours(project, dir).await {
        return Ok(vec!["(its .git file)".into()]);
    }
    let head = git(dir, ["rev-parse", "HEAD"]).await?;
    let mut found = files(dir).await?;
    if head != sha {
        found.push(format!("(commit {head})"));
    }
    Ok(found)
}

async fn files(dir: &Path) -> Result<Vec<String>> {
    // Looking into a repository inside this one would run what it names.
    let args = ["status", "--porcelain", "-z", "--no-renames", "--ignore-submodules=all"];
    let status = git_bytes(dir, args, &[], GIT_LIMIT).await?;
    Ok(names(&status, |entry| entry.get(3..)))
}

/// The entries of a list that Git ends with zero bytes.
fn names(list: &[u8], name: impl Fn(&[u8]) -> Option<&[u8]>) -> Vec<String> {
    let entries = list.split(|b| *b == 0).filter(|entry| !entry.is_empty());
    entries.filter_map(name).map(|name| String::from_utf8_lossy(name).into_owned()).collect()
}

/// Look at the folder of a writer that did not end properly.
pub async fn remains(project: &Path, work: &Path) -> Result<Remains> {
    ensure_ours(project, work).await?;
    Ok(Remains { head: git(work, ["rev-parse", "HEAD"]).await?, files: files(work).await? })
}

/// Back to `sha` in a folder of ours, as if nobody had worked there since.
pub async fn discard(project: &Path, work: &Path, branch: &str, sha: &str) -> Result<()> {
    ensure_ours(project, work).await?;
    on_branch(work, branch).await?;
    release_lock(work).await?;
    git(work, ["reset", "--hard", "--quiet", sha]).await?;
    clean(work).await
}

/// Repositories inside the folder. Adding one would run the programs that its
/// settings name, and only a reference to it would be committed.
async fn repositories(work: &Path) -> Result<Vec<String>> {
    let untracked = git_bytes(work, ["ls-files", "-z", "--others", "--exclude-standard"], &[], GIT_LIMIT).await?;
    let mut found = names(&untracked, |entry| entry.strip_suffix(b"/"));
    let tracked = git_bytes(work, ["ls-files", "-z", "--stage"], &[], GIT_LIMIT).await?;
    // Mode, id and stage, then the name.
    let links = names(&tracked, |entry| {
        let at = entry.starts_with(b"160000 ").then(|| entry.iter().position(|b| *b == b'\t'))??;
        entry.get(at + 1..)
    });
    found.extend(links.into_iter().filter(|name| work.join(name).join(".git").symlink_metadata().is_ok()));
    Ok(found)
}

/// Files that the job would add or has changed and that can make the program of
/// an agent run something, also ones that Git ignores. The next agent would
/// start in a folder with them.
pub async fn agent_files(project: &Path, work: &Path, base: &str) -> Result<Vec<String>> {
    ensure_ours(project, work).await?;
    let mut found = vec![];
    let diff = ["diff", "--name-only", "-z", "--no-renames", "--no-ext-diff", "--ignore-submodules=all", base, "--"];
    let others = ["ls-files", "-z", "--others", "--exclude-standard"];
    let ignored = ["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--directory"];
    for args in [&diff[..], &others, &ignored] {
        found.extend(names(&git_bytes(work, args, &[], GIT_LIMIT).await?, |entry| entry.get(..)));
    }
    found.retain(|name| is_special(Path::new(name)) && work.join(name).symlink_metadata().is_ok());
    Ok(found)
}

/// Git that was killed leaves its lock behind, and then refuses to work in this
/// folder. Our own commands never hold it for longer than [`GIT_LIMIT`].
async fn release_lock(dir: &Path) -> Result<()> {
    let lock = dir.join(git(dir, ["rev-parse", "--git-path", "index.lock"]).await?);
    let since = Instant::now();
    loop {
        let Ok(found) = tokio::fs::metadata(&lock).await else { return Ok(()) };
        // Its time can lie in the future, if the clock was wrong.
        if found.modified()?.elapsed().is_ok_and(|age| age > GIT_LIMIT) || since.elapsed() > GIT_LIMIT {
            tracing::warn!(lock = %lock.display(), "removing the lock of a Git command that was killed");
            tokio::fs::remove_file(&lock).await?;
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn on_branch(work: &Path, branch: &str) -> Result<()> {
    let found = git(work, ["symbolic-ref", "--short", "HEAD"]).await?;
    ensure!(found == branch, "the worktree is on {found}, expected {branch}");
    Ok(())
}

/// Commit whatever the agent left in the worktree, on the branch of the job
/// only. The head may be unchanged.
pub async fn commit(
    project: &Path,
    work: &Path,
    branch: &str,
    base: &str,
    author: &str,
    subject: &str,
) -> Result<Commit> {
    ensure_ours(project, work).await?;
    on_branch(work, branch).await?;
    release_lock(work).await?;
    let inside = repositories(work).await?;
    ensure!(inside.is_empty(), "there is a Git repository of its own in {}", clip(&inside.join(", "), 300));
    git(work, ["add", "--all"]).await?;
    if !files(work).await?.is_empty() {
        let name = format!("user.name={author} (clawmesh)");
        let message = clip(subject.lines().next().unwrap_or("Work"), 72);
        let who = ["-c", &name, "-c", "user.email=clawmesh@localhost", "-c", "commit.gpgsign=false"];
        let args = ["commit", "--quiet", "--no-verify", "-m", &message];
        git(work, who.into_iter().chain(args)).await?;
    }
    let head = git(work, ["rev-parse", "HEAD"]).await?;
    git(work, ["merge-base", "--is-ancestor", base, &head]).await.context("the branch no longer contains its base")?;
    let stat = git(work, ["diff", "--stat", "--no-ext-diff", "--no-textconv", base, &head]).await?;
    let files = git(work, ["diff", "--name-only", "--no-ext-diff", base, &head]).await?;
    Ok(Commit { head, stat: clip(&stat, 1_500), files: files.lines().map(str::to_owned).collect() })
}

/// Files in which the job added something that looks like a credential, also if
/// a later commit took it out again: all of them are pushed. What cannot be
/// checked is named as well.
pub async fn credentials(project: &Path, base: &str, head: &str) -> Result<Vec<String>> {
    let range = format!("{base}..{head}");
    // `--text` also for files that the change itself declares to be binary.
    let diff = ["--patch", "--text", "--no-textconv", "--no-ext-diff", "--no-color", "--unified=0"];
    let args = [&["log", "--format=%B", "--diff-merges=first-parent"][..], &diff, &[&range]].concat();
    let diff = match git_bytes(project, args, &[], GIT_LIMIT).await {
        Ok(diff) => diff,
        Err(e) if e.is::<TooMuch>() => return Ok(vec!["(the change is too large to look through)".into()]),
        Err(e) => return Err(e),
    };
    let diff = String::from_utf8_lossy(&diff);
    let message = || "(a commit message)".to_owned();
    let (mut file, mut is_content, mut found) = (message(), false, vec![]);
    for line in diff.lines() {
        // Every line of the content begins with a sign, so it cannot look like
        // one of these.
        if line.starts_with("diff --git ") {
            is_content = false;
        } else if line.starts_with("@@ ") {
            is_content = true;
        } else if !line.starts_with(['+', '-', '\\']) {
            (file, is_content) = (message(), false);
        }
        if let Some(name) = line.strip_prefix("+++ ").filter(|_| !is_content) {
            file = name.strip_prefix("b/").unwrap_or(name).to_owned();
        } else if (line.starts_with('+') || !is_content) && redact(line) != line && !found.contains(&file) {
            found.push(file.clone());
        }
    }
    Ok(found)
}

/// The server a project is on.
#[derive(Debug, Clone)]
pub struct Server {
    /// The owner's checkout. The folders of jobs are written by agents.
    pub project: PathBuf,
    pub remote: String,
    pub host: String,
    /// The program `gh`, which can sign Git in as well.
    pub gh: PathBuf,
}

impl Server {
    /// Put one commit on the branch of the job. Never forces, and does nothing
    /// if it is there already.
    pub async fn push(&self, branch: &str, sha: &str) -> Result<()> {
        let target = format!("refs/heads/{branch}");
        let there = self.git(&["ls-remote", &self.remote, &target]).await?;
        if there.split_whitespace().next() == Some(sha) {
            return Ok(());
        }
        self.git(&["push", "--quiet", "--no-verify", &self.remote, &format!("{sha}:{target}")]).await?;
        Ok(())
    }

    /// Ask whether a push would be accepted, without one.
    pub async fn try_push(&self, sha: &str) -> Result<()> {
        let target = format!("{sha}:refs/heads/job/clawmesh-doctor");
        self.git(&["push", "--quiet", "--dry-run", "--no-verify", &self.remote, &target]).await?;
        Ok(())
    }

    /// The commit the branch has there now. It is noted under a name of ours:
    /// no branch of the owner moves, and neither does what Git remembers of the
    /// server.
    pub async fn newest(&self, branch: &str) -> Result<String> {
        check_top(&self.project).await?;
        let ours = format!("refs/clawmesh/{branch}");
        let spec = format!("+refs/heads/{branch}:{ours}");
        let quiet = ["fetch", "--quiet", "--no-tags", "--no-recurse-submodules", "--no-write-fetch-head"];
        let args = [&quiet[..], &["--no-auto-maintenance", "--refmap=", &self.remote, &spec]].concat();
        self.git(&args).await.with_context(|| format!("cannot get {branch} from {}", self.remote))?;
        git(&self.project, ["rev-parse", "--verify", &format!("{ours}^{{commit}}")]).await
    }

    async fn git(&self, args: &[&str]) -> Result<String> {
        let sign_in = self.sign_in();
        let args = [&["-c", &sign_in], args].concat();
        let out = git_bytes(&self.project, args, &REMOTE_ENV, REMOTE_LIMIT).await?;
        Ok(String::from_utf8_lossy(&out).trim_end().to_owned())
    }

    /// Lets Git ask `gh` if nothing else on this computer signs it in. A service
    /// has often nothing but the token that `gh` reads.
    fn sign_in(&self) -> String {
        let gh = self.gh.to_string_lossy().replace('\'', "'\\''");
        format!("credential.https://{}.helper=!'{gh}' auth git-credential", self.host)
    }
}

/// Where a remote is read from and pushed to. These can be different places.
pub async fn remote_urls(project: &Path, remote: &str) -> Result<Vec<String>> {
    let read = git(project, ["remote", "get-url", remote]).await;
    let push = git(project, ["remote", "get-url", "--push", "--all", remote]).await;
    let urls = [read, push].into_iter().collect::<Result<Vec<_>>>();
    let urls = urls.with_context(|| format!("there is no remote {remote}"))?;
    Ok(urls.iter().flat_map(|u| u.lines()).map(str::to_owned).collect())
}

/// What Git and `gh` need to sign in to a server. Agents never get these.
pub const REMOTE_ENV: [&str; 6] =
    ["GH_TOKEN", "GITHUB_TOKEN", "GH_HOST", "GH_CONFIG_DIR", "SSH_AUTH_SOCK", "GIT_SSH_COMMAND"];

async fn git<A: AsRef<OsStr>>(dir: &Path, args: impl IntoIterator<Item = A>) -> Result<String> {
    Ok(String::from_utf8_lossy(&git_bytes(dir, args, &[], GIT_LIMIT).await?).trim_end().to_owned())
}

/// A Git command that wrote more than [`MAX_OUTPUT`].
#[derive(Debug)]
struct TooMuch;

impl std::fmt::Display for TooMuch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("git: the answer is too long")
    }
}

impl std::error::Error for TooMuch {}

/// Repository hooks are code from the project, so they do not run here.
async fn git_bytes<A: AsRef<OsStr>>(
    dir: &Path,
    args: impl IntoIterator<Item = A>,
    env: &[&str],
    limit: Duration,
) -> Result<Vec<u8>> {
    let mut command = Command::new("git");
    // Filters configured in the repository run as part of Git.
    clean_env(&mut command, env);
    command
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false", "-c", "core.quotePath=false"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().context("cannot run git")?;
    let (out, err) = (child.stdout.take().context("no stdout")?, child.stderr.take().context("no stderr")?);
    let (mut text, mut trouble) = (vec![], vec![]);
    let work = async {
        let (mut out, mut err) = (out.take(MAX_OUTPUT + 1), err.take(MAX_OUTPUT));
        tokio::try_join!(out.read_to_end(&mut text), err.read_to_end(&mut trouble))?;
        // It would never end if nobody reads the rest.
        if text.len() as u64 > MAX_OUTPUT {
            child.start_kill()?;
        }
        child.wait().await
    };
    let status = tokio::time::timeout(limit, work)
        .await
        .with_context(|| format!("git took longer than {} seconds", limit.as_secs()))?
        .context("cannot run git")?;
    ensure!(text.len() as u64 <= MAX_OUTPUT, TooMuch);
    if !status.success() {
        bail!("git: {}", redact(&clip(String::from_utf8_lossy(&trouble).trim(), 400)));
    }
    Ok(text)
}

/// Git's own files, and those of agent programs.
fn is_special(path: &Path) -> bool {
    // Many disks ignore case, and some know more forms of a letter than two.
    let folded = |name: &str| name.to_uppercase().to_lowercase();
    path.components().any(|part| {
        let part = folded(&part.as_os_str().to_string_lossy());
        AGENT_FILES.iter().chain(&[".git"]).any(|name| *name == part)
    })
}

/// Whether `path` stays inside `root`, following symlinks.
pub fn contains(root: &Path, path: &Path) -> bool {
    place_in(root, path).is_some()
}

/// The same for writing. Git's own files and those of agent programs do not
/// count as inside: changing them can run code later.
pub fn may_change(root: &Path, path: &Path) -> bool {
    place_in(root, path).is_some_and(|names| !names.iter().any(|name| is_special(name)))
}

/// What `path` is called inside `root`: as it was written, and as it is on the
/// disk. `None` if it is not inside.
fn place_in(root: &Path, path: &Path) -> Option<[PathBuf; 2]> {
    // Without `.` parts, which would hide a symlink at the end from us.
    let path: PathBuf = root.join(path).components().collect();
    if path.components().any(|c| c == Component::ParentDir) {
        return None;
    }
    let real_root = root.canonicalize().ok()?;
    // The file may not exist yet, so resolve the closest folder that does. A
    // dangling symlink exists as a link but does not resolve: refuse it.
    let there = path.ancestors().find(|ancestor| ancestor.symlink_metadata().is_ok())?;
    let real = there.canonicalize().ok()?.join(path.strip_prefix(there).ok()?);
    let real = real.strip_prefix(&real_root).ok()?.to_owned();
    let written = path.strip_prefix(root).unwrap_or(&path).to_owned();
    // `~/x`, `$HOME/x` and `file:///x` are ordinary names for us, but the
    // program that asks may open another place.
    let first = written.components().next().map(|part| part.as_os_str().to_string_lossy().into_owned());
    if first.is_some_and(|name| name.starts_with(['~', '$']) || name.contains(':')) {
        return None;
    }
    Some([written, real])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containment_follows_symlinks_and_refuses_files_that_run_things() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(dir.path().join("secret"), "x").unwrap();
        std::os::unix::fs::symlink(dir.path(), root.join("up")).unwrap();
        std::os::unix::fs::symlink("/nonexistent/target", root.join("dangling")).unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::os::unix::fs::symlink(".git", root.join("alias")).unwrap();

        for good in ["src/new.rs", "src/deep/er/new.rs", "README.md"] {
            assert!(may_change(&root, Path::new(good)), "{good}");
            assert!(may_change(&root, &root.join(good)), "{good}");
        }
        std::os::unix::fs::symlink(".claude", root.join("notes")).unwrap();
        std::fs::create_dir(root.join(".claude")).unwrap();
        for special in [
            ".git/hooks/pre-commit",
            // The same file where the disk ignores case, as on macOS.
            ".GIT/config",
            "alias/config",
            "alias/hooks/new",
            ".claude/settings.json",
            "notes/settings.json",
            "deep/.mcp.json",
            "opencode.json",
            // The same names for a disk of macOS: the letter is an old form of s.
            "opencode.j\u{17f}on",
            ".agent\u{17f}/skills/x",
        ] {
            assert!(contains(&root, Path::new(special)), "{special} can be read");
            assert!(!may_change(&root, Path::new(special)), "{special}");
        }
        // The folder around the root does not matter.
        let inner = root.join(".claude/worktree");
        std::fs::create_dir(&inner).unwrap();
        assert!(may_change(&inner, Path::new("a.rs")));
        for bad in ["../secret", "up/secret", "up/new", "dangling", "dangling/.", "/etc/passwd", "src/../../x"] {
            assert!(!contains(&root, Path::new(bad)), "{bad}");
        }
        // Programs take these for another place, so they are no names in here.
        for place in ["~", "~/.ssh/id_rsa", "~root/x", "$HOME/.zshrc", "file:///etc/passwd", "local:/etc/passwd"] {
            assert!(!contains(&root, Path::new(place)), "{place}");
            assert!(!contains(&root, &root.join(place)), "{place}");
        }
        assert!(contains(&root, Path::new("src/notes~")) && contains(&root, Path::new("src/~x")));
    }

    proptest::proptest! {
        #[test]
        fn what_counts_as_inside_really_is(parts in proptest::collection::vec("a|up|alias|dangling|\\.\\.|\\.|\\.git|\\.Git|/|new", 1..6)) {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap().join("root");
            std::fs::create_dir_all(root.join("a")).unwrap();
            std::fs::create_dir(root.join(".git")).unwrap();
            std::os::unix::fs::symlink(dir.path(), root.join("up")).unwrap();
            std::os::unix::fs::symlink("nowhere", root.join("a/dangling")).unwrap();
            std::os::unix::fs::symlink("../.git", root.join("a/alias")).unwrap();
            let path: PathBuf = parts.iter().collect();
            if may_change(&root, &path) {
                // Create it as an agent would and see where it ends up.
                let target = root.join(&path).components().collect::<PathBuf>();
                std::fs::create_dir_all(&target).unwrap();
                let real = target.canonicalize().unwrap();
                proptest::prop_assert!(real.starts_with(&root) && !real.starts_with(root.join(".git")), "{}", path.display());
            }
        }
    }

    async fn repo(dir: &Path) -> PathBuf {
        let path = dir.join("repo");
        std::fs::create_dir(&path).unwrap();
        git(&path, ["init", "--quiet", "-b", "main"]).await.unwrap();
        std::fs::write(path.join("a.txt"), "one\n").unwrap();
        git(&path, ["add", "."]).await.unwrap();
        git(&path, ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "--quiet", "-m", "first"]).await.unwrap();
        path.canonicalize().unwrap()
    }

    struct Repo {
        _dir: tempfile::TempDir,
        project: PathBuf,
        folders: Folders,
        base: String,
    }

    async fn job() -> Repo {
        let dir = tempfile::tempdir().unwrap();
        let project = repo(dir.path()).await;
        let folders = Folders::of(&dir.path().canonicalize().unwrap().join("J-1"));
        let base = base_commit(&project, "main").await.unwrap();
        create(&project, &folders.work, "job/J-1", &base).await.unwrap();
        Repo { _dir: dir, project, folders, base }
    }

    #[tokio::test]
    async fn changes_land_on_the_branch_of_the_job_only() {
        let r = job().await;
        std::fs::write(r.project.join("mine.txt"), "owner's draft").unwrap();
        let again = create(&r.project, &r.folders.work, "job/J-1", &r.base).await;
        assert!(again.is_ok(), "can be repeated after a crash: {again:?}");
        assert!(create(&r.project, &r.folders.work, "job/J-2", &r.base).await.is_err(), "the folder is taken");

        let save =
            async |subject| commit(&r.project, &r.folders.work, "job/J-1", &r.base, "Codex", subject).await.unwrap();
        assert_eq!(save("nothing").await.head, r.base);
        std::fs::write(r.folders.work.join("a.txt"), "two\n").unwrap();
        let done = save("Change a\nmore").await;
        assert!(done.head != r.base && done.stat.contains("a.txt"));
        let log = git(&r.folders.work, ["log", "-1", "--format=%an|%s"]).await.unwrap();
        assert_eq!(log, "Codex (clawmesh)|Change a");

        assert_eq!(std::fs::read_to_string(r.project.join("a.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(r.project.join("mine.txt")).unwrap(), "owner's draft");
        assert_eq!(git(&r.project, ["rev-parse", "HEAD"]).await.unwrap(), r.base);
        assert!(
            create(&r.project, &r.folders.work, "job/J-1", &r.base).await.is_err(),
            "commits are never thrown away"
        );
    }

    #[test]
    fn git_signs_in_through_gh_if_it_has_nothing_else() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let gh = dir.path().join("the owner's gh");
        std::fs::write(&gh, "#!/bin/sh\ncat >&2\necho username=x\necho \"password=$1 $2 $3\"\n").unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let server = Server { project: dir.path().into(), remote: "origin".into(), host: "github.com".into(), gh };
        let ask = |host: &str| {
            let mut command = std::process::Command::new("git");
            command.args(["-c", &server.sign_in(), "credential", "fill"]).current_dir(dir.path());
            command.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
            command.env("GIT_TERMINAL_PROMPT", "0").env_remove("GIT_ASKPASS").env_remove("SSH_ASKPASS");
            command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
            let mut child = command.spawn().unwrap();
            child.stdin.take().unwrap().write_all(format!("protocol=https\nhost={host}\n\n").as_bytes()).unwrap();
            String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap()
        };
        assert!(ask("github.com").contains("password=auth git-credential get"));
        assert_eq!(ask("evil.example"), "", "only for its own server");
    }

    #[tokio::test]
    async fn readers_see_one_commit_and_traces_are_noticed() {
        let r = job().await;
        let view = &r.folders.view;
        show(&r.project, view, &r.base).await.unwrap();
        assert!(changes(&r.project, view, &r.base).await.unwrap().is_empty());
        std::fs::write(view.join("a.txt"), "changed").unwrap();
        std::fs::write(view.join("ölçü 1.txt"), "new").unwrap();
        assert_eq!(changes(&r.project, view, &r.base).await.unwrap(), ["a.txt", "ölçü 1.txt"]);

        std::fs::write(r.folders.work.join("a.txt"), "two\n").unwrap();
        let head = commit(&r.project, &r.folders.work, "job/J-1", &r.base, "Codex", "Two").await.unwrap().head;
        assert_eq!(changes(&r.project, view, &head).await.unwrap().len(), 3, "another commit counts as well");
        show(&r.project, view, &head).await.unwrap();
        assert_eq!(std::fs::read_to_string(view.join("a.txt")).unwrap(), "two\n");
        assert!(!view.join("ölçü 1.txt").exists());

        std::fs::remove_file(view.join(".git")).unwrap();
        show(&r.project, view, &r.base).await.unwrap();
        assert_eq!(std::fs::read_to_string(view.join("a.txt")).unwrap(), "one\n", "made again");
    }

    #[tokio::test]
    async fn a_folder_that_was_half_made_is_made_again() {
        let r = job().await;
        let work = &r.folders.work;
        let make = async || create(&r.project, work, "job/J-1", &r.base).await.unwrap();
        let whole = || std::fs::read_to_string(work.join("a.txt")).unwrap() == "one\n";

        std::fs::remove_file(work.join("a.txt")).unwrap();
        git(&r.project, ["worktree", "lock", work.to_str().unwrap()]).await.unwrap();
        make().await;
        assert!(whole(), "there were only some of the files");
        std::fs::remove_file(work.join(".git")).unwrap();
        make().await;
        assert!(whole(), "there was a folder that is no worktree");
        std::fs::remove_dir_all(work).unwrap();
        make().await;
        assert!(whole(), "there was only a branch");
    }

    #[tokio::test]
    async fn what_a_killed_writer_left_is_found_and_can_be_discarded() {
        let r = job().await;
        let work = &r.folders.work;
        assert!(remains(&r.project, work).await.unwrap().files.is_empty());
        std::fs::write(work.join("a.txt"), "half").unwrap();
        std::fs::write(work.join("b.txt"), "new").unwrap();
        let lock = git(work, ["rev-parse", "--git-path", "index.lock"]).await.unwrap();
        let file = std::fs::File::create(work.join(lock)).unwrap();
        file.set_modified(std::time::SystemTime::now() - 2 * GIT_LIMIT).unwrap();
        assert_eq!(remains(&r.project, work).await.unwrap().files, ["a.txt", "b.txt"]);
        assert!(discard(&r.project, work, "main", &r.base).await.is_err(), "only in the folder of the job");
        discard(&r.project, work, "job/J-1", &r.base).await.unwrap();
        assert_eq!(remains(&r.project, work).await.unwrap(), Remains { head: r.base.clone(), files: vec![] });
    }

    #[tokio::test]
    async fn added_credentials_are_pointed_out() {
        let r = job().await;
        let key = format!("key = {}{}\n", "ghp_", "a1b2".repeat(9));
        std::fs::write(r.folders.work.join("conf.ini"), key).unwrap();
        std::fs::write(r.folders.work.join("a.txt"), "harmless\n").unwrap();
        // This would keep the lines out of an ordinary diff.
        std::fs::write(r.folders.work.join(".gitattributes"), "* -diff\n").unwrap();
        let head = commit(&r.project, &r.folders.work, "job/J-1", &r.base, "Codex", "Add").await.unwrap().head;
        assert_eq!(credentials(&r.project, &r.base, &head).await.unwrap(), ["conf.ini"]);

        // Taken out again it still is in the history that is pushed.
        std::fs::write(r.folders.work.join("conf.ini"), "key =\n").unwrap();
        let second = commit(&r.project, &r.folders.work, "job/J-1", &r.base, "Codex", "Remove").await.unwrap().head;
        assert_eq!(credentials(&r.project, &r.base, &second).await.unwrap(), ["conf.ini"]);
        assert!(credentials(&r.project, &head, &second).await.unwrap().is_empty(), "only removed there");
    }

    #[tokio::test]
    async fn credentials_cannot_look_like_something_else() {
        let r = job().await;
        let key = format!("{}{}", "ghp_", "a1b2".repeat(9));
        // In a diff this line begins like the name of a file.
        std::fs::write(r.folders.work.join("a.txt"), format!("++ {key}\n")).unwrap();
        let first = commit(&r.project, &r.folders.work, "job/J-1", &r.base, "Codex", "x").await.unwrap().head;
        assert_eq!(credentials(&r.project, &r.base, &first).await.unwrap(), ["a.txt"]);
        let said = commit(&r.project, &r.folders.work, "job/J-1", &r.base, "Codex", "x").await.unwrap().head;
        assert_eq!(said, first);
        let who = ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "--quiet", "--allow-empty", "-m", &key];
        git(&r.folders.work, who).await.unwrap();
        let second = git(&r.folders.work, ["rev-parse", "HEAD"]).await.unwrap();
        assert_eq!(credentials(&r.project, &first, &second).await.unwrap(), ["(a commit message)"]);
    }

    #[tokio::test]
    async fn a_push_is_repeatable_and_never_forced() {
        let r = job().await;
        let server = r.project.with_file_name("server.git");
        git(&r.project, ["init", "--quiet", "--bare", server.to_str().unwrap()]).await.unwrap();
        git(&r.project, ["remote", "add", "origin", server.to_str().unwrap()]).await.unwrap();
        let on_server = async || git(&server, ["rev-parse", "refs/heads/job/J-1"]).await.unwrap();
        std::fs::write(r.folders.work.join("a.txt"), "two\n").unwrap();
        let head = commit(&r.project, &r.folders.work, "job/J-1", &r.base, "Codex", "Two").await.unwrap().head;
        let (project, gh) = (r.project.clone(), "/bin/false".into());
        let origin = Server { project, remote: "origin".into(), host: "github.com".into(), gh };
        origin.try_push(&head).await.unwrap();
        assert!(git(&server, ["rev-parse", "--verify", "refs/heads/job/J-1"]).await.is_err(), "only a question");
        for _ in 0..2 {
            origin.push("job/J-1", &head).await.unwrap();
        }
        assert_eq!(on_server().await, head);
        assert!(origin.push("job/J-1", &r.base).await.is_err(), "going back needs force");
        assert_eq!(on_server().await, head);
    }

    #[tokio::test]
    async fn only_the_top_of_a_repository_is_a_project() {
        let dir = tempfile::tempdir().unwrap();
        assert!(base_commit(dir.path(), "main").await.is_err());
        let project = repo(dir.path()).await;
        std::fs::create_dir(project.join("sub")).unwrap();
        assert!(base_commit(&project.join("sub"), "main").await.is_err());
        assert!(base_commit(&project, "missing").await.unwrap_err().to_string().contains("missing"));
    }

    /// A repository of its own whose settings name a program, as an agent could
    /// make one. That program would write the file `ran`.
    async fn trap(dir: &Path, ran: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, ["init", "--quiet"]).await.unwrap();
        let program = format!("touch {}; cat", ran.display());
        git(dir, ["config", "filter.x.clean", &program]).await.unwrap();
        std::fs::write(dir.join(".gitattributes"), "* filter=x\n").unwrap();
        std::fs::write(dir.join("f"), "x\n").unwrap();
        let commit = ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "--quiet", "--allow-empty", "-m", "x"];
        git(dir, commit).await.unwrap();
    }

    #[tokio::test]
    async fn settings_that_an_agent_made_are_never_used() {
        let r = job().await;
        let work = &r.folders.work;
        let ran = r.project.with_file_name("ran");
        trap(&work.join("sub"), &ran).await;
        let save = async || commit(&r.project, work, "job/J-1", &r.base, "Codex", "x").await;
        assert!(save().await.unwrap_err().to_string().contains("repository of its own in sub"));
        assert_eq!(remains(&r.project, work).await.unwrap().files, ["sub/"]);
        // Already a part of the index, because the agent has added it.
        git(
            work,
            [
                "-c",
                "advice.addEmbeddedRepo=false",
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{},sub", r.base),
            ],
        )
        .await
        .unwrap();
        assert!(save().await.unwrap_err().to_string().contains("repository of its own in sub"));
        remains(&r.project, work).await.unwrap();
        discard(&r.project, work, "job/J-1", &r.base).await.unwrap();
        assert!(!work.join("sub").exists() && !ran.exists());

        // Its own `.git` points to another place.
        let other = r.project.with_file_name("other");
        trap(&other, &ran).await;
        std::fs::write(work.join(".git"), format!("gitdir: {}\n", other.join(".git").display())).unwrap();
        assert!(save().await.unwrap_err().to_string().contains("not the folder that was made"));
        assert!(remains(&r.project, work).await.is_err());
        let view = &r.folders.view;
        show(&r.project, view, &r.base).await.unwrap();
        std::fs::copy(work.join(".git"), view.join(".git")).unwrap();
        assert_eq!(changes(&r.project, view, &r.base).await.unwrap(), ["(its .git file)"]);
        show(&r.project, view, &r.base).await.unwrap();
        assert!(changes(&r.project, view, &r.base).await.unwrap().is_empty() && !ran.exists());
        git(&other, ["add", "--all"]).await.unwrap();
        assert!(ran.exists(), "it is a real trap");
    }

    #[tokio::test]
    async fn files_for_the_programs_of_agents_are_found() {
        let r = job().await;
        let work = &r.folders.work;
        let found = async || agent_files(&r.project, work, &r.base).await.unwrap();
        std::fs::write(work.join("a.txt"), "two\n").unwrap();
        std::fs::write(work.join("CLAUDE.md"), "Only words.\n").unwrap();
        assert!(found().await.is_empty());
        std::fs::create_dir_all(work.join(".claude")).unwrap();
        std::fs::write(work.join(".claude/settings.json"), "{}").unwrap();
        std::fs::write(work.join(".mcp.json"), "{}").unwrap();
        assert_eq!(found().await, [".claude/settings.json", ".mcp.json"]);
        // Hidden from Git, or committed already.
        std::fs::write(work.join(".gitignore"), ".claude\n").unwrap();
        assert_eq!(found().await, [".mcp.json", ".claude/"]);
        commit(&r.project, work, "job/J-1", &r.base, "Codex", "x").await.unwrap();
        assert_eq!(found().await, [".mcp.json", ".claude/"]);
    }

    #[tokio::test]
    async fn a_folder_that_nobody_may_write_to_does_not_stop_the_next_step() {
        use std::os::unix::fs::PermissionsExt;
        let r = job().await;
        std::fs::write(r.folders.work.join(".gitignore"), "cache\n").unwrap();
        let head = commit(&r.project, &r.folders.work, "job/J-1", &r.base, "Codex", "x").await.unwrap().head;
        // As the module cache of Go does it.
        let lock = |folder: &Path| {
            let cache = folder.join("cache/deep");
            std::fs::create_dir_all(&cache).unwrap();
            std::fs::write(cache.join("f"), "x").unwrap();
            for dir in [&cache, &folder.join("cache")] {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            }
        };
        let check = &r.folders.check;
        show(&r.project, check, &head).await.unwrap();
        lock(check);
        show(&r.project, check, &head).await.unwrap();
        assert!(!check.join("cache").exists());
        lock(check);
        forget(&r.project, check).await.unwrap();
        assert!(!check.exists());
        lock(&r.folders.work);
        discard(&r.project, &r.folders.work, "job/J-1", &head).await.unwrap();
        assert!(!r.folders.work.join("cache").exists());
    }

    #[tokio::test]
    async fn the_folder_of_another_job_is_not_ours() {
        let r = job().await;
        let (work, check) = (&r.folders.work, &r.folders.check);
        show(&r.project, check, &r.base).await.unwrap();
        assert!(is_ours(&r.project, work).await && is_ours(&r.project, check).await);
        std::fs::copy(work.join(".git"), check.join(".git")).unwrap();
        assert!(!is_ours(&r.project, check).await);
        show(&r.project, check, &r.base).await.unwrap();
        assert_eq!(
            git(work, ["symbolic-ref", "--short", "HEAD"]).await.unwrap(),
            "job/J-1",
            "it was taken off its branch"
        );
    }

    #[tokio::test]
    async fn a_shown_commit_has_no_ignored_files_either() {
        let r = job().await;
        let check = &r.folders.check;
        show(&r.project, check, &r.base).await.unwrap();
        std::fs::create_dir(check.join(".cargo")).unwrap();
        std::fs::write(check.join(".cargo/config.toml"), "x").unwrap();
        std::fs::write(check.join(".cargo/.gitignore"), "*\n").unwrap();
        assert!(changes(&r.project, check, &r.base).await.unwrap().is_empty(), "Git does not see them");
        show(&r.project, check, &r.base).await.unwrap();
        assert!(!check.join(".cargo").exists());
    }
}
