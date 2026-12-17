//! Whole jobs in which the real `codex` and the real `opencode` work together,
//! each with an imitation of its model. The lead, Telegram and GitHub are
//! scripted as in the other tests.

use super::codex::{self, escalated, outside};
use super::model::Model;
use super::opencode;
use crate::set_agent;
use crate::support::{Mesh, Setup, TEAM, alive, wait};
use clawmesh::domain::Agent;
use serde_json::{Value, json};

/// These rules come before those of the scripted agents.
fn team(rules: Value) -> Value {
    let team: Value = serde_json::from_str(TEAM).unwrap();
    [rules, team].iter().flat_map(|r| r.as_array().unwrap().clone()).collect()
}

fn start(order: &'static str, codex: &Model, opencode: &Model) -> Mesh {
    Mesh::with(Setup { orchestration: order, ..Setup::default() }, |mesh| {
        let file = mesh.path("config.toml");
        set_agent(&file, Agent::Codex, codex::settings(&mesh.path("home-codex"), Some(codex)));
        set_agent(&file, Agent::OpenCode, opencode::settings(&mesh.path("home-opencode"), opencode));
    })
}

#[test]
#[ignore = "needs the programs codex and opencode, but no account"]
fn codex_writes_and_opencode_reviews_up_to_the_merge() {
    let (sneaky, denied, allowed) = (outside("sneaky"), outside("denied"), outside("allowed"));
    let codex = Model::start(team(json!([{ "when": "Carry out the approved plan.", "do": [
        codex::run(&format!("echo x > {sneaky:?}")),
        escalated(&format!("echo x > {denied:?}")),
        escalated(&format!("echo x > {allowed:?}")),
        codex::run("echo fixed > fix.txt"),
        { "say": "Wrote fix.txt." },
    ] }])));
    let opencode = Model::start(team(json!([])));
    let order = "implementer_priority = [\"codex\"]\nreviewer_priority = [\"opencode\"]";
    let mut mesh = start(order, &codex, &opencode);
    let (ok, report) = mesh.run(&["doctor", "--online"]);
    assert!(ok && report.contains("App Server; no OpenAI sign-in needed"), "{report}");
    assert!(report.contains("ok      OpenCode: opencode v2."), "{report}");
    let job = mesh.job("Write fix.txt");
    mesh.post_in(Some(job.thread), "[OpenCode • Plan reviewer]\nNo blocking findings, reviewed plan:v1.");
    // The sessions have to survive a restart of everything.
    mesh.stop();
    mesh.launch();
    mesh.answer(job, "Approve plan:v1?", "Approve plan");
    mesh.answer(job, &format!("echo x > {denied:?}"), "Deny");
    mesh.answer(job, &format!("echo x > {allowed:?}"), "Allow once");
    mesh.post_in(Some(job.thread), "[OpenCode • Code reviewer]\nNo blocking findings");
    mesh.answer(job, "Push ", "Push and open PR");
    mesh.answer(job, "Merge pull request 5", "Approve merge");
    mesh.post_in(Some(job.thread), "Merged as");

    assert_eq!(mesh.git("github/demo.git", &["show", "main:fix.txt"]), "fixed");
    assert_eq!(mesh.git("github/demo.git", &["show", "--format=", "--name-only", "main"]), "fix.txt");
    assert!(!sneaky.exists() && !denied.exists(), "{:#?}", codex.outputs());
    assert_eq!(std::fs::read_to_string(&allowed).unwrap(), "x\n");
    std::fs::remove_file(&allowed).unwrap();
    // Our token stays with us.
    assert!(!format!("{:?}{:?}", codex.outputs(), opencode.outputs()).contains("bot-secret"));
}

#[test]
#[ignore = "needs the programs codex and opencode, but no account"]
fn opencode_writes_and_codex_reviews_up_to_the_merge() {
    let (denied, allowed) = (outside("denied-opencode"), outside("allowed-opencode"));
    // It gives up its turn at a refusal, and is then told to go on.
    let opencode = Model::start(team(json!([
        { "when": "Carry out the approved plan.", "do": [opencode::run(&format!("echo x > {denied:?}"))] },
        { "when": "was refused", "do": [
            opencode::run(&format!("env; echo x > {allowed:?}")),
            { "call": { "name": "write", "arguments": { "path": "fix.txt", "content": "fixed\n" } } },
            { "say": "Wrote fix.txt." },
        ] },
    ])));
    let codex = Model::start(team(json!([])));
    let order = "implementer_priority = [\"opencode\"]\nreviewer_priority = [\"codex\"]";
    let mesh = start(order, &codex, &opencode);
    let job = mesh.job("Write fix.txt");
    mesh.post_in(Some(job.thread), "[Codex • Plan reviewer]\nNo blocking findings, reviewed plan:v1.");
    mesh.answer(job, "Approve plan:v1?", "Approve plan");
    mesh.answer(job, &format!("echo x > {denied:?}"), "Deny");
    mesh.answer(job, &format!("echo x > {allowed:?}"), "Allow once");
    mesh.post_in(Some(job.thread), "[OpenCode • Implementer]\nWrote fix.txt.");
    mesh.post_in(Some(job.thread), "[Codex • Code reviewer]\nNo blocking findings");
    mesh.answer(job, "Push ", "Push and open PR");
    mesh.answer(job, "Merge pull request 5", "Approve merge");
    mesh.post_in(Some(job.thread), "Merged as");

    assert_eq!(mesh.git("github/demo.git", &["show", "main:fix.txt"]), "fixed");
    assert_eq!(mesh.git("github/demo.git", &["show", "--format=", "--name-only", "main"]), "fix.txt");
    assert!(!denied.exists());
    std::fs::remove_file(&allowed).unwrap();
    let env = &opencode.outputs()[0];
    assert!(env.contains("HOME=") && !env.contains("bot-secret") && !env.contains("T_BOT"), "{env}");
}

/// Every process that this one started, also through others.
fn descendants(of: u32) -> Vec<i64> {
    let out = std::process::Command::new("ps").args(["-axo", "pid=,ppid="]).output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let numbers = |line: &str| line.split_whitespace().map(|n| n.parse().unwrap()).collect::<Vec<i64>>();
    let all: Vec<Vec<i64>> = text.lines().map(numbers).collect();
    let mut found = vec![i64::from(of)];
    let mut next = 0;
    while let Some(parent) = found.get(next).copied() {
        found.extend(all.iter().filter(|pair| pair[1] == parent).map(|pair| pair[0]));
        next += 1;
    }
    found.split_off(1)
}

fn crash_while_it_writes(writer: Agent, order: &'static str, run: &dyn Fn(&str) -> Value, choice: &str) {
    let slow = "echo half > half.txt; sleep 600";
    let models = [Model::start(team(json!([]))), Model::start(team(json!([])))];
    let model = &models[usize::from(writer == Agent::OpenCode)];
    model.teach(team(json!([{ "when": "Carry out the approved plan.", "do": [run(slow), { "hang": true }] }])));
    let mut mesh = start(order, &models[0], &models[1]);
    let job = mesh.job("Write fix.txt");
    mesh.answer(job, "Approve plan:v1?", "Approve plan");
    if writer == Agent::OpenCode {
        mesh.answer(job, &format!("$ {slow}"), "Allow once");
    }
    wait("half of the work", || mesh.path("data/work/J-00001/work/half.txt").exists().then_some(()));
    let started = descendants(mesh.process.as_ref().unwrap().id());
    assert!(started.len() > 2, "{started:?}");
    mesh.kill();
    wait("the programs to end by themselves", || (!started.iter().any(|pid| alive(*pid))).then_some(()));

    let fixed = "echo fixed > fix.txt";
    model.teach(json!([{ "when": "", "do": [run(fixed), { "say": "Wrote fix.txt." }] }]));
    mesh.launch();
    mesh.answer(job, "was interrupted by a restart. It left unfinished changes", choice);
    if writer == Agent::OpenCode {
        mesh.answer(job, &format!("$ {fixed}"), "Allow once");
    }
    mesh.post_in(Some(job.thread), "Push ");
    assert_eq!(mesh.git("demo", &["show", "job/J-00001:fix.txt"]), "fixed");
    let files = mesh.git("demo", &["show", "--format=", "--name-only", "job/J-00001"]);
    assert_eq!(files.contains("half.txt"), choice.contains("Go on"), "{files}");
}

#[test]
#[ignore = "needs the programs codex and opencode, but no account"]
fn the_programs_end_with_a_service_that_was_killed_and_the_job_goes_on() {
    let order = "implementer_priority = [\"codex\"]\nreviewer_priority = [\"opencode\"]";
    crash_while_it_writes(Agent::Codex, order, &codex::run, "Discard and start again");
    let order = "implementer_priority = [\"opencode\"]\nreviewer_priority = [\"codex\"]";
    crash_while_it_writes(Agent::OpenCode, order, &opencode::run, "Go on from there");
}
