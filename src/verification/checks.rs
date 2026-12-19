//! Runs the checks a project has configured, and nothing else.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::agents::process::{self, Groups, Spec};
use crate::config::{self, Project};
use crate::domain::{clip, now_ms, short};
use crate::redact::redact;
use crate::storage::records::CheckRun;
use crate::workspace;

/// Output kept in a file, and shown to people and agents.
const KEPT: usize = 1024 * 1024;
const TAIL: usize = 3_000;

/// Name of the check that looks for credentials. It only warns.
pub const CREDENTIALS: &str = "credentials";

/// Run every required check on `sha` in `folder`, which has to show exactly this
/// commit. Anything else that agents left there, such as settings of a build
/// tool that Git ignores, could let a check pass.
pub async fn run(
    project: &Project,
    folder: &Path,
    base: &str,
    sha: &str,
    out: &Path,
    groups: &Groups,
) -> Result<Vec<CheckRun>> {
    let before = workspace::changes(&project.path, folder, sha).await?;
    anyhow::ensure!(before.is_empty(), "the folder does not show {}: {}", short(sha), clip(&before.join(", "), 300));
    tokio::fs::create_dir_all(out).await?;
    let mut runs = vec![credentials(&project.path, base, sha).await?];
    for name in &project.required_checks {
        let run = one(project, name, folder, sha, out, groups).await?;
        let traces = workspace::changes(&project.path, folder, sha).await?;
        let run = if traces.is_empty() {
            run
        } else {
            workspace::show(&project.path, folder, sha).await?;
            let files = clip(&traces.join(", "), 500);
            CheckRun { result: "failed".into(), tail: format!("It changed files: {files}\n{}", run.tail), ..run }
        };
        runs.push(run);
    }
    Ok(runs)
}

/// The command a check runs as it is configured now, sandbox included. A run
/// of another command, from before the configuration changed, shows nothing
/// about what is asked now.
pub fn command(project: &Project, name: &str) -> Option<Vec<String>> {
    let check = project.commands.get(name)?;
    Some(project.check_sandbox.iter().chain(&check.argv).cloned().collect())
}

/// Whether a recorded run is of the command configured now.
pub fn is_current(project: &Project, run: &CheckRun) -> bool {
    command(project, &run.name).is_some_and(|argv| argv == run.argv)
}

/// Changed files that the required checks or CI run, or that define what a
/// common build tool does, so that a check could pass because of the change
/// itself. Other files a check reads, such as the tests themselves, cannot be
/// known here; reviewers and the auditor are told to look for them.
pub fn run_by_checks<'f>(project: &Project, files: &'f [String]) -> Vec<&'f str> {
    // A script can also be an argument, as in `bash ./scripts/test.sh`, or part
    // of a line for a shell, as in `sh -c "./a.sh && make"`.
    let tokens: Vec<&str> = project
        .required_checks
        .iter()
        .filter_map(|name| project.commands.get(name))
        .flat_map(|check| &check.argv)
        .flat_map(|part| part.split(|c: char| c.is_whitespace() || ";&|()\"'=<>`".contains(c)))
        .filter(|token| !token.is_empty())
        .collect();
    let named: Vec<String> = tokens.iter().filter(|t| !t.starts_with('/')).filter_map(|t| inside(t)).collect();
    let defined: Vec<&str> = tokens
        .iter()
        .flat_map(|token| match token.rsplit('/').next().unwrap_or(token) {
            "make" => &["Makefile", "makefile", "GNUmakefile"][..],
            "npm" | "npx" | "pnpm" | "yarn" | "bun" => &["package.json"][..],
            "cargo" => &[".cargo/config.toml", ".cargo/config"][..],
            "pytest" | "python" | "python3" | "tox" => &["conftest.py", "pytest.ini", "tox.ini"][..],
            _ => &[][..],
        })
        .copied()
        .collect();
    let is_run = |file: &str| {
        let conftest = file.rsplit('/').next() == Some("conftest.py") && defined.contains(&"conftest.py");
        file.starts_with(".github/") || named.iter().any(|n| n == file) || defined.contains(&file) || conftest
    };
    files.iter().map(String::as_str).filter(|f| is_run(f)).collect()
}

/// A path inside the repository as Git writes it, or None if it leaves it.
fn inside(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = vec![];
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

async fn one(project: &Project, name: &str, folder: &Path, sha: &str, out: &Path, groups: &Groups) -> Result<CheckRun> {
    let check = project.commands.get(name).with_context(|| format!("check {name} is not configured"))?;
    let argv = command(project, name).with_context(|| format!("check {name} is not configured"))?;
    let started_ms = now_ms();
    let run = |result: &str, exit_code, output_file: Option<PathBuf>, tail: String| CheckRun {
        name: name.to_owned(),
        sha: sha.to_owned(),
        argv: argv.clone(),
        result: result.to_owned(),
        exit_code,
        output_file: output_file.map(|p| p.display().to_string()),
        tail,
        started_ms,
        ended_ms: now_ms(),
    };
    let name_of = argv.first().map_or("", String::as_str);
    let program =
        if config::is_of_repository(name_of) { Some(folder.join(name_of)) } else { config::resolve_command(name_of) };
    let Some(program) = program.filter(|p| config::is_runnable(p)) else {
        return Ok(run("error", None, None, format!("{name_of} was not found, or is not executable")));
    };
    let limit = Duration::from_secs(check.timeout_seconds);
    let spec = Spec {
        program,
        args: argv[1..].to_vec(),
        env_pass: project.check_env_pass.clone(),
        env: vec![],
        groups: Some(groups.clone()),
    };
    let ended = process::run(&spec, folder, limit, KEPT).await?;
    let text = redact(&String::from_utf8_lossy(&ended.output));
    let file = out.join(format!("{name}-{}-{started_ms}.log", short(sha)));
    tokio::fs::write(&file, &text).await.with_context(|| format!("cannot write {}", file.display()))?;
    let result = match ended.code {
        _ if ended.timed_out => "timeout",
        Some(0) => "passed",
        _ => "failed",
    };
    Ok(run(result, ended.code, Some(file), tail(&text)))
}

async fn credentials(project: &Path, base: &str, sha: &str) -> Result<CheckRun> {
    let started_ms = now_ms();
    let found = workspace::credentials(project, base, sha).await?;
    Ok(CheckRun {
        name: CREDENTIALS.into(),
        sha: sha.into(),
        argv: vec![],
        result: if found.is_empty() { "passed" } else { "failed" }.into(),
        exit_code: None,
        output_file: None,
        tail: if found.is_empty() {
            String::new()
        } else {
            format!("Looks like a credential in: {}", found.join(", "))
        },
        started_ms,
        ended_ms: now_ms(),
    })
}

/// The last lines, whole ones if possible.
fn tail(text: &str) -> String {
    let text = text.trim_end();
    let skip = text.chars().count().saturating_sub(TAIL);
    let Some((at, _)) = text.char_indices().nth(skip).filter(|_| skip > 0) else { return text.to_owned() };
    let end = &text[at..];
    end.split_once('\n').map_or(end, |(_, rest)| rest).to_owned()
}

/// Equal for two runs that failed in the same way. Numbers are left out: they
/// are times and line numbers, which change without any progress.
pub fn fingerprint(runs: &[CheckRun], required: &[String]) -> String {
    let failed = runs.iter().filter(|r| !r.passed() && required.contains(&r.name));
    let text: String = failed
        .map(|r| format!("{}:{:?}:{}\n", r.name, r.exit_code, r.tail.replace(|c: char| c.is_ascii_digit(), "")))
        .collect();
    crate::domain::hash(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_that_checks_run_are_found() {
        let project = |argv: &str| -> Project {
            let text =
                format!("path = \"/srv/p\"\nrequired_checks = [\"t\"]\ncommands = {{ t = {{ argv = {argv} }} }}");
            toml::from_str(&text).unwrap()
        };
        let files: Vec<String> = [
            "src/a.rs",
            "scripts/t.sh",
            "t.sh",
            ".github/workflows/ci.yml",
            "Makefile",
            "package.json",
            ".cargo/config.toml",
            "tests/conftest.py",
            "scripts/other.sh",
        ]
        .map(str::to_owned)
        .to_vec();
        let found = |argv: &str| run_by_checks(&project(argv), &files);
        assert_eq!(found(r#"["./scripts/t.sh"]"#), ["scripts/t.sh", ".github/workflows/ci.yml"]);
        assert_eq!(found(r#"["bash", "scripts/../scripts/t.sh"]"#), ["scripts/t.sh", ".github/workflows/ci.yml"]);
        assert_eq!(found(r#"["sh", "-c", "./t.sh && echo ok"]"#), ["t.sh", ".github/workflows/ci.yml"]);
        assert_eq!(found(r#"["make", "test"]"#), [".github/workflows/ci.yml", "Makefile"]);
        assert_eq!(found(r#"["npm", "test"]"#), [".github/workflows/ci.yml", "package.json"]);
        assert_eq!(found(r#"["cargo", "test"]"#), [".github/workflows/ci.yml", ".cargo/config.toml"]);
        assert_eq!(found(r#"["python3", "-m", "pytest"]"#), [".github/workflows/ci.yml", "tests/conftest.py"]);
        assert_eq!(found(r#"["../outside.sh"]"#), [".github/workflows/ci.yml"], "outside the repository");
        assert_eq!(found(r#"["/usr/bin/true"]"#), [".github/workflows/ci.yml"]);
    }

    #[test]
    fn only_a_run_of_the_configured_command_is_current() {
        let mut project: Project =
            toml::from_str("path = \"/srv/p\"\nrequired_checks = [\"t\"]\ncommands = { t = { argv = [\"make\"] } }")
                .unwrap();
        let run = |argv: &[&str]| CheckRun {
            name: "t".into(),
            sha: "a".into(),
            argv: argv.iter().map(|s| (*s).to_owned()).collect(),
            result: "passed".into(),
            exit_code: Some(0),
            output_file: None,
            tail: String::new(),
            started_ms: 0,
            ended_ms: 0,
        };
        assert!(is_current(&project, &run(&["make"])));
        assert!(!is_current(&project, &run(&["make", "all"])));
        project.check_sandbox = vec!["bwrap".into(), "--unshare-net".into()];
        assert!(!is_current(&project, &run(&["make"])), "the sandbox is part of the command");
        assert!(is_current(&project, &run(&["bwrap", "--unshare-net", "make"])));
        assert!(!is_current(&project, &CheckRun { name: "gone".into(), ..run(&["make"]) }));
    }

    #[test]
    fn the_tail_starts_with_a_whole_line() {
        assert_eq!(tail("short\n"), "short");
        let long = "a line of text\n".repeat(1_000);
        let end = tail(&long);
        assert!(end.len() <= TAIL && end.starts_with("a line") && end.ends_with("text"));
    }

    #[test]
    fn the_same_failure_is_recognised() {
        let run = |tail: &str, result: &str| CheckRun {
            name: "test".into(),
            sha: "a".into(),
            argv: vec![],
            result: result.into(),
            exit_code: Some(1),
            output_file: None,
            tail: tail.into(),
            started_ms: 0,
            ended_ms: 0,
        };
        let required = ["test".to_owned()];
        let print = |tail| fingerprint(&[run(tail, "failed")], &required);
        assert_eq!(print("assertion failed at a.rs:12 (0.31s)"), print("assertion failed at a.rs:14 (1.02s)"));
        assert_ne!(print("assertion failed"), print("does not compile"));
    }
}
