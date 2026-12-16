//! Git worktrees for changes, and the check that a path stays inside one.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

use crate::model::{clip, short};
use crate::runtime::process::clean_env;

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

/// A new branch and worktree at the project's current commit. The owner's own
/// checkout is never touched.
pub async fn create(project: &Path, state_dir: &Path, name: &str, root_id: &str) -> Result<Worktree> {
    let top = git(project, ["rev-parse", "--show-toplevel"]).await.context("not a Git repository")?;
    ensure!(
        Path::new(&top).canonicalize()? == project,
        "the project path must be the top folder of its Git repository"
    );
    let base = git(project, ["rev-parse", "--verify", "HEAD"]).await.context("the repository has no commit yet")?;
    let status = git(project, ["status", "--porcelain"]).await?;
    let branch = format!("team/{}", short(root_id));
    let parent = state_dir.join("worktrees").join(name);
    tokio::fs::create_dir_all(&parent).await?;
    let path = parent.join(short(root_id));
    ensure!(!path.exists(), "{} already exists", path.display());
    let args = ["worktree", "add", "--quiet", "-b", &branch].map(OsStr::new);
    git(project, args.into_iter().chain([path.as_os_str(), OsStr::new(&base)])).await?;
    Ok(Worktree { path: path.canonicalize()?, branch, base, owner_had_changes: !status.is_empty() })
}

/// Commit whatever the agent left in the worktree, on its own branch only.
pub async fn commit(tree: &Worktree, author: &str, subject: &str) -> Result<Commit> {
    let branch = git(&tree.path, ["symbolic-ref", "--short", "HEAD"]).await?;
    ensure!(branch == tree.branch, "the worktree is on {branch}, expected {}", tree.branch);
    git(&tree.path, ["add", "--all"]).await?;
    if !git(&tree.path, ["status", "--porcelain"]).await?.is_empty() {
        let name = format!("user.name={author} (agent-team)");
        let message = format!("{}\n\nWritten by {author}, not reviewed by a person.", clip(subject, 72));
        let args = ["-c", &name, "-c", "user.email=agent-team@localhost", "-c", "commit.gpgsign=false"];
        git(&tree.path, args.into_iter().chain(["commit", "--quiet", "--no-verify", "-m", &message])).await?;
    }
    let head = git(&tree.path, ["rev-parse", "HEAD"]).await?;
    let stat = git(&tree.path, ["diff", "--stat", "--no-ext-diff", &tree.base, "HEAD"]).await?;
    Ok(Commit { head: (head != tree.base).then_some(head), stat: clip(&stat, 1500) })
}

/// Repository hooks are code from the project, so they do not run here.
async fn git<A: AsRef<OsStr>>(dir: &Path, args: impl IntoIterator<Item = A>) -> Result<String> {
    let mut command = Command::new("git");
    // Filters configured in the repository run as part of Git.
    clean_env(&mut command, &[]);
    command
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(60), command.output())
        .await
        .context("git took longer than a minute")?
        .context("cannot run git")?;
    if !out.status.success() {
        bail!("git: {}", clip(String::from_utf8_lossy(&out.stderr).trim(), 400));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_owned())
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

        let tree = create(&project, &dir.path().join("state"), "demo", "0123456789abcdef").await.unwrap();
        assert_eq!(tree.branch, "team/01234567");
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
    async fn a_folder_without_git_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        assert!(create(&path, &path.join("state"), "x", "0123456789").await.is_err());
    }
}
