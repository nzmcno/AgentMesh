//! `team doctor`: check the setup without sending a prompt or a message.

use anyhow::Result;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::{Agent, Config, Place, Protocol, resolve_command};
use crate::coordinator::prepare_state_dir;
use crate::model::clip;
use crate::redact::redact;
use crate::runtime::{self, acp, codex};
use crate::store::Store;

/// Prints one line per check; returns false if something needs attention.
/// `account` also asks Codex how it is signed in.
pub async fn run(cfg: &Config, account: bool) -> Result<bool> {
    let mut ok = true;
    let mut line = |good: bool, name: &str, text: String| {
        ok &= good;
        println!("{} {name}: {text}", if good { "ok     " } else { "PROBLEM" });
    };

    let dir = &cfg.service.state_dir;
    match prepare_state_dir(dir).and_then(|()| Store::open(&dir.join("team.db")).map(|_| ())) {
        Ok(()) => line(true, "state", dir.display().to_string()),
        Err(e) => line(false, "state", format!("{e:#}")),
    }
    for (name, project) in &cfg.projects {
        let access = if project.writable { "writable through /work and /implement" } else { "read-only" };
        line(true, &format!("project {name}"), format!("{}, {access}", project.path.display()));
    }
    let place = |p: Place| match p.topic_id {
        Some(topic) => format!("chat {}, topic {topic}", p.chat_id),
        None => format!("chat {}", p.chat_id),
    };
    match cfg.telegram.inner {
        Some(inner) => line(true, "inner room", format!("{}, every bot has to be in it", place(inner))),
        None => line(true, "inner room", "none, the agents' talk is in the main chat".into()),
    }
    if let Some(reports) = &cfg.telegram.reports {
        let writer = reports.agent.as_deref().unwrap_or("nobody, a plain list");
        line(
            true,
            "reports room",
            format!("{}, at {:?}, written by {writer}", place(reports.place()), reports.schedule),
        );
    }
    for (name, agent) in &cfg.agents {
        if agent.enabled || *name == cfg.telegram.receiver {
            let token = std::env::var(&agent.bot_token_env).is_ok_and(|t| !t.trim().is_empty());
            let state = if token { "is set" } else { "is not set" };
            line(token, &format!("{name} bot token"), format!("{} {state}", agent.bot_token_env));
        }
        if !agent.enabled {
            line(true, name, "disabled in the config".into());
            continue;
        }
        let Some(program) = resolve_command(&agent.command) else {
            line(false, name, format!("{} is not installed, or not in PATH", agent.command));
            continue;
        };
        let version = version(&program).await;
        match probe(cfg, name, agent, account).await {
            Ok(text) => line(true, name, format!("{version}; {text}")),
            Err(e) => line(false, name, format!("{version}; {e}")),
        }
    }
    Ok(ok)
}

async fn version(program: &std::path::Path) -> String {
    let mut command = tokio::process::Command::new(program);
    runtime::process::clean_env(&mut command, &[]);
    let output = command.arg("--version").stdin(std::process::Stdio::null()).kill_on_drop(true).output();
    match tokio::time::timeout(Duration::from_secs(10), output).await {
        Ok(Ok(out)) => {
            let text = String::from_utf8_lossy(&out.stdout);
            let first = text.lines().next().unwrap_or("unknown version").trim();
            clip(&redact(first), 60)
        }
        _ => "unknown version".into(),
    }
}

/// Start the agent, do the protocol handshake, and stop it again.
async fn probe(cfg: &Config, name: &str, agent: &Agent, account: bool) -> Result<String, runtime::TurnError> {
    use runtime::Connection;
    let (events, _ignored) = mpsc::channel(8);
    let mut settings = cfg.clone();
    settings.service.start_timeout_secs = cfg.service.start_timeout_secs.min(20);
    let workspace = cfg.service.state_dir.clone();
    let cx = runtime::context(&settings, name, agent.clone(), workspace, events)?;
    let cancel = CancellationToken::new();
    match agent.protocol {
        Protocol::Acp => {
            let connection = acp::Acp::start(&cx, &cancel).await?;
            let text = connection.describe();
            connection.shutdown(Duration::from_secs(3)).await;
            Ok(text)
        }
        Protocol::CodexAppServer => {
            let mut connection = codex::Codex::start(&cx, &cancel).await?;
            let result = if account {
                connection.check_account(&cx, &cancel).await
            } else {
                Ok("sign-in not checked, use --account".into())
            };
            connection.shutdown(Duration::from_secs(3)).await;
            result.map(|text| format!("App Server; {text}"))
        }
    }
}
