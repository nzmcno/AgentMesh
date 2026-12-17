//! Resource measurements of the service with scripted agents:
//!
//!     cargo build --release --example fake_agent
//!     cargo test --release --test measure -- --ignored --nocapture
//!
//! MEASURE_IDLE_SECS (default 300) and MEASURE_JOBS (default 200, each from the
//! message to a reviewed and checked commit, with four agent turns) set the
//! length. For a soak test raise both.

mod support;

use serde_json::json;
use std::process::Command;
use std::time::{Duration, Instant};
use support::{Mesh, Setup, now_ms, wait};

/// In the final report of every job.
const OVER: &str = "nothing was pushed";

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// Resident memory in MB and used CPU seconds of a process.
fn usage(pid: u32) -> (f64, f64) {
    let out = Command::new("ps").args(["-o", "rss=,time=", "-p", &pid.to_string()]).output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let (rss, time) = text.trim().split_once(' ').unwrap();
    let seconds =
        time.trim().replace('-', ":").split(':').fold(0.0, |sum, part| sum * 60.0 + part.parse::<f64>().unwrap());
    (rss.parse::<f64>().unwrap() / 1024.0, seconds)
}

fn percentile(values: &mut [u64], p: usize) -> u64 {
    values.sort_unstable();
    values[(values.len() - 1) * p / 100]
}

#[test]
#[ignore = "takes minutes"]
fn resources() {
    let orchestration = "idle_session_seconds = 2\nmax_job_turns = 10000";
    let security = "require_plan_approval = false\nrequire_push_approval = false";
    let setup = Setup { orchestration, security, completion: "local_only", ..Setup::default() };
    let mut mesh = Mesh::with(setup, |_| {});
    let binary = std::fs::metadata(env!("CARGO_BIN_EXE_clawmesh")).unwrap().len();
    println!("binary: {:.1} MB", binary as f64 / 1e6);
    mesh.stop();
    let mut starts: Vec<u64> = (0..10)
        .map(|_| {
            let started = Instant::now();
            mesh.launch();
            let took = u64::try_from(started.elapsed().as_millis()).unwrap();
            mesh.stop();
            took
        })
        .collect();
    println!("start until ready: median {} ms, worst {} ms", percentile(&mut starts, 50), percentile(&mut starts, 100));
    mesh.launch();
    let pid = mesh.process.as_ref().unwrap().id();

    std::thread::sleep(Duration::from_secs(3));
    let seconds = env("MEASURE_IDLE_SECS", 300);
    let before = usage(pid);
    std::thread::sleep(Duration::from_secs(seconds));
    let after = usage(pid);
    println!(
        "idle for {seconds} s: {:.1} MB, {:.3} % of one core",
        after.0,
        (after.1 - before.1) / seconds as f64 * 100.0
    );

    // Two jobs at a time, from the message to the tested commit.
    let jobs = env("MEASURE_JOBS", 200);
    mesh.telegram.take_sent();
    let cpu = usage(pid).1;
    let started = Instant::now();
    let (mut asked, mut done) = (0, 0);
    while done < jobs {
        while asked < jobs.min(done + 2) {
            mesh.say(None, "Write fix.txt");
            asked += 1;
        }
        std::thread::sleep(Duration::from_millis(5));
        if mesh.posted(OVER) == 0 {
            continue;
        }
        let sent = mesh.telegram.take_sent();
        for _ in sent.iter().filter(|s| s.text.contains(OVER)) {
            done += 1;
            if done % (jobs / 10).max(1) == 0 {
                println!("after {done:>5} jobs: {:.1} MB", usage(pid).0);
            }
        }
    }
    let took = started.elapsed().as_secs_f64();
    println!(
        "{jobs} jobs in {took:.0} s, CPU of the service per job {:.1} ms",
        (usage(pid).1 - cpu) / jobs as f64 * 1000.0
    );
    let files = ["state.sqlite3", "state.sqlite3-wal"].map(|f| mesh.path("data").join(f));
    let size: u64 = files.iter().filter_map(|f| std::fs::metadata(f).ok()).map(|m| m.len()).sum();
    println!("database: {:.1} MB, {:.1} KB per job", size as f64 / 1e6, size as f64 / jobs as f64 / 1e3);
    wait("the agents to be closed", || {
        let out = Command::new("pgrep").args(["-P", &pid.to_string()]).output().unwrap();
        out.stdout.is_empty().then_some(())
    });
    println!("afterwards, all agents closed: {:.1} MB", usage(pid).0);
    delays();
}

fn delays() {
    let mesh = Mesh::with(Setup { orchestration: "max_job_turns = 1000", ..Setup::default() }, |_| {});
    mesh.rules(
        "claude",
        json!([
            { "when": "The owner has written to you", "do": [{ "say": "Understood." }] },
            { "when": "Make the plan", "do": [{ "sleep": 60_000 }] },
        ]),
    );
    let mut stops: Vec<u64> = (1..=20)
        .map(|n| {
            let job = mesh.job("Write fix.txt");
            mesh.event("claude", "prompt", n);
            let asked = now_ms();
            mesh.say(Some(job.thread), "/cancel");
            mesh.event("claude", "cancel", n).0.saturating_sub(asked)
        })
        .collect();
    println!(
        "/cancel until the agent was told: median {} ms, worst {} ms",
        percentile(&mut stops, 50),
        percentile(&mut stops, 100)
    );

    mesh.rules("claude", json!([{ "when": "The owner has written to you", "do": [{ "say": "Understood." }] }]));
    let job = mesh.job("Write fix.txt");
    mesh.post_in(Some(job.thread), "Approve plan:v1?");
    let first = mesh.events("claude", "prompt").len();
    let (mut to_agent, mut to_topic) = (vec![], vec![]);
    for n in 1..=200 {
        mesh.telegram.take_sent();
        let asked = now_ms();
        mesh.say(Some(job.thread), "Is it safe?");
        to_agent.push(mesh.event("claude", "prompt", first + n).0.saturating_sub(asked));
        let ended = mesh.event("claude", "turn_end", first + n).0;
        to_topic.push(mesh.post("Understood.").at.saturating_sub(ended));
    }
    for (name, values) in
        [("message until the agent has it", &mut to_agent), ("answer until it is posted", &mut to_topic)]
    {
        println!("{name}: median {} ms, p95 {} ms", percentile(values, 50), percentile(values, 95));
    }
}
