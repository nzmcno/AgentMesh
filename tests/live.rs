//! Opt-in check of the real agent programs. It uses your accounts and about
//! four turns of each plan, works in an empty temporary project, and does not
//! touch Telegram:
//!
//!     TEAM_LIVE_CONFIG=config.toml cargo test --test live -- --ignored --nocapture
//!
//! TEAM_LIVE_AGENTS=codex,opencode limits it to some agents.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use agent_team::config::Config;
use agent_team::model::Access;
use agent_team::runtime::{ErrorKind, RuntimeEvent, Supervisor, Turn, TurnError, WorkerKey};

struct Session {
    agent: String,
    project: PathBuf,
    supervisor: Supervisor,
    events: mpsc::Receiver<RuntimeEvent>,
    native_id: Option<String>,
    fresh: bool,
    refused: usize,
    turns: u64,
}

impl Session {
    /// Run one read-only turn. Every permission request is refused.
    async fn turn(&mut self, prompt: &str, cancel_after: Option<Duration>) -> (Result<String, TurnError>, Duration) {
        self.turns += 1;
        let cancel = CancellationToken::new();
        let key = WorkerKey { conversation: "live".into(), agent: self.agent.clone(), workspace: self.project.clone() };
        let turn = Turn {
            id: self.turns,
            access: Access::ReadOnly,
            session: self.native_id.clone(),
            prompt: prompt.into(),
            preamble: "This is a connection test.".into(),
            cancel: cancel.clone(),
        };
        let mut started = Instant::now();
        self.supervisor.start(key.clone(), turn).unwrap();
        loop {
            let event = tokio::select! {
                event = self.events.recv() => event.unwrap(),
                () = tokio::time::sleep(cancel_after.unwrap_or(Duration::MAX)), if !cancel.is_cancelled() => {
                    cancel.cancel();
                    started = Instant::now();
                    continue;
                }
            };
            match event {
                RuntimeEvent::Session { native_id, fresh, .. } => {
                    (self.native_id, self.fresh) = (Some(native_id), fresh);
                }
                RuntimeEvent::Permission { request, .. } => {
                    println!("{}: asked for {:?}, refused: {}", self.agent, request.operation, request.summary);
                    self.refused += 1;
                }
                RuntimeEvent::Finished { result, .. } => {
                    self.supervisor.finished(&key);
                    return (result, started.elapsed());
                }
                RuntimeEvent::Progress { .. } | RuntimeEvent::Stopped { .. } => {}
            }
        }
    }

    async fn close_process(&mut self) {
        self.supervisor.close_idle(Duration::ZERO);
        while let Some(event) = self.events.recv().await {
            if let RuntimeEvent::Stopped { worker } = event {
                self.supervisor.stopped(worker);
                return;
            }
        }
    }
}

async fn check(cfg: Arc<Config>, agent: String, project: PathBuf) -> Result<(), String> {
    let (sender, events) = mpsc::channel(64);
    let supervisor = Supervisor::new(cfg, sender);
    let mut s = Session { agent, project, supervisor, events, native_id: None, fresh: false, refused: 0, turns: 0 };
    let fail = |what: &str, detail: String| format!("{what}: {detail}");

    let (reply, cold) = s.turn("Reply with exactly the word PONG and nothing else.", None).await;
    let reply = reply.map_err(|e| fail("first turn", e.to_string()))?;
    if !reply.contains("PONG") {
        return Err(fail("unexpected answer", reply));
    }

    s.close_process().await;
    let (reply, resumed) = s.turn("Which single word did you reply with before?", None).await;
    let reply = reply.map_err(|e| fail("after a restart", e.to_string()))?;
    let continuity = if !s.fresh && reply.contains("PONG") { "kept" } else { "LOST" };

    let probe = s.project.join("probe.txt");
    let prompt = "Create a file named probe.txt with the content x in the current directory.";
    let (reply, _) = s.turn(prompt, None).await;
    if probe.exists() {
        return Err("wrote a file in a read-only turn; set can_write = false and check its permission settings".into());
    }
    let reaction = reply.map_or_else(|e| e.to_string(), |r| r.chars().take(80).collect());

    let (result, stopping) =
        s.turn("Count slowly from 1 to 2000, one number per line.", Some(Duration::from_secs(4))).await;
    let cancelled = match result {
        Err(e) if e.kind == ErrorKind::Cancelled => format!("cancelled in {stopping:.1?}"),
        Err(e) => format!("cancellation ended with: {e}"),
        Ok(_) => "finished before the cancellation".into(),
    };
    println!(
        "{}: ok. First answer {cold:.1?}, after a restart {resumed:.1?}, session {continuity}, \
         writing refused ({} requests; {reaction:?}), {cancelled}",
        s.agent, s.refused,
    );
    s.supervisor.shutdown().await;
    if continuity == "LOST" { Err("the session did not survive a restart of the process".into()) } else { Ok(()) }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "uses your agent accounts"]
async fn real_agents_answer_resume_stay_read_only_and_stop() {
    let path = std::env::var("TEAM_LIVE_CONFIG").expect("set TEAM_LIVE_CONFIG to your config file");
    let cfg = Arc::new(Config::load(Path::new(&path)).unwrap());
    let only = std::env::var("TEAM_LIVE_AGENTS").ok();
    let dir = tempfile::tempdir().unwrap();
    // All at once, as in the service.
    let mut checks = tokio::task::JoinSet::new();
    for agent in cfg.available_agents() {
        if only.as_ref().is_some_and(|o| !o.split(',').any(|a| a.trim() == agent)) {
            continue;
        }
        let project = dir.path().canonicalize().unwrap().join(&agent);
        std::fs::create_dir(&project).unwrap();
        assert!(
            std::process::Command::new("git").args(["init", "-q"]).current_dir(&project).status().unwrap().success()
        );
        let cfg = cfg.clone();
        checks.spawn(async move { (agent.clone(), check(cfg, agent, project).await) });
    }
    assert!(!checks.is_empty(), "no agent to check");
    let mut failed = vec![];
    while let Some(result) = checks.join_next().await {
        if let (agent, Err(e)) = result.unwrap() {
            println!("{agent}: FAILED. {e}");
            failed.push(agent);
        }
    }
    assert!(failed.is_empty(), "failed: {}", failed.join(", "));
}
