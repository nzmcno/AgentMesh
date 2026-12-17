//! The real agent programs with your accounts. It uses about five turns of each
//! plan, works in an empty temporary project, and touches neither Telegram nor
//! GitHub:
//!
//!     CLAWMESH_LIVE_CONFIG=config.toml cargo test --test e2e accounts -- --ignored --nocapture
//!
//! CLAWMESH_LIVE_AGENTS=codex,opencode limits it to some agents.

use crate::{Session, check, new_project};
use clawmesh::config::Config;
use clawmesh::domain::Agent;
use std::path::Path;
use std::sync::Arc;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "uses your agent accounts"]
async fn real_agents_answer_resume_use_tools_stay_read_only_and_stop() {
    let path = std::env::var("CLAWMESH_LIVE_CONFIG").expect("set CLAWMESH_LIVE_CONFIG to your config file");
    let cfg = Arc::new(Config::load(Path::new(&path)).unwrap());
    let only = std::env::var("CLAWMESH_LIVE_AGENTS").ok();
    let dir = tempfile::Builder::new().prefix("cm").tempdir_in("/tmp").unwrap();
    // All at once, as in the service.
    let mut checks = tokio::task::JoinSet::new();
    for agent in Agent::ALL {
        let is_wanted = only.as_ref().is_none_or(|o| o.split(',').any(|a| a.trim() == agent.as_str()));
        if !is_wanted || !cfg.agents.get(agent).is_some_and(|a| a.enabled) {
            continue;
        }
        let project = dir.path().canonicalize().unwrap().join(agent.as_str());
        new_project(&project);
        let session = Session::with(Arc::clone(&cfg), *agent, project, dir.path().join(format!("{agent}.sock")));
        checks.spawn(async move { (*agent, check(session).await) });
    }
    assert!(!checks.is_empty(), "no agent is enabled");
    let mut failed = Vec::new();
    while let Some(result) = checks.join_next().await {
        let (agent, result) = result.unwrap();
        let problem = match &result {
            Err(e) => Some(e.as_str()),
            Ok(found) if !found.keeps_session => Some("the session did not survive a restart of the process"),
            Ok(found) if !found.tools_work => Some("our tools do not work; set mcp = false"),
            Ok(_) => None,
        };
        println!("{agent}: {} {result:#?}", problem.unwrap_or("ok"));
        if problem.is_some() {
            failed.push(agent.to_string());
        }
    }
    assert!(failed.is_empty(), "failed: {}", failed.join(", "));
}
