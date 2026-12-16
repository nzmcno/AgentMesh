use anyhow::{Context, Result, bail, ensure};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use agent_team::config::{Config, Place};
use agent_team::coordinator::{Coordinator, StopSwitch, prepare_state_dir};
use agent_team::flow::Env;
use agent_team::model::Room;
use agent_team::redact::{redact, register};
use agent_team::scheduler::show;
use agent_team::store::{self, Store};
use agent_team::{doctor, telegram};

const USAGE: &str = "\
usage: team <command> [--config <file>]      (default: config.toml)

  serve              run the coordinator
  say [--topic <id>] <text>
                     the same as writing <text> in the group, commands included
  watch              follow all rooms in this terminal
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
        ["say", "--topic", topic, ref text @ ..] if !text.is_empty() => {
            let topic = topic.parse().context("--topic needs the number of a topic")?;
            let cfg = Config::load(&config)?;
            runtime(1)?.block_on(say(&cfg, Some(topic), text.join(" ")))?;
        }
        ["say", ref text @ ..] if !text.is_empty() => {
            let cfg = Config::load(&config)?;
            runtime(1)?.block_on(say(&cfg, None, text.join(" ")))?;
        }
        ["watch"] => {
            let cfg = Config::load(&config)?;
            runtime(1)?.block_on(watch(&cfg))?;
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
    let (wake, woken) = watch::channel(());
    let (control, control_events) = mpsc::channel(cfg.service.queue_capacity);
    let (direct, direct_calls) = mpsc::channel(64);

    let coordinator = Coordinator::new(env, store.clone(), stop.clone(), wake, direct);
    let mut tasks: JoinSet<Result<()>> = JoinSet::new();
    tasks.spawn(coordinator.run(control_events, shutdown.clone()));
    for (room, place) in [(Room::Main, None), (Room::Inner, cfg.telegram.inner)] {
        tasks.spawn(telegram::send_outbox(bots.clone(), store.clone(), room, place, woken.clone(), shutdown.clone()));
    }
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

/// The database of a service that has run before.
fn existing_store(cfg: &Config) -> Result<Store> {
    let path = cfg.service.state_dir.join("team.db");
    if !path.exists() {
        bail!("there is no database at {}; start the service once", path.display());
    }
    Store::open(&path)
}

/// Leave a message of the owner for the service, and wait until it is taken.
async fn say(cfg: &Config, topic_id: Option<i32>, text: String) -> Result<()> {
    let place = Place { chat_id: cfg.telegram.chat_id, topic_id };
    ensure!(!cfg.telegram.is_display(place), "nobody reads what is written in this topic");
    let store = existing_store(cfg)?;
    let id = store.tx(move |c| store::add_to_inbox(c, topic_id, &text)).await?;
    for _ in 0..50 {
        sleep(Duration::from_millis(100)).await;
        if !store.tx(move |c| store::in_inbox(c, id)).await? {
            println!("sent");
            return Ok(());
        }
    }
    println!("saved; the service is not running, or busy, and takes it as soon as it can");
    Ok(())
}

/// Print the newest messages of all rooms, and then each new one.
async fn watch(cfg: &Config) -> Result<()> {
    for token in cfg.agents.values().filter_map(|a| std::env::var(&a.bot_token_env).ok()) {
        register(token.trim());
    }
    let store = existing_store(cfg)?;
    let tz = cfg.service.time_zone()?;
    let mut last = store.tx(|c| store::posts_before_last(c, 20)).await?;
    loop {
        for post in store.tx(move |c| store::posts_after(c, last)).await? {
            last = post.delivery_id;
            // Text from agents must not be able to control the terminal.
            let text: String = redact(&telegram::render(&post))
                .chars()
                .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
                .collect();
            println!("── {} · {} · {}\n{text}\n", show(post.created_ms, &tz), post.room, post.sender);
        }
        sleep(Duration::from_secs(1)).await;
    }
}

async fn backup(cfg: &Config, target: &Path) -> Result<()> {
    if target.exists() {
        bail!("{} already exists", target.display());
    }
    existing_store(cfg)?.backup_to(target.to_owned()).await?;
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
