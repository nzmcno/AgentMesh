//! Agent processes: sessions, permissions, trouble and talk between agents.

use crate::support::{Mesh, OWNER, Setup, alive, now_ms, wait};
use serde_json::json;
use std::time::Duration;

#[test]
fn the_next_agent_leads_when_one_is_missing_or_at_its_limit() {
    let mesh = Mesh::with(Setup { agents: &["codex", "opencode", "agy"], ..Setup::default() }, |_| {});
    let limit = json!({
        "code": -32603, "message": "You hit your usage limit, resets at 5pm", "codexErrorInfo": "usageLimitExceeded",
    });
    mesh.rules("codex", json!([{ "when": "kind plan", "do": [{ "fail": limit }] }]));
    let job = mesh.job("Write fix.txt");
    mesh.post_in(Some(job.thread), "Codex");
    mesh.answer(job, "Approve plan:v1?", "Approve");
    assert_eq!(mesh.events("opencode", "tool")[0].1["name"], "report_result");
    assert!(mesh.events("claude", "start").is_empty());
    let health = mesh.run(&["status"]).1;
    assert!(health.contains("J-00001"), "{health}");
}

#[test]
fn without_any_agent_the_job_waits_and_says_why() {
    let mesh = Mesh::with(Setup { agents: &["codex"], ..Setup::default() }, |mesh| {
        mesh.options("codex", json!({ "account": "apiKey" }));
    });
    let job = mesh.job("Write fix.txt");
    mesh.post_in(Some(job.thread), "allow_api_key");
    wait("the job to stop", || mesh.run(&["status", "J-1"]).1.contains("blocked").then_some(()));
    assert!(mesh.prompts("codex").is_empty(), "a prompt was billed to an API key");
}

#[test]
fn agents_ask_each_other_and_the_topic_stays_readable() {
    let mesh = Mesh::start();
    let ask = json!({ "name": "delegate_task", "arguments": {
        "target": "opencode", "role": "advisor", "instructions": "Who else reads fix.txt?",
    } });
    let plan = serde_json::from_str::<serde_json::Value>(crate::support::TEAM).unwrap()[0]["do"].clone();
    mesh.rules(
        "claude",
        json!([
            { "when": "Make the plan for this job. ", "do": [{ "say": "never" }] },
            { "when": "You have worked on this before", "do": plan },
            { "when": "kind plan", "do": [{ "tool": ask }, { "say": "I wait for OpenCode." }] },
        ]),
    );
    mesh.rules(
        "opencode",
        json!([{ "when": "Who else reads fix.txt?", "do": [{ "say": format!("Nobody. {}", "long talk ".repeat(200)) }] }]),
    );
    let job = mesh.job("Write fix.txt");
    mesh.post_in(Some(job.thread), "Claude asks OpenCode");
    mesh.post_in(Some(job.thread), "Approve plan:v1?");
    assert!(mesh.prompts("claude")[1].contains("Nobody. long talk"), "the answer did not arrive");
    assert_eq!(mesh.posted("long talk long talk"), 0, "agents' talk is in the topic");
    assert_eq!(mesh.events("claude", "session_new").len(), 1, "the lead lost its context");
}

#[test]
fn a_permission_is_given_once_by_the_owner_for_one_thing() {
    let mesh = Mesh::start();
    mesh.rules(
        "codex",
        json!([{ "when": "Carry out", "do": [
            { "ask": { "kind": "execute", "command": "cargo test" } },
            { "ask": { "kind": "execute", "command": "rm -rf target" } },
            { "write": { "path": "fix.txt", "text": "fixed\n" } }, { "say": "through" },
        ] }]),
    );
    let job = mesh.job("Write fix.txt");
    mesh.answer(job, "Approve plan:v1?", "Approve");
    let first = mesh.post_in(Some(job.thread), "$ cargo test");
    mesh.press_as(OWNER + 1, &first, "Allow");
    std::thread::sleep(Duration::from_millis(300));
    assert!(mesh.events("codex", "permission").is_empty(), "a stranger allowed it");
    mesh.press(&first, "Allow");
    assert_eq!(mesh.event("codex", "permission", 1).1, "accept");
    let second = mesh.post_in(Some(job.thread), "$ rm -rf target");
    mesh.press(&first, "Allow");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(mesh.events("codex", "permission").len(), 1, "an approval was used twice");
    mesh.press(&second, "Deny");
    assert_eq!(mesh.event("codex", "permission", 2).1, "decline");
    mesh.post_in(Some(job.thread), "Push ");
}

#[test]
fn an_agent_cannot_bury_the_owner_in_questions() {
    let mesh = Mesh::start();
    let ask = |command: String| json!({ "kind": "execute", "command": command });
    let many: Vec<_> = (0..8).map(|i| ask(format!("./step {i}"))).collect();
    mesh.rules(
        "codex",
        json!([{ "when": "Carry out", "do": [
            { "ask": ask(format!("echo {}", "x".repeat(9_000))) }, { "ask_at_once": many },
            { "write": { "path": "fix.txt", "text": "fixed\n" } }, { "say": "through" },
        ] }]),
    );
    let job = mesh.job("Write fix.txt");
    mesh.answer(job, "Approve plan:v1?", "Approve");
    mesh.post_in(Some(job.thread), "It was refused.");
    // One that nobody could read, and three more than may wait at once.
    let refused = |n| assert_eq!(mesh.event("codex", "permission", n).1, "decline");
    (1..=4).for_each(refused);
    std::thread::sleep(Duration::from_millis(300));
    let asked = mesh.telegram.sent().into_iter().filter(|s| s.text.contains("$ ./step")).count();
    assert_eq!(asked, 5);
    assert_eq!(mesh.events("codex", "permission").len(), 4);
    mesh.say(Some(job.thread), "/cancel");
    mesh.post_in(Some(job.thread), "Cancelled.");
}

#[test]
fn readers_are_refused_edits_without_a_question() {
    let mesh = Mesh::start();
    let plan = serde_json::from_str::<serde_json::Value>(crate::support::TEAM).unwrap()[0]["do"].clone();
    let mut steps = vec![json!({ "ask": { "kind": "edit", "path": "README" } })];
    steps.extend(plan.as_array().unwrap().clone());
    mesh.rules("claude", json!([{ "when": "kind plan", "do": steps }]));
    let job = mesh.job("Write fix.txt");
    mesh.post_in(Some(job.thread), "Approve plan:v1?");
    assert_eq!(mesh.event("claude", "permission", 1).1, "no");
    assert_eq!(mesh.telegram.sent().iter().filter(|s| !s.buttons.is_empty()).count(), 1);
}

/// OpenCode 2 ends its turn when one request is refused.
#[test]
fn an_agent_that_stops_at_a_refusal_goes_on_without_what_it_asked_for() {
    let order = "implementer_priority = [\"opencode\"]";
    let mesh = Mesh::with(Setup { orchestration: order, ..Setup::default() }, |mesh| {
        for agent in ["opencode", "claude"] {
            mesh.options(agent, json!({ "refusal_ends_turn": true }));
        }
    });
    let ask = json!({ "ask": { "kind": "execute", "command": "make install" } });
    let write = json!({ "write": { "path": "fix.txt", "text": "fixed\n" } });
    mesh.rules(
        "opencode",
        json!([
            { "when": "was refused", "do": [write, { "say": "Done without it." }] },
            { "when": "Carry out the approved plan.", "do": [{ "say": "First this." }, ask] },
        ]),
    );
    let job = mesh.job("Write fix.txt");
    mesh.answer(job, "Approve plan:v1?", "Approve plan");
    mesh.answer(job, "$ make install", "Deny");
    mesh.post_in(Some(job.thread), "[OpenCode • Implementer]\nDone without it.");
    assert_eq!(mesh.prompts("opencode").len(), 2);

    // One that never learns is stopped.
    let edit = json!({ "ask": { "kind": "edit", "path": "README" } });
    mesh.rules("claude", json!([{ "when": "", "do": [edit] }]));
    let before = mesh.prompts("claude").len();
    let job = mesh.job("Another one");
    mesh.post_in(Some(job.thread), "Claude reported an error: it stopped by itself");
    let told: Vec<bool> = mesh.prompts("claude")[before..].iter().map(|p| p.contains("was refused")).collect();
    assert!(told.starts_with(&[false, true, true, true]) && told.get(4) != Some(&true), "{told:?}");
}

#[test]
fn cancel_ends_the_turn_and_everything_the_agent_started() {
    let mesh = Mesh::with(Setup { orchestration: "cancel_grace_seconds = 1", ..Setup::default() }, |_| {});
    mesh.rules("claude", json!([{ "when": "kind plan", "do": [{ "child": 1 }, { "hang": 1 }] }]));
    let job = mesh.job("Write fix.txt");
    let child = mesh.event("claude", "child", 1).1.as_i64().unwrap();
    assert!(alive(child));
    let asked = now_ms();
    mesh.say(Some(job.thread), "/cancel");
    let told = mesh.event("claude", "cancel", 1).0;
    assert!(told - asked < 1_000, "took {} ms", told - asked);
    wait("the stubborn agent to be killed", || (!alive(child)).then_some(()));
    wait("the job to end", || mesh.run(&["status", "J-1"]).1.contains("cancelled").then_some(()));
    assert_eq!(mesh.prompts("claude").len(), 1);
}

#[test]
fn cancel_works_while_the_database_is_busy() {
    let mesh = Mesh::start();
    mesh.rules("claude", json!([{ "when": "kind plan", "do": [{ "sleep": 60_000 }] }]));
    let job = mesh.job("Write fix.txt");
    mesh.event("claude", "prompt", 1);
    let db = mesh.db();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    mesh.say(Some(job.thread), "/cancel");
    std::thread::sleep(Duration::from_millis(700));
    db.execute_batch("COMMIT").unwrap();
    mesh.event("claude", "cancel", 1);
    wait("the job to end", || mesh.run(&["status", "J-1"]).1.contains("cancelled").then_some(()));
}

#[test]
fn idle_agents_are_closed_and_their_session_continues_later() {
    let mesh = Mesh::with(Setup { orchestration: "idle_session_seconds = 1", ..Setup::default() }, |_| {});
    mesh.rules("claude", json!([{ "when": "The owner has written to you", "do": [{ "say": "Understood." }] }]));
    let job = mesh.job("Write fix.txt");
    mesh.post_in(Some(job.thread), "Approve plan:v1?");
    mesh.event("claude", "eof", 1);
    mesh.say(Some(job.thread), "Is it safe?");
    mesh.post_in(Some(job.thread), "Understood.");
    assert_eq!(mesh.events("claude", "start").len(), 2);
    assert_eq!(mesh.events("claude", "session_new").len(), 1);
    assert_eq!(mesh.events("claude", "session_resume")[0].1["known"], true);
    let prompts = mesh.prompts("claude");
    assert!(prompts[0].contains("# Tools of the runtime") && !prompts[1].contains("# Tools of the runtime"));

    // And if the agent has forgotten it, everything needed is told again.
    mesh.event("claude", "eof", 2);
    std::fs::remove_file(mesh.path("claude/sessions")).unwrap();
    mesh.say(Some(job.thread), "And now?");
    let prompt = mesh.event("claude", "prompt", 3).1["text"].as_str().unwrap().to_owned();
    assert!(prompt.contains("# Tools of the runtime") && prompt.contains("Is it safe?"), "{prompt}");
}

#[test]
fn what_a_session_tells_again_is_not_an_answer() {
    let setup = Setup {
        orchestration: "idle_session_seconds = 1\nlead_priority = [\"opencode\"]",
        agents: &["opencode", "codex"],
        ..Setup::default()
    };
    let mesh = Mesh::with(setup, |mesh| mesh.options("opencode", json!({ "replay": 300 })));
    mesh.rules("opencode", json!([{ "when": "The owner has written to you", "do": [{ "say": "Understood." }] }]));
    let job = mesh.job("Write fix.txt");
    mesh.post_in(Some(job.thread), "Approve plan:v1?");
    for (round, question) in ["Is it safe?", "And now?", "Still?"].into_iter().enumerate() {
        mesh.event("opencode", "eof", round + 1);
        mesh.say(Some(job.thread), question);
        let answered = || mesh.telegram.sent().iter().filter(|s| s.text.contains("Understood.")).count() > round;
        wait("the answer", || answered().then_some(()));
    }
    let sent = mesh.telegram.sent();
    assert!(sent.iter().all(|s| !s.text.contains("An old word")), "{sent:?}");
}

#[test]
fn noise_and_other_protocol_versions_do_no_harm() {
    let mesh = Mesh::with(Setup::default(), |mesh| mesh.options("claude", json!({ "version": 2 })));
    let plan = serde_json::from_str::<serde_json::Value>(crate::support::TEAM).unwrap()[0]["do"].clone();
    let mut steps = vec![json!({ "garbage": "Loading plugins..." }), json!({ "garbage": "{\"half\": " })];
    steps.push(json!({ "flood": 5_000 }));
    steps.extend(plan.as_array().unwrap().clone());
    mesh.rules("codex", json!([{ "when": "kind plan", "do": steps }]));
    let job = mesh.job("Write fix.txt");
    mesh.post_in(Some(job.thread), "Approve plan:v1?");
    assert!(mesh.prompts("claude").is_empty());
    assert_eq!(mesh.events("codex", "tool").len(), 1);
}

#[test]
fn an_agent_version_that_is_not_safe_gets_no_prompt() {
    let setup = Setup { orchestration: "lead_priority = [\"opencode\", \"codex\"]", ..Setup::default() };
    let mesh = Mesh::with(setup, |mesh| mesh.options("opencode", json!({ "release": "1.19.4" })));
    let job = mesh.job("Write fix.txt");
    mesh.post_in(Some(job.thread), "version 2 is needed");
    mesh.post_in(Some(job.thread), "Approve plan:v1?");
    assert!(mesh.prompts("opencode").is_empty());
    drop(mesh);

    // It does not say which one it is.
    let setup = Setup { orchestration: "lead_priority = [\"opencode\", \"codex\"]", ..Setup::default() };
    let mesh = Mesh::with(setup, |mesh| mesh.options("opencode", json!({ "release": "" })));
    let job = mesh.job("Write fix.txt");
    mesh.post_in(Some(job.thread), "version 2 is needed");
    mesh.post_in(Some(job.thread), "Approve plan:v1?");
    assert!(mesh.prompts("opencode").is_empty());
}
