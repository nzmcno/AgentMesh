use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;

use clawmesh::agents::health::Health;
use clawmesh::config::Config;
use clawmesh::doctor::{self, Reach};
use clawmesh::domain::JobId;
use clawmesh::messaging::mcp;
use clawmesh::orchestration::{Engine, Env};
use clawmesh::redact::{redact, register};
use clawmesh::service;
use clawmesh::storage::{self, Store, outbox};

/// Local control plane for coding agents, with one Telegram topic per job.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[arg(long, global = true, default_value = "config.toml", value_name = "FILE")]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the service
    Run,
    /// Check the setup; sends no prompt and no message
    Doctor {
        /// Also ask Telegram, GitHub and Codex whether they accept your sign-in
        #[arg(long)]
        online: bool,
    },
    /// Show all jobs, or one
    Status {
        #[arg(value_parser = job_id)]
        job: Option<JobId>,
    },
    /// Write to the service from here, commands included
    Say {
        /// The same as writing in the topic of this job
        #[arg(long, value_parser = job_id)]
        job: Option<JobId>,
        #[arg(required = true, trailing_var_arg = true)]
        text: Vec<String>,
    },
    /// Follow what is posted
    Watch {
        /// Only what belongs to this job
        #[arg(long, value_parser = job_id)]
        job: Option<JobId>,
    },
    /// Write a consistent copy of the database, also while the service runs
    Backup { file: PathBuf },
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Started by agents to reach the tools of the service
    #[command(hide = true)]
    Mcp,
}

/// The configuration file
#[derive(Subcommand)]
enum ConfigCommand {
    /// Read the file and say what is wrong with it
    Check,
    /// Print an example that explains every setting
    Example,
}

fn job_id(text: &str) -> Result<JobId, &'static str> {
    text.parse().map_err(|()| "a job looks like J-00041 or 41")
}

fn main() -> ExitCode {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "info,agent_client_protocol=warn".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(|| RedactedStderr)
        .init();
    match start(Cli::parse()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {}", redact(&format!("{e:#}")));
            ExitCode::FAILURE
        }
    }
}

fn start(cli: Cli) -> Result<ExitCode> {
    if matches!(cli.command, Command::Config(ConfigCommand::Example)) {
        print!("{}", include_str!("../config.example.toml"));
        return Ok(ExitCode::SUCCESS);
    }
    let threads = if matches!(cli.command, Command::Run) { 2 } else { 1 };
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(threads).enable_all().build()?;
    if matches!(cli.command, Command::Mcp) {
        runtime.block_on(mcp::bridge())?;
        // Reading standard input cannot be interrupted, so do not wait for it.
        runtime.shutdown_background();
        return Ok(ExitCode::SUCCESS);
    }
    let cfg = Config::load(&cli.config)?;
    runtime.block_on(async {
        match cli.command {
            Command::Run => service::run(cfg).await?,
            Command::Doctor { online } => {
                let reach = if online { Reach::Online } else { Reach::Local };
                if !doctor::run(&cfg, reach).await? {
                    return Ok(ExitCode::FAILURE);
                }
            }
            Command::Status { job } => status(cfg, job).await?,
            Command::Say { job, text } => say(&cfg, job, text.join(" ")).await?,
            Command::Watch { job } => watch(&cfg, job).await?,
            Command::Backup { file } => backup(&cfg, &file).await?,
            Command::Config(ConfigCommand::Check) => {
                println!("{} is fine: {} projects", cli.config.display(), cfg.projects.len());
            }
            Command::Config(ConfigCommand::Example) | Command::Mcp => {}
        }
        Ok(ExitCode::SUCCESS)
    })
}

/// The database of a service that has run before.
fn existing_store(cfg: &Config) -> Result<Store> {
    let path = &cfg.storage.path;
    ensure!(path.exists(), "there is no database at {}; start the service once", path.display());
    Store::open(path)
}

/// Text from agents must not be able to control the terminal.
fn show(text: &str) {
    let text: String = redact(text).chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect();
    println!("{text}");
}

async fn status(cfg: Config, job: Option<JobId>) -> Result<()> {
    let store = existing_store(&cfg)?;
    let env = Env { health: Health::probe(&cfg), cfg: Arc::new(cfg), bot_id: 0, bot_username: String::new() };
    show(&store.tx(move |c| Engine::new(c, &env, "").status(job)).await?);
    Ok(())
}

/// Leave a message of the owner for the service, and wait until it is taken.
async fn say(cfg: &Config, job: Option<JobId>, text: String) -> Result<()> {
    let store = existing_store(cfg)?;
    let id = store
        .tx(move |c| {
            if let Some(job) = job
                && storage::jobs::find(c, job)?.is_none()
            {
                bail!("there is no job {job}");
            }
            storage::add_local_input(c, job, &text)
        })
        .await?;
    for _ in 0..50 {
        sleep(Duration::from_millis(100)).await;
        if !store.tx(move |c| storage::has_local_input(c, id)).await? {
            println!("sent");
            return Ok(());
        }
    }
    println!("saved; the service is not running, or busy, and takes it as soon as it can");
    Ok(())
}

/// Print the newest posts, and then each new one.
async fn watch(cfg: &Config, job: Option<JobId>) -> Result<()> {
    if let Ok(token) = std::env::var(&cfg.telegram.bot_token_env) {
        register(token.trim());
    }
    let store = existing_store(cfg)?;
    let mut last = store.tx(move |c| outbox::before_last(c, job, 20)).await?;
    loop {
        for (id, of, body) in store.tx(move |c| outbox::after(c, job, last)).await? {
            last = id;
            let place = of.map_or_else(|| "General".to_owned(), |job| job.to_string());
            show(&format!("── {place}\n{body}\n"));
        }
        sleep(Duration::from_secs(1)).await;
    }
}

async fn backup(cfg: &Config, target: &Path) -> Result<()> {
    ensure!(!target.exists(), "{} already exists", target.display());
    existing_store(cfg)?.backup_to(target.to_owned()).await.context("cannot write the copy")?;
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
