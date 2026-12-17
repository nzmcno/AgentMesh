//! `clawmesh doctor`: look at the setup without sending a prompt or a message.

use anyhow::{Context as _, Result, ensure};
use std::path::Path;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::agents::process::Spec;
use crate::agents::{self, Connection, Context, TurnError, acp, codex, process};
use crate::config::{AgentSettings, Config, Project, resolve_command};
use crate::domain::{Agent, Completion, clip};
use crate::redact::redact;
use crate::service::prepare_folders;
use crate::skills::Shelf;
use crate::storage::Store;
use crate::telegram::Controller;
use crate::verification::github;
use crate::workspace;

/// How far the check may go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// Only this computer.
    Local,
    /// Also ask Telegram, GitHub and Codex whether they accept the sign-in.
    Online,
}

struct Lines {
    good: bool,
}

impl Lines {
    fn add(&mut self, name: &str, result: Result<String>) {
        let (mark, text) = match result {
            Ok(text) => ("ok     ", text),
            Err(e) => {
                self.good = false;
                ("PROBLEM", format!("{e:#}"))
            }
        };
        println!("{mark} {name}: {}", redact(&text));
    }
}

/// Prints one line per check; returns false if something needs attention.
pub async fn run(cfg: &Config, reach: Reach) -> Result<bool> {
    let mut lines = Lines { good: true };
    let path = &cfg.storage.path;
    let storage = prepare_folders(cfg).and_then(|()| Store::open(path)).map(|_| path.display().to_string());
    lines.add("storage", storage);

    let shelf = Shelf::read(cfg);
    for (name, project) in &cfg.projects {
        lines.add(&format!("project {name}"), check_project(project).await);
        if project.completion != Completion::LocalOnly {
            lines.add(&format!("project {name} on GitHub"), check_github(cfg, project, reach).await);
        }
        for problem in &shelf.of(Some(name)).problems {
            lines.add("skill", Err(anyhow::anyhow!("{problem}")));
        }
    }

    let token = &cfg.telegram.bot_token_env;
    let is_set = std::env::var(token).is_ok_and(|t| !t.trim().is_empty());
    lines.add(
        "bot token",
        if is_set { Ok(format!("{token} is set")) } else { Err(anyhow::anyhow!("{token} is not set")) },
    );
    if is_set && reach == Reach::Online {
        match Controller::connect(cfg).await {
            Ok(controller) => {
                lines.add("Telegram", Ok(format!("signed in as {}", controller.username)));
                for problem in controller.check_groups(cfg).await {
                    lines.add("Telegram", Err(anyhow::anyhow!("{problem}")));
                }
            }
            Err(e) => lines.add("Telegram", Err(e)),
        }
    }

    let mut usable = 0;
    for agent in Agent::ALL {
        let Some(settings) = cfg.agents.get(agent).filter(|a| a.enabled) else {
            lines.add(agent.label(), Ok("not used".into()));
            continue;
        };
        let result = check_agent(cfg, *agent, settings, reach).await;
        usable += usize::from(result.is_ok());
        lines.add(agent.label(), result);
    }
    if usable == 1 {
        println!("note    with one agent, reviews are not independent and need your consent");
    }
    Ok(lines.good && usable > 0)
}

async fn check_project(project: &Project) -> Result<String> {
    let base = workspace::base_commit(&project.path, &project.base_branch).await?;
    for name in &project.required_checks {
        let Some(check) = project.commands.get(name) else { continue };
        let program = project.check_sandbox.first().or(check.argv.first());
        let program = program.with_context(|| format!("check {name} has no command"))?;
        // One with a folder in its name belongs to the repository.
        let is_there = program.contains('/') || resolve_command(program).is_some();
        ensure!(is_there, "check {name}: {program} was not found");
    }
    let checks = match &project.required_checks[..] {
        [] => "no checks".into(),
        names => format!("checks {}", names.join(", ")),
    };
    Ok(format!("{}, {} at {}, {checks}", project.path.display(), project.base_branch, clip(&base, 10)))
}

async fn check_github(cfg: &Config, project: &Project, reach: Reach) -> Result<String> {
    let name = &cfg.integration.github_cli;
    let program = resolve_command(name).with_context(|| format!("{name} was not found"))?;
    let repo = project.github.as_deref().context("github = \"owner/name\" is missing")?;
    github::check_remote(&project.path, &project.remote, repo).await?;
    if reach == Reach::Local {
        return Ok(format!("{repo} through {name}, sign-in not checked, use --online"));
    }
    let args = ["repo", "view", repo, "--json", "viewerPermission", "--jq", ".viewerPermission"];
    let pass = workspace::REMOTE_ENV.iter().map(|s| (*s).to_owned()).collect();
    let spec = Spec { env_pass: pass, ..Spec::plain(program, &args) };
    let ended = process::run(&spec, &project.path, Duration::from_secs(30), 2_000).await?;
    let text = String::from_utf8_lossy(&ended.output).trim().to_owned();
    ensure!(ended.code == Some(0), "{name}: {}", clip(&text, 300));
    ensure!(["ADMIN", "MAINTAIN", "WRITE"].contains(&text.as_str()), "you may only {text} {repo}");
    Ok(format!("{repo}, you may {text}"))
}

async fn check_agent(cfg: &Config, agent: Agent, settings: &AgentSettings, reach: Reach) -> Result<String> {
    let command = settings.command(agent);
    let program = resolve_command(command).with_context(|| format!("{command} is not installed, or not in PATH"))?;
    let version = version(&program).await;
    let result = probe(cfg, agent, reach).await;
    result.map(|text| format!("{version}; {text}")).map_err(|e| anyhow::anyhow!("{version}; {e}"))
}

async fn version(program: &Path) -> String {
    let cwd = std::env::temp_dir();
    let ended = process::run(&Spec::plain(program, &["--version"]), &cwd, Duration::from_secs(10), 2_000).await;
    let text = ended.map(|e| String::from_utf8_lossy(&e.output).into_owned()).unwrap_or_default();
    let first = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("unknown version");
    clip(first, 60)
}

/// Start the agent, do the protocol handshake, and stop it again.
async fn probe(cfg: &Config, agent: Agent, reach: Reach) -> Result<String, TurnError> {
    let (events, _ignored) = mpsc::channel(8);
    let mut cfg = cfg.clone();
    cfg.orchestration.start_timeout_seconds = cfg.orchestration.start_timeout_seconds.min(20);
    let mut cx = Context::new(&cfg, agent, std::env::temp_dir(), None, events)?;
    // The service may be running, and this is not one of its programs.
    cx.spec.groups = None;
    let cancel = CancellationToken::new();
    let grace = Duration::from_secs(3);
    if agent != Agent::Codex {
        let connection = acp::Acp::start(&cx, &cancel).await?;
        let text = connection.describe();
        connection.shutdown(grace).await;
        return Ok(format!("{text}; sign-in is checked at the first turn ({})", agents::health::login_hint(agent)));
    }
    let mut connection = codex::Codex::start(&cx, &cancel).await?;
    let result = match reach {
        Reach::Online => connection.check_account(&cx, &cancel).await,
        Reach::Local => Ok("sign-in not checked, use --online".into()),
    };
    connection.shutdown(grace).await;
    result.map(|text| format!("App Server; {text}"))
}
