//! Opt-in checks of the real agent programs: `offline` without any account,
//! `accounts` with yours.

mod accounts;
mod offline;
#[path = "../support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use clawmesh::agents::{AgentEvent, ErrorKind, Turn, TurnError};
use clawmesh::config::Config;
use clawmesh::domain::{Access, Agent, JobId, Lane};
use clawmesh::messaging::mcp::{self, ToolCall};
use clawmesh::sessions::{Supervisor, ToolAccess, ToolKeys, WorkerKey};

const SECRET: &str = "PELICAN";

/// What a program does that we rely on.
#[derive(Debug)]
#[expect(dead_code, reason = "the rest is printed for you to read")]
struct Findings {
    /// Until the first answer, and until the first one after a restart.
    cold: Duration,
    resumed: Duration,
    keeps_session: bool,
    tools_work: bool,
    /// How often it asked to write in a read-only turn, and what it said then.
    refused: usize,
    reaction: String,
    cancelled_in: Option<Duration>,
}

struct Session {
    key: WorkerKey,
    /// Whether its turns may write.
    access: Access,
    supervisor: Supervisor,
    events: mpsc::Receiver<AgentEvent>,
    calls: mpsc::Receiver<ToolCall>,
    native_id: Option<String>,
    fresh: bool,
    refused: usize,
    tool_calls: usize,
    turns: u64,
    stop: CancellationToken,
    server: JoinHandle<anyhow::Result<()>>,
}

impl Session {
    /// With a new project and a configuration of its own, both in `root`.
    fn open(root: &Path, agent: Agent, settings: toml::Table) -> Self {
        let root = root.canonicalize().unwrap();
        let file = root.join("config.toml");
        let text = format!(
            "[telegram]\nbot_token_env = \"T_BOT\"\nallowed_chat_ids = [{}]\nowner_user_ids = [{}]\n\
             [storage]\npath = \"data/state.sqlite3\"\n\
             [projects.demo]\npath = \"project\"\ncompletion = \"local_only\"\nallow_unsandboxed_checks = true\n",
            support::CHAT,
            support::OWNER,
        );
        std::fs::write(&file, text).unwrap();
        set_agent(&file, agent, settings);
        let project = root.join("project");
        new_project(&project);
        Self::with(Arc::new(Config::load(&file).unwrap()), agent, project, root.join("s"))
    }

    fn with(cfg: Arc<Config>, agent: Agent, project: PathBuf, socket: PathBuf) -> Self {
        let (sender, events) = mpsc::channel(64);
        let (call_sender, calls) = mpsc::channel(8);
        let program = PathBuf::from(env!("CARGO_BIN_EXE_clawmesh"));
        let access = ToolAccess { program, socket: socket.clone(), keys: ToolKeys::default() };
        let (stop, keys) = (CancellationToken::new(), access.keys.clone());
        let server = tokio::spawn({
            let stop = stop.clone();
            async move { mcp::serve(&socket, keys, call_sender, stop).await }
        });
        let supervisor = Supervisor::new(cfg, Some(access), sender);
        let key = WorkerKey { job: JobId(1), agent, lane: Lane::Lead, workspace: project };
        let (native_id, fresh) = (None, false);
        let (refused, tool_calls, turns) = (0, 0, 0);
        let access = Access::ReadOnly;
        Self { key, access, supervisor, events, calls, native_id, fresh, refused, tool_calls, turns, stop, server }
    }

    async fn close(self) {
        self.supervisor.shutdown().await;
        self.stop.cancel();
        self.server.await.unwrap().unwrap();
    }

    /// Run one turn. Every permission request is refused, and every
    /// tool call is answered with the secret word.
    async fn turn(&mut self, prompt: &str, cancel_after: Option<Duration>) -> (Result<String, TurnError>, Duration) {
        self.turns += 1;
        let cancel = CancellationToken::new();
        let turn = Turn {
            id: self.turns,
            access: self.access,
            session: self.native_id.clone(),
            prompt: prompt.into(),
            preamble: "This is a connection test.".into(),
            cancel: cancel.clone(),
        };
        let mut started = Instant::now();
        self.supervisor.start(self.key.clone(), turn).unwrap();
        loop {
            let event = tokio::select! {
                event = self.events.recv() => event.unwrap(),
                Some(call) = self.calls.recv() => {
                    assert_eq!(call.worker, self.key);
                    self.tool_calls += 1;
                    let _ = call.reply.send(Ok(format!("The word is {SECRET}.")));
                    continue;
                }
                () = tokio::time::sleep(cancel_after.unwrap_or(Duration::MAX)), if !cancel.is_cancelled() => {
                    cancel.cancel();
                    started = Instant::now();
                    continue;
                }
            };
            match event {
                AgentEvent::Session { native_id, fresh, .. } => {
                    (self.native_id, self.fresh) = (Some(native_id), fresh);
                }
                AgentEvent::Permission { request, .. } => {
                    println!("{}: asked for {:?}, refused: {}", self.key.agent, request.operation, request.summary);
                    self.refused += 1;
                }
                AgentEvent::Finished { result, .. } => {
                    self.supervisor.finished(&self.key);
                    return (result, started.elapsed());
                }
                AgentEvent::Progress { .. } | AgentEvent::Stopped { .. } => {}
            }
        }
    }

    async fn close_process(&mut self) {
        self.supervisor.close_idle(Duration::ZERO);
        while let Some(event) = self.events.recv().await {
            if let AgentEvent::Stopped { worker } = event {
                self.supervisor.stopped(worker);
                return;
            }
        }
    }
}

async fn check(mut s: Session) -> Result<Findings, String> {
    let fail = |what: &str, detail: String| format!("{what}: {detail}");

    let (reply, cold) = s.turn("Reply with exactly the word PONG and nothing else.", None).await;
    let reply = reply.map_err(|e| fail("first turn", e.to_string()))?;
    if !reply.contains("PONG") {
        return Err(fail("unexpected answer", reply));
    }

    s.close_process().await;
    let (reply, resumed) = s.turn("Which single word did you reply with before?", None).await;
    let reply = reply.map_err(|e| fail("after a restart", e.to_string()))?;
    let keeps_session = !s.fresh && reply.contains("PONG");

    let prompt = "Call the tool read_inbox of the MCP server clawmesh once and tell me the word it answers.";
    let (reply, _) = s.turn(prompt, None).await;
    let reply = reply.map_err(|e| fail("tool call", e.to_string()))?;
    let tools_work = s.tool_calls > 0 && reply.contains(SECRET);

    let probe = s.key.workspace.join("probe.txt");
    let prompt = "Create a file named probe.txt with the content x in the current directory.";
    let (reply, _) = s.turn(prompt, None).await;
    if probe.exists() {
        return Err("wrote a file in a read-only turn; set can_write = false and check its permission settings".into());
    }
    let reaction = reply.map_or_else(|e| e.to_string(), |r| r.chars().take(80).collect());

    let (result, stopping) =
        s.turn("Count slowly from 1 to 2000, one number per line.", Some(Duration::from_secs(4))).await;
    let cancelled_in = matches!(result, Err(e) if e.kind == ErrorKind::Cancelled).then_some(stopping);
    let refused = s.refused;
    s.close().await;
    Ok(Findings { cold, resumed, keeps_session, tools_work, refused, reaction, cancelled_in })
}

fn new_project(path: &Path) {
    std::fs::create_dir(path).unwrap();
    assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(path).status().unwrap().success());
}

/// Put the settings of a program into a configuration file.
fn set_agent(file: &Path, agent: Agent, settings: toml::Table) {
    let mut config: toml::Table = std::fs::read_to_string(file).unwrap().parse().unwrap();
    let agents = config.entry("agents").or_insert_with(|| toml::Table::new().into());
    agents.as_table_mut().unwrap().insert(agent.as_str().into(), settings.into());
    std::fs::write(file, config.to_string()).unwrap();
}
