use anyhow::{Context, Result, bail};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use agent_team::config::Config;
use agent_team::coordinator::{Coordinator, StopSwitch, prepare_state_dir};
use agent_team::flow::Env;
use agent_team::redact::redact;
use agent_team::store::Store;
use agent_team::{doctor, telegram};

const USAGE: &str = "\
usage: team <command> [--config <file>]      (default: config.toml)

  serve              run the coordinator
  doctor [--account] check the setup; sends no prompt and no message
  backup <file>      consistent copy of the database, also while serving
  version";

fn main() -> ExitCode {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "info,agent_client_protocol=warn".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(|| RedactedStderr)
        .init();
    match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {}", redact(&format!("{e:#}")));
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut config = PathBuf::from("config.toml");
    if let Some(at) = args.iter().position(|a| a == "--config") {
        config = args.get(at + 1).context("--config needs a file")?.into();
        args.drain(at..at + 2);
    }
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let runtime =
        |threads: usize| tokio::runtime::Builder::new_multi_thread().worker_threads(threads).enable_all().build();
    match words[..] {
        ["version" | "--version"] => println!("team {}", env!("CARGO_PKG_VERSION")),
        ["serve"] => {
            let cfg = Config::load(&config)?;
            runtime(cfg.service.worker_threads)?.block_on(serve(cfg))?;
        }
        ["doctor"] | ["doctor", "--account"] => {
            let cfg = Config::load(&config)?;
            if !runtime(1)?.block_on(doctor::run(&cfg, words.len() == 2))? {
                return Ok(ExitCode::FAILURE);
            }
        }
        ["backup", target] => {
            let cfg = Config::load(&config)?;
            runtime(1)?.block_on(backup(&cfg, Path::new(target)))?;
        }
        _ => {
            eprintln!("{USAGE}");
            return Ok(ExitCode::from(2));
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn serve(cfg: Config) -> Result<()> {
    let cfg = Arc::new(cfg);
    let dir = &cfg.service.state_dir;
    prepare_state_dir(dir).with_context(|| format!("state directory {}", dir.display()))?;
    // Two coordinators would both answer. The lock ends with the process.
    let lock = std::fs::File::create(dir.join("lock"))?;
    if lock.try_lock().is_err() {
        bail!("another instance is using {}", dir.display());
    }
    let store = Store::open(&dir.join("team.db"))?;

    let available = cfg.available_agents();
    tracing::info!(agents = %available.join(", "), "starting");
    for name in cfg.agents.keys().filter(|n| !available.contains(n)) {
        tracing::warn!(agent = %name, "not available, see `team doctor`");
    }
    let bots = Arc::new(telegram::Bots::connect(&cfg).await?);
    let env = Arc::new(Env { cfg: cfg.clone(), available, usernames: bots.usernames.clone() });

    let shutdown = CancellationToken::new();
    let stop = StopSwitch::default();
    let wake = Arc::new(Notify::new());
    let (control, control_events) = mpsc::channel(cfg.service.queue_capacity);
    let (direct, direct_calls) = mpsc::channel(64);

    let coordinator = Coordinator::new(env, store.clone(), stop.clone(), wake.clone(), direct);
    let mut tasks: JoinSet<Result<()>> = JoinSet::new();
    tasks.spawn(coordinator.run(control_events, shutdown.clone()));
    tasks.spawn(telegram::send_outbox(bots.clone(), store.clone(), wake, shutdown.clone()));
    let polled: Vec<String> = match cfg.telegram.poll_all {
        true => bots.names().cloned().collect(),
        false => vec![cfg.telegram.receiver.clone()],
    };
    for name in polled {
        tasks.spawn(telegram::receive(
            bots.clone(),
            name,
            cfg.clone(),
            store.clone(),
            stop.clone(),
            control.clone(),
            shutdown.clone(),
        ));
    }
    drop(control);
    let (bots, token) = (bots.clone(), shutdown.clone());
    tasks.spawn(async move {
        telegram::send_direct(bots, direct_calls, token).await;
        Ok(())
    });
    tracing::info!("ready");

    let (mut term, mut int) = (signal(SignalKind::terminate())?, signal(SignalKind::interrupt())?);
    let mut result = tokio::select! {
        _ = term.recv() => Ok(()),
        _ = int.recv() => Ok(()),
        // No task ends by itself unless something is broken.
        ended = tasks.join_next() => match ended {
            Some(Ok(Err(e))) => Err(e),
            Some(Err(e)) => Err(e.into()),
            _ => Err(anyhow::anyhow!("a service task ended unexpectedly")),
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

async fn backup(cfg: &Config, target: &Path) -> Result<()> {
    if target.exists() {
        bail!("{} already exists", target.display());
    }
    let source = cfg.service.state_dir.join("team.db");
    if !source.exists() {
        bail!("there is no database at {}", source.display());
    }
    Store::open(&source)?.backup_to(target.to_owned()).await?;
    println!("wrote {}", target.display());
    Ok(())
}

/// Standard error, with secrets removed from every log line.
struct RedactedStderr;

impl std::io::Write for RedactedStderr {
    fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
        std::io::stderr().write_all(redact(&String::from_utf8_lossy(line)).as_bytes())?;
        Ok(line.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stderr().flush()
    }
}
