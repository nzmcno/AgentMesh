//! Git worktrees for changes, and the check that a path stays inside one.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

use crate::model::clip;
use crate::runtime::process::clean_env;

const GIT_LIMIT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: String,
    pub base: String,
    /// The owner's checkout had uncommitted changes, which are not in here.
    pub owner_had_changes: bool,
}

#[derive(Debug, Clone)]
pub struct Commit {
    /// `None` if nothing differs from the starting commit.
    pub head: Option<String>,
    pub stat: String,
}

/// Git work that takes too long for a database transaction.
#[derive(Debug, Clone)]
pub enum Job {
    /// A branch with its own folder under `parent`. Without `base` it starts at
    /// the project's current commit.
    Create {
        project: PathBuf,
        parent: PathBuf,
        branch: String,
        base: Option<String>,
    },
    Commit {
        tree: Worktree,
        author: String,
        subject: String,
    },
    /// Bring a finished part into the shared branch.
    Merge {
        shared: Worktree,
        part: Worktree,
        author: String,
        subject: String,
    },
}

#[derive(Debug, Clone)]
pub enum Done {
    Created(Worktree),
    Committed(Commit),
    Merged,
    /// The shared branch is unchanged. Its state was merged into the part
    /// instead, where these files now have conflict markers.
    Conflict(Vec<String>),
}

impl Job {
    /// Every job can be repeated after a crash, also if Git was killed halfway.
    pub async fn run(self) -> Result<Done> {
        match self {
            Job::Create { project, parent, branch, base } => {
                create(&project, &parent, &branch, base.as_deref()).await.map(Done::Created)
            }
            Job::Commit { tree, author, subject } => commit(&tree, &author, &subject).await.map(Done::Committed),
            Job::Merge { shared, part, author, subject } => merge(&shared, &part, &author, &subject).await,
        }
    }
}

/// The owner's own checkout is never touched.
async fn create(project: &Path, parent: &Path, branch: &str, base: Option<&str>) -> Result<Worktree> {
    let top = git(project, ["rev-parse", "--show-toplevel"]).await.context("not a Git repository")?;
    ensure!(
        Path::new(&top).canonicalize()? == project,
        "the project path must be the top folder of its Git repository"
    );
    let base = format!("{}^{{commit}}", base.unwrap_or("HEAD"));
    let base = git(project, ["rev-parse", "--verify", &base]).await.context("the repository has no commit yet")?;
    let status = git(project, ["status", "--porcelain"]).await?;
    tokio::fs::create_dir_all(parent).await?;
    let path = parent.join(branch.rsplit('/').next().unwrap_or(branch));
    remove_leftovers(project, &path, branch, &base).await?;
    let args = ["worktree", "add", "--quiet", "-b", branch].map(OsStr::new);
    git(project, args.into_iter().chain([path.as_os_str(), OsStr::new(&base)])).await?;
    Ok(Worktree { path: path.canonicalize()?, branch: branch.into(), base, owner_had_changes: !status.is_empty() })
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
    // A Git command that outlived us may still be writing into it for a moment.
    for attempt in 1.. {
        match tokio::fs::remove_dir_all(path).await {
            Err(e) if e.kind() == ErrorKind::NotFound => break,
            Err(e) if attempt == 20 => return Err(e).with_context(|| format!("cannot remove {}", path.display())),
            Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
            Ok(()) => {}
        }
    }
    // Twice, because a folder in the making is locked. Fails if Git did not get
    // as far as knowing the folder.
    let forget = ["worktree", "remove", "--force", "--force"].map(OsStr::new);
    let _ = git(project, forget.into_iter().chain([path.as_os_str()])).await;
    if exists {
        git(project, ["branch", "--quiet", "-D", branch]).await?;
    }
    Ok(())
}

/// Git that was killed leaves its lock behind, and then refuses to work in this
/// folder. Our own commands never hold it for longer than [`GIT_LIMIT`].
async fn release_lock(dir: &Path) -> Result<()> {
    let lock = dir.join(git(dir, ["rev-parse", "--git-path", "index.lock"]).await?);
    loop {
        let Ok(found) = tokio::fs::metadata(&lock).await else { return Ok(()) };
        if found.modified()?.elapsed().is_ok_and(|age| age > GIT_LIMIT) {
            tracing::warn!(lock = %lock.display(), "removing the lock of a Git command that was killed");
            tokio::fs::remove_file(&lock).await?;
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Back to the last commit. Ignored files stay, such as build output.
async fn reset(dir: &Path) -> Result<()> {
    release_lock(dir).await?;
    git(dir, ["reset", "--hard", "--quiet"]).await?;
    git(dir, ["clean", "-d", "--force", "--quiet"]).await?;
    Ok(())
}

/// Options that make a commit carry the agent's name and need no key.
fn signature(author: &str) -> [String; 6] {
    let name = format!("user.name={author} (agent-team)");
    ["-c", &name, "-c", "user.email=agent-team@localhost", "-c", "commit.gpgsign=false"].map(str::to_owned)
}

async fn is_merging(dir: &Path) -> bool {
    git(dir, ["rev-parse", "--quiet", "--verify", "MERGE_HEAD"]).await.is_ok()
}

async fn unmerged(dir: &Path) -> Result<Vec<PathBuf>> {
    // Without -z Git writes names with other than plain letters as \303\266.
    let files = git_bytes(dir, ["diff", "-z", "--name-only", "--diff-filter=U"]).await?;
    let names = files.split(|b| *b == 0).filter(|name| !name.is_empty());
    Ok(names.map(|name| PathBuf::from(OsStr::from_bytes(name))).collect())
}

async fn merge(shared: &Worktree, part: &Worktree, author: &str, subject: &str) -> Result<Done> {
    let into = |message: &str, branch: &str, extra: &'static str| {
        let args = ["merge", "--no-ff", "--no-verify", extra, "-m", message, branch].map(str::to_owned);
        signature(author).into_iter().chain(args).collect::<Vec<_>>()
    };
    let branch = format!("refs/heads/{}", part.branch);
    if !part.path.exists() && git(&shared.path, ["rev-parse", "--quiet", "--verify", &branch]).await.is_err() {
        return Ok(Done::Merged); // both only go away after a merge
    }
    // Both are committed, so what else is there comes from a merge that was
    // killed halfway.
    reset(&shared.path).await?;
    let failed = match git(&shared.path, into(&clip(subject, 72), &part.branch, "--commit")).await {
        Ok(_) => {
            // Everything in it is on the shared branch now. Build output, which
            // can be large, goes with it.
            let folder = [OsStr::new("worktree"), OsStr::new("remove"), OsStr::new("--force"), part.path.as_os_str()];
            let gone = git(&shared.path, folder).await;
            let gone = match gone {
                Ok(_) => git(&shared.path, ["branch", "--delete", "--quiet", &part.branch]).await,
                failed => failed,
            };
            if let Err(e) = gone {
                tracing::warn!(branch = %part.branch, error = format!("{e:#}"), "cannot remove a merged worktree");
            }
            return Ok(Done::Merged);
        }
        Err(e) => e,
    };
    let conflicts = unmerged(&shared.path).await?;
    reset(&shared.path).await?;
    if conflicts.is_empty() {
        return Err(failed);
    }
    // It stops at the same conflicts here, where its author can solve them.
    reset(&part.path).await?;
    let stopped = git(&part.path, into("Take in the other parts", &shared.branch, "--no-commit")).await;
    let conflicts = unmerged(&part.path).await?;
    if conflicts.is_empty() {
        return Err(stopped.err().unwrap_or(failed));
    }
    Ok(Done::Conflict(conflicts.iter().map(|f| f.display().to_string()).collect()))
}

/// Commit whatever the agent left in the worktree, on its own branch only.
async fn commit(tree: &Worktree, author: &str, subject: &str) -> Result<Commit> {
    let branch = git(&tree.path, ["symbolic-ref", "--short", "HEAD"]).await?;
    ensure!(branch == tree.branch, "the worktree is on {branch}, expected {}", tree.branch);
    release_lock(&tree.path).await?;
    let merging = is_merging(&tree.path).await;
    let conflicts = if merging { unmerged(&tree.path).await? } else { vec![] };
    for file in conflicts {
        let path = tree.path.join(&file);
        let text = match tokio::fs::read(&path).await {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => continue, // solved by deleting it
            Err(_) if path.is_dir() => continue,                   // a submodule
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", file.display())),
        };
        let marked = text.split(|b| *b == b'\n').any(|l| l.starts_with(b"<<<<<<< ") || l.starts_with(b">>>>>>> "));
        ensure!(!marked, "{} still has conflict markers", file.display());
    }
    git(&tree.path, ["add", "--all"]).await?;
    if merging || !git(&tree.path, ["status", "--porcelain"]).await?.is_empty() {
        let message = format!("{}\n\nWritten by {author}, not reviewed by a person.", clip(subject, 72));
        let args = ["commit", "--quiet", "--no-verify", "-m", &message].map(str::to_owned);
        git(&tree.path, signature(author).into_iter().chain(args)).await?;
    }
    let head = git(&tree.path, ["rev-parse", "HEAD"]).await?;
    let stat = git(&tree.path, ["diff", "--stat", "--no-ext-diff", &tree.base, "HEAD"]).await?;
    Ok(Commit { head: (head != tree.base).then_some(head), stat: clip(&stat, 1500) })
}

async fn git<A: AsRef<OsStr>>(dir: &Path, args: impl IntoIterator<Item = A>) -> Result<String> {
    Ok(String::from_utf8_lossy(&git_bytes(dir, args).await?).trim_end().to_owned())
}

/// Repository hooks are code from the project, so they do not run here.
async fn git_bytes<A: AsRef<OsStr>>(dir: &Path, args: impl IntoIterator<Item = A>) -> Result<Vec<u8>> {
    let mut command = Command::new("git");
    // Filters configured in the repository run as part of Git.
    clean_env(&mut command, &[]);
    command
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false", "-c", "core.quotePath=false"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(GIT_LIMIT, command.output())
        .await
        .context("git took longer than a minute")?
        .context("cannot run git")?;
    if !out.status.success() {
        bail!("git: {}", clip(String::from_utf8_lossy(&out.stderr).trim(), 400));
    }
    Ok(out.stdout)
}

/// Whether writing to `path` stays inside `root`, following symlinks. Git's own
/// files do not count as inside: changing them can run code later.
pub fn contains(root: &Path, path: &Path) -> bool {
    // Without `.` parts, which would hide a symlink at the end from us.
    let path: PathBuf = root.join(path).components().collect();
    // Many disks ignore case.
    let git_file = |p: &Path| p.components().any(|c| c.as_os_str().eq_ignore_ascii_case(".git"));
    if git_file(&path) || path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    let Ok(root) = root.canonicalize() else { return false };
    // The file may not exist yet, so resolve the closest folder that does. A
    // dangling symlink exists as a link but does not resolve: refuse it.
    for ancestor in path.ancestors() {
        if ancestor.symlink_metadata().is_ok() {
            return ancestor.canonicalize().is_ok_and(|real| real.starts_with(&root) && !git_file(&real));
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containment_follows_symlinks_and_refuses_git_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(dir.path().join("secret"), "x").unwrap();
        std::os::unix::fs::symlink(dir.path(), root.join("up")).unwrap();
        std::os::unix::fs::symlink("/nonexistent/target", root.join("dangling")).unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::os::unix::fs::symlink(".git", root.join("alias")).unwrap();

        for good in ["src/new.rs", "src/deep/er/new.rs", "README.md"] {
            assert!(contains(&root, Path::new(good)), "{good}");
            assert!(contains(&root, &root.join(good)), "{good}");
        }
        for bad in [
            "../secret",
            "up/secret",
            "up/new",
            "dangling",
            "dangling/.",
            "/etc/passwd",
            "src/../../x",
            ".git/hooks/pre-commit",
            // The same file where the disk ignores case, as on macOS.
            ".GIT/config",
            "alias/config",
            "alias/hooks/new",
        ] {
            assert!(!contains(&root, Path::new(bad)), "{bad}");
        }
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
            if contains(&root, &path) {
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

    #[tokio::test]
    async fn changes_land_on_a_separate_branch_only() {
        let dir = tempfile::tempdir().unwrap();
        let project = repo(dir.path()).await;
        std::fs::write(project.join("mine.txt"), "owner's draft").unwrap();

        let state = dir.path().join("state");
        let tree = create(&project, &state, "team/1", None).await.unwrap();
        let again = create(&project, &state, "team/1", None).await.unwrap();
        assert_eq!((&again.path, &again.base), (&tree.path, &tree.base), "can be repeated after a crash");
        assert!(create(&project, &state, "other/1", None).await.is_err(), "the folder is taken");
        assert!(tree.owner_had_changes);
        assert!(!tree.path.join("mine.txt").exists());

        let nothing = commit(&tree, "codex", "noop").await.unwrap();
        assert!(nothing.head.is_none());

        std::fs::write(tree.path.join("a.txt"), "two\n").unwrap();
        let done = commit(&tree, "codex", "Change a").await.unwrap();
        assert!(done.head.is_some() && done.stat.contains("a.txt"));

        assert_eq!(std::fs::read_to_string(project.join("a.txt")).unwrap(), "one\n");
        assert_eq!(std::fs::read_to_string(project.join("mine.txt")).unwrap(), "owner's draft");
        assert_eq!(git(&project, ["rev-parse", "HEAD"]).await.unwrap(), tree.base);
    }

    #[tokio::test]
    async fn a_folder_that_was_half_made_is_made_again() {
        let dir = tempfile::tempdir().unwrap();
        let project = repo(dir.path()).await;
        let state = dir.path().join("state");
        let make = async |name: &str| create(&project, &state, name, None).await;
        let whole = |tree: &Worktree| std::fs::read_to_string(tree.path.join("a.txt")).unwrap() == "one\n";

        git(&project, ["branch", "team/1"]).await.unwrap();
        let tree = make("team/1").await.unwrap();
        assert!(whole(&tree), "there was only a branch");

        std::fs::remove_file(tree.path.join("a.txt")).unwrap();
        git(&project, ["worktree", "lock", tree.path.to_str().unwrap()]).await.unwrap();
        assert!(whole(&make("team/1").await.unwrap()), "there were only some of the files");

        std::fs::remove_file(tree.path.join(".git")).unwrap();
        assert!(whole(&make("team/1").await.unwrap()), "there was a folder that is no worktree");

        std::fs::create_dir_all(state.join("2")).unwrap();
        assert!(whole(&make("team/2").await.unwrap()), "there was an empty folder");

        std::fs::write(tree.path.join("a.txt"), "two\n").unwrap();
        commit(&tree, "codex", "Work").await.unwrap();
        assert!(make("team/1").await.is_err(), "commits are never thrown away");
        assert_eq!(std::fs::read_to_string(tree.path.join("a.txt")).unwrap(), "two\n");
    }

    #[tokio::test]
    async fn a_merge_that_was_killed_is_started_again() {
        let dir = tempfile::tempdir().unwrap();
        let project = repo(dir.path()).await;
        let state = dir.path().join("state");
        let shared = create(&project, &state, "team/1", None).await.unwrap();
        let part = create(&project, &state, "team/1-1", Some("team/1")).await.unwrap();
        std::fs::write(part.path.join("a.txt"), "two\n").unwrap();
        std::fs::write(part.path.join("b.txt"), "new\n").unwrap();
        commit(&part, "codex", "One").await.unwrap();

        // Some files were written, and nobody removed the lock.
        std::fs::write(shared.path.join("a.txt"), "tw").unwrap();
        std::fs::write(shared.path.join("b.txt"), "").unwrap();
        let lock = git(&shared.path, ["rev-parse", "--git-path", "index.lock"]).await.unwrap();
        let file = std::fs::File::create(shared.path.join(lock)).unwrap();
        file.set_modified(std::time::SystemTime::now() - 2 * GIT_LIMIT).unwrap();

        assert!(matches!(merge(&shared, &part, "codex", "One").await.unwrap(), Done::Merged));
        assert_eq!(std::fs::read_to_string(shared.path.join("b.txt")).unwrap(), "new\n");
        assert!(git(&shared.path, ["status", "--porcelain"]).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_folder_without_git_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        assert!(create(&path, &path.join("state"), "team/x", None).await.is_err());
    }

    #[tokio::test]
    async fn parts_are_merged_and_conflicts_go_back_to_their_author() {
        let dir = tempfile::tempdir().unwrap();
        let project = repo(dir.path()).await;
        let state = dir.path().join("state");
        let shared = create(&project, &state, "team/1", None).await.unwrap();
        let part = async |id: &str| create(&project, &state, &format!("team/1-{id}"), Some("team/1")).await.unwrap();
        let (one, two) = (part("1").await, part("2").await);
        let write = |tree: &Worktree, name: &str, text: &str| std::fs::write(tree.path.join(name), text).unwrap();
        let read = |tree: &Worktree, name: &str| std::fs::read_to_string(tree.path.join(name)).unwrap();

        write(&one, "a.txt", "from one\n");
        write(&two, "a.txt", "from two\n");
        write(&one, "ölçü 1.txt", "from one\n");
        write(&two, "ölçü 1.txt", "from two\n");
        write(&two, "b.txt", "new\n");
        commit(&one, "codex", "One").await.unwrap();
        commit(&two, "claude", "Two").await.unwrap();

        assert!(matches!(merge(&shared, &one, "codex", "One").await.unwrap(), Done::Merged));
        assert_eq!(read(&shared, "a.txt"), "from one\n");
        assert!(!one.path.exists(), "a merged folder is removed");
        assert!(git(&project, ["rev-parse", "--verify", "team/1-1"]).await.is_err(), "and its branch");
        let again = merge(&shared, &one, "codex", "One").await.unwrap();
        assert!(matches!(again, Done::Merged), "can be repeated after a crash");

        let Done::Conflict(files) = merge(&shared, &two, "claude", "Two").await.unwrap() else { panic!() };
        assert_eq!(files, ["a.txt", "ölçü 1.txt"]);
        // Repeated after a crash, it finds the same conflicts.
        let Done::Conflict(again) = merge(&shared, &two, "claude", "Two").await.unwrap() else { panic!() };
        assert_eq!(again, files);
        assert_eq!(read(&shared, "a.txt"), "from one\n", "the shared branch stays as it was");
        assert!(!shared.path.join("b.txt").exists());
        assert!(read(&two, "a.txt").contains("<<<<<<< "));

        let error = commit(&two, "claude", "Merge").await.unwrap_err();
        assert!(format!("{error:#}").contains("a.txt still has conflict markers"));
        write(&two, "a.txt", "from both\n");
        let error = commit(&two, "claude", "Merge").await.unwrap_err();
        assert!(format!("{error:#}").contains("ölçü 1.txt still has conflict markers"));
        std::fs::remove_file(two.path.join("ölçü 1.txt")).unwrap();
        commit(&two, "claude", "Merge").await.unwrap();
        assert!(matches!(merge(&shared, &two, "claude", "Two").await.unwrap(), Done::Merged));
        assert_eq!((read(&shared, "a.txt").as_str(), read(&shared, "b.txt").as_str()), ("from both\n", "new\n"));

        let whole = commit(&shared, "codex", "Check").await.unwrap();
        assert!(whole.stat.contains("a.txt") && whole.stat.contains("b.txt"), "{}", whole.stat);
        assert_eq!(std::fs::read_to_string(project.join("a.txt")).unwrap(), "one\n", "the owner's files are untouched");
        assert_eq!(git(&project, ["rev-parse", "HEAD"]).await.unwrap(), shared.base);
    }
}
