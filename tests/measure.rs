//! Resource measurements of the coordinator with scripted agents:
//!
//!     cargo build --release --example fake_agent
//!     cargo test --release --test measure -- --ignored --nocapture
//!
//! MEASURE_IDLE_SECS (default 300) and MEASURE_ROUNDS (default 1500, four agent
//! turns each) set the length. For a soak test raise both.

mod support;

use serde_json::json;
use std::process::Command;
use std::time::{Duration, Instant};
use support::{AGENTS, Setup, Team, now_ms, wait};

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
    values.sort();
    values[(values.len() - 1) * p / 100]
}

#[test]
#[ignore = "takes minutes"]
fn resources() {
    let mut team = Team::with(Setup { service: "idle_timeout_secs = 2", limits: "", poll_all: false }, |_| {});
    let binary = std::fs::metadata(env!("CARGO_BIN_EXE_team")).unwrap().len();
    println!("binary: {:.1} MB", binary as f64 / 1e6);
    team.stop();
    let mut starts: Vec<u64> = (0..10)
        .map(|_| {
            let started = Instant::now();
            team.launch();
            let took = u64::try_from(started.elapsed().as_millis()).unwrap();
            team.stop();
            took
        })
        .collect();
    println!("start until ready: median {} ms, worst {} ms", percentile(&mut starts, 50), percentile(&mut starts, 100));
    team.launch();
    let pid = team.process.as_ref().unwrap().id();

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

    let rounds = env("MEASURE_ROUNDS", 1500);
    for agent in AGENTS {
        team.rules(agent, json!([{ "when": "go", "do": [{ "say": "The lock is fine, see store.rs. ".repeat(12) }] }]));
    }
    team.telegram.take_sent();
    let (mut first, mut all) = (vec![], vec![]);
    let cpu = usage(pid).1;
    let started = Instant::now();
    for round in 1..=rounds {
        let asked = now_ms();
        team.say("@all go");
        wait("four answers", || (team.telegram.sent().len() == 4).then_some(()));
        let sent = team.telegram.take_sent();
        first.push(sent[0].at - asked);
        all.push(sent[3].at - asked);
        if round % (rounds / 10).max(1) == 0 {
            println!("after {:>6} turns: {:.1} MB", round * 4, usage(pid).0);
        }
    }
    let (took, turns) = (started.elapsed().as_secs_f64(), rounds * 4);
    println!(
        "{turns} turns in {took:.0} s, coordinator CPU per turn {:.2} ms",
        (usage(pid).1 - cpu) / turns as f64 * 1000.0
    );
    println!(
        "message to first answer, including the scripted agent: median {} ms, p95 {} ms; to all four: p95 {} ms",
        percentile(&mut first, 50),
        percentile(&mut first, 95),
        percentile(&mut all, 95)
    );
    let size: u64 = ["team.db", "team.db-wal"]
        .iter()
        .filter_map(|f| std::fs::metadata(team.dir.path().join("state").join(f)).ok())
        .map(|m| m.len())
        .sum();
    println!("database: {:.1} MB, {:.2} KB per turn", size as f64 / 1e6, size as f64 / turns as f64 / 1e3);

    for agent in AGENTS {
        team.rules(agent, json!([{ "when": "long", "do": [{ "sleep": 60_000 }] }]));
    }
    let mut stops: Vec<u64> = (1..=20)
        .map(|i| {
            team.say("@all long");
            for agent in AGENTS {
                team.event(agent, "prompt", usize::try_from(rounds).unwrap() + i);
            }
            let asked = now_ms();
            team.say("/stop");
            AGENTS.map(|agent| team.event(agent, "cancel", i).0.saturating_sub(asked)).into_iter().max().unwrap()
        })
        .collect();
    println!(
        "/stop until four agents were told: median {} ms, worst {} ms",
        percentile(&mut stops, 50),
        percentile(&mut stops, 100)
    );

    wait("the agents to be closed", || {
        let out = Command::new("pgrep").args(["-P", &pid.to_string()]).output().unwrap();
        out.stdout.is_empty().then_some(())
    });
    println!("afterwards, all agents closed: {:.1} MB", usage(pid).0);
}
