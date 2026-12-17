//! Puts the parts together: one process, one database, one bot.

use anyhow::{Context, Result, anyhow, bail, ensure};
use std::path::Path;
use std::sync::Arc;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::agents::health::{Health, State};
use crate::config::Config;
use crate::domain::Agent;
use crate::messaging::mcp;
use crate::orchestration::Env;
use crate::orchestration::coordinator::Coordinator;
use crate::redact::register;
use crate::sessions::{ToolAccess, ToolKeys};
use crate::storage::{self, Store};
use crate::telegram::{self, Controller};

/// Create the folders of the service, readable by this user only.
pub fn prepare_folders(cfg: &Config) -> Result<()> {
    let state = cfg.storage.path.parent().context("storage.path needs a folder")?;
    for dir in [state, &cfg.storage.artifact_dir, &cfg.storage.workspace_dir] {
        private_folder(dir).with_context(|| format!("folder {}", dir.display()))?;
    }
    Ok(())
}

fn private_folder(dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let mode = std::fs::metadata(dir)?.permissions().mode();
    ensure!(mode & 0o077 == 0, "other users can open it ({:o})", mode & 0o777);
    Ok(())
}

/// Run until the process is told to stop.
pub async fn run(cfg: Config) -> Result<()> {
    let cfg = Arc::new(cfg);
    prepare_folders(&cfg)?;
    let state = cfg.storage.path.parent().context("storage.path needs a folder")?;
    // Two coordinators would both answer. The lock ends with the process.
    let lock = std::fs::File::create(state.join("lock"))?;
    if lock.try_lock().is_err() {
        bail!("another instance is using {}", state.display());
    }
    // Before anybody looks at files that such a program could still change.
    if let Err(e) = cfg.groups().end_leftovers().await {
        tracing::warn!(error = format!("{e:#}"), "cannot look for programs of an earlier run");
    }
    let store = Store::open(&cfg.storage.path)?;
    let projects = cfg.clone();
    store
        .tx(move |c| projects.projects.iter().try_for_each(|(name, p)| storage::save_project(c, name, &p.path)))
        .await?;

    let health = Health::probe(&cfg);
    for agent in Agent::ALL.iter().filter(|a| health.state(**a) != State::Disabled) {
        tracing::info!(%agent, state = health.describe(*agent), "agent");
    }
    for name in ["GH_TOKEN", "GITHUB_TOKEN"] {
        if let Ok(token) = std::env::var(name) {
            register(token.trim());
        }
    }
    let controller = Controller::connect(&cfg).await?;
    for problem in controller.check_groups(&cfg).await {
        tracing::warn!("{problem}");
    }
    let bot_username = controller.username.clone();
    let env = Arc::new(Env { cfg: cfg.clone(), health, bot_id: controller.id, bot_username });

    let shutdown = CancellationToken::new();
    let (wake, woken) = watch::channel(());
    let (control, control_events) = mpsc::channel(64);
    let (direct, direct_calls) = mpsc::channel(64);
    let mut tasks: JoinSet<Result<()>> = JoinSet::new();

    let program = std::env::current_exe().context("cannot find this program")?;
    let access = ToolAccess { program, socket: state.join("mcp.sock"), keys: ToolKeys::default() };
    let (calls, tool_calls) = mpsc::channel(64);
    let (socket, keys, token) = (access.socket.clone(), access.keys.clone(), shutdown.clone());
    tasks.spawn(async move { mcp::serve(&socket, keys, calls, token).await });

    let coordinator = Coordinator::new(env.clone(), store.clone(), Some((access, tool_calls)), wake, direct);
    tasks.spawn(coordinator.run(control_events, shutdown.clone()));
    tasks.spawn(telegram::send_outbox(
        controller.clone(),
        env.clone(),
        store.clone(),
        control.clone(),
        woken,
        shutdown.clone(),
    ));
    tasks.spawn(telegram::receive(controller.clone(), env, store.clone(), control, shutdown.clone()));
    let token = shutdown.clone();
    tasks.spawn(async move {
        telegram::send_direct(controller, direct_calls, token).await;
        Ok(())
    });
    tracing::info!(projects = cfg.projects.len(), "ready");

    let (mut term, mut int) = (signal(SignalKind::terminate())?, signal(SignalKind::interrupt())?);
    let mut result = tokio::select! {
        _ = term.recv() => Ok(()),
        _ = int.recv() => Ok(()),
        // No task ends by itself unless something is broken.
        ended = tasks.join_next() => match ended {
            Some(Ok(Err(e))) => Err(e),
            Some(Err(e)) => Err(e.into()),
            _ => Err(anyhow!("a part of the service ended unexpectedly")),
        },
    };
    tracing::info!("stopping");
    shutdown.cancel();
    while let Some(ended) = tasks.join_next().await {
        if let (Ok(()), Ok(Err(e))) = (&result, ended) {
            result = Err(e);
        }
    }
    result
}
