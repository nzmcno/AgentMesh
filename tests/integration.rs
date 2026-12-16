//! End-to-end scenarios. See `support` for the cast.

mod support;

use serde_json::json;
use std::process::Command;
use std::time::{Duration, Instant};
use support::{CHAT, Failure, INNER, OWNER, REPORTS, Setup, Team, act, alive, message, now_ms, user, wait};

fn git(team: &Team, args: &[&str]) -> String {
    let out = Command::new("git").args(args).current_dir(team.project()).output().unwrap();
    String::from_utf8(out.stdout).unwrap()
}

// ---- routing -----------------------------------------------------------------

#[test]
fn a_message_goes_to_the_named_agent_and_its_own_bot_answers() {
    let team = Team::start();
    team.rules("codex", json!([{ "when": "hello", "do": [{ "say": "hi from codex" }] }]));
    team.rules("claude", json!([{ "when": "hello", "do": [{ "say": "hi from claude" }] }]));
    team.say("@codex hello");
    assert_eq!(team.post("hi from codex").bot, "codex");
    team.say("@my_claude_bot hello");
    assert_eq!(team.post("hi from claude").bot, "claude");

    assert_eq!((team.prompts("codex").len(), team.prompts("claude").len()), (1, 1));
    assert!(team.events("agy", "start").is_empty() && team.events("opencode", "start").is_empty());
    // Read-only is enforced by the runtime, not only requested in the prompt.
    assert_eq!(team.events("codex", "sandbox")[0].1, "read-only");
    assert_eq!(team.events("claude", "mode")[0].1, "plan");
    // Bot tokens are in our environment and must not reach an agent.
    for agent in ["claude", "codex"] {
        assert_eq!(team.events(agent, "start")[0].1["leaked"], json!([]));
    }
    assert!(!team.log().contains("bot-secret"));
}

#[test]
fn agents_ask_each_other_without_telegram_in_between() {
    let team = Team::start();
    let ask = json!([{ "type": "send_message", "to": ["codex"], "text": "is the lock fair?" }]);
    team.rules(
        "claude",
        json!([
            { "when": "no, writers starve", "do": [{ "say": "Then we need a queue." }] },
            { "when": "check the lock", "do": [{ "say": act("Codex knows this.", ask) }] },
        ]),
    );
    team.rules("codex", json!([{ "when": "is the lock fair?", "do": [{ "say": "no, writers starve" }] }]));
    team.say("@claude check the lock");
    team.post("Then we need a queue.");

    let posts: Vec<(String, String)> = team.telegram.sent().into_iter().map(|s| (s.bot, s.text)).collect();
    let text = |i: usize| posts[i].1.as_str();
    let bots: Vec<&str> = posts.iter().map(|p| p.0.as_str()).collect();
    assert_eq!(bots, ["claude", "claude", "codex", "claude"], "{posts:#?}");
    assert_eq!(text(0), "Codex knows this.");
    assert_eq!(text(1), "→ @codex\nis the lock fair?");
    assert_eq!(text(2), "no, writers starve");
    let prompt = &team.prompts("codex")[0];
    assert!(prompt.contains("from=\"claude\"") && prompt.contains("check the lock"));
}

#[test]
fn strangers_and_other_groups_are_ignored() {
    let team = Team::start();
    for (from, chat) in [
        (user(OWNER + 1), CHAT),
        (user(OWNER), CHAT - 1),
        (json!({ "id": OWNER, "is_bot": true, "first_name": "b" }), CHAT),
    ] {
        team.telegram.update(&["claude"], "message", message(5, from, chat, "@codex do something"));
    }
    team.say("@claude are you there?");
    team.post("ok");
    assert!(team.prompts("codex").is_empty());
    assert_eq!(team.telegram.sent().len(), 1, "no answer to strangers either");
}

#[test]
fn several_receiving_bots_still_give_one_turn() {
    let team = Team::with(Setup { poll_all: true, ..Setup::default() }, |_| {});
    team.say("@codex once please");
    team.post("ok");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(team.prompts("codex").len(), 1);
    assert_eq!(team.telegram.sent().len(), 1);
}

#[test]
fn a_disabled_agent_needs_no_bot() {
    let team = Team::with(Setup { ..Setup::default() }, |team| {
        let path = team.dir.path().join("config.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        let text = text.replace("[agents.agy]", "[agents.agy]\nenabled = false").replace("T_agy", "T_missing");
        std::fs::write(path, text).unwrap();
    });
    team.say("@agy hello");
    team.post("Not available on this host: agy");
    team.say("@all hello");
    wait("three answers", || (team.posted("ok") == 3).then_some(()));
    assert!(team.events("agy", "start").is_empty());
}

#[test]
fn every_topic_is_a_separate_conversation() {
    let team = Team::start();
    for topic in [11, 12] {
        let mut m = message(team.telegram.next_id(), user(OWNER), CHAT, &format!("@codex about topic {topic}"));
        m["message_thread_id"] = json!(topic);
        m["is_topic_message"] = json!(true);
        team.telegram.update(&["claude"], "message", m);
        wait("an answer in the topic", || team.telegram.sent().into_iter().find(|s| s.topic == Some(topic)));
    }
    assert_eq!(team.events("codex", "session_new").len(), 2, "topics share a session");
    assert!(!team.prompts("codex")[1].contains("topic 11"), "text leaked from another topic");
}

// ---- concurrency and limits -------------------------------------------------------

#[test]
fn agents_run_in_parallel_but_a_session_has_one_turn_at_a_time() {
    let team = Team::start();
    for agent in ["claude", "codex"] {
        team.rules(agent, json!([{ "when": "work", "do": [{ "sleep": 400 }, { "say": "done" }] }]));
    }
    team.say("@claude @codex work");
    team.event("codex", "prompt", 1);
    team.say("@codex work more");
    team.event("codex", "turn_end", 2);

    let span = |agent: &str, i: usize| (team.events(agent, "prompt")[i].0, team.events(agent, "turn_end")[i].0);
    let (claude, first, second) = (span("claude", 0), span("codex", 0), span("codex", 1));
    assert!(claude.0 < first.1 && first.0 < claude.1, "not parallel: {claude:?} {first:?}");
    assert!(second.0 >= first.1, "overlapping turns in one session: {first:?} {second:?}");
    assert_eq!(team.events("codex", "start").len(), 1, "the process was reused");
}

#[test]
fn a_debate_starts_independently_and_ends_with_a_vote_on_the_final_text() {
    let team = Team::with(Setup { limits: "max_turns = 40", ..Setup::default() }, |_| {});
    let agents = ["claude", "codex", "opencode"];
    for agent in agents {
        team.rules(agent, json!([
            { "when": "Work out your own proposal", "do": [{ "sleep": 300 }, { "say": format!("IDEA-{agent}") }] },
            { "when": "Look for mistakes first", "do": [{ "say": act("B is best", json!([{ "type": "prefer", "option": "B" }])) }] },
            { "when": "Vote on exactly this text", "do": [{ "say": act("fine", json!([
                { "type": "vote", "decision_id": "D1", "version": 1, "choice": "approve", "rationale": "ok" },
            ])) }] },
        ]));
    }
    team.say("/debate @claude @codex @opencode SQLite or files?");
    let result = team.post("D1 v1 approved by claude, codex, opencode");
    assert_eq!(result.bot, "claude", "the coordinator speaks through the receiving bot");

    // Letters are given in order of arrival, so B may be anybody's.
    let chosen = agents.iter().find(|a| result.text.contains(&format!("IDEA-{a}"))).unwrap();
    for agent in agents {
        let prompts = team.prompts(agent);
        assert!(!prompts[0].contains("IDEA-"), "{agent} saw a proposal before making its own");
        for other in agents {
            assert!(prompts[1].contains(&format!("IDEA-{other}")), "{agent} did not see {other}");
        }
        assert!(prompts[2].contains(&format!("IDEA-{chosen}")), "{agent} did not vote on the accepted text");
    }
    let starts: Vec<u64> = agents.iter().map(|a| team.events(a, "prompt")[0].0).collect();
    let ends: Vec<u64> = agents.iter().map(|a| team.events(a, "turn_end")[0].0).collect();
    assert!(starts.iter().max() < ends.iter().min(), "proposals were not written in parallel");
}

#[test]
fn a_chatty_agent_cannot_delay_stop() {
    let team = Team::start();
    team.rules("codex", json!([{ "when": "talk", "do": [{ "flood": 2_000_000 }, { "say": "phew" }] }]));
    team.say("@codex talk");
    team.event("codex", "prompt", 1);
    std::thread::sleep(Duration::from_millis(300));
    let asked = now_ms();
    team.say("/stop");
    let stopped = team.post("Stopped 1 task").at;
    assert!(stopped - asked < 1_500, "took {} ms", stopped - asked);
}

// ---- stopping ------------------------------------------------------------------------

#[test]
fn stop_ends_the_turn_and_everything_the_agent_started() {
    let team = Team::start();
    for agent in ["claude", "codex"] {
        team.rules(agent, json!([{ "when": "build", "do": [{ "child": 1 }, { "sleep": 60_000 }, { "say": "late" }] }]));
    }
    team.say("@claude @codex build");
    let children = ["claude", "codex"].map(|a| team.event(a, "child", 1).1.as_i64().unwrap());
    assert!(children.iter().all(|c| alive(*c)));
    let asked = now_ms();
    team.say("/stop");
    team.post("Stopped 1 task");
    for agent in ["claude", "codex"] {
        let cancelled = team.event(agent, "cancel", 1).0;
        assert!(cancelled - asked < 1_000, "{agent} took {} ms", cancelled - asked);
    }
    for child in children {
        wait("child processes to end", || (!alive(child)).then_some(()));
    }
    assert_eq!(team.posted("late"), 0);

    // The conversation goes on in the same session, in a new process.
    team.say("@codex still there?");
    team.post("ok");
    assert_eq!(team.events("codex", "session_resume")[0].1["known"], true);
}

#[test]
fn an_agent_that_ignores_the_cancellation_is_killed() {
    let team = Team::with(Setup { service: "cancel_grace_secs = 1", ..Setup::default() }, |_| {});
    team.rules("claude", json!([{ "when": "hang", "do": [{ "child": 1 }, { "hang": 1 }] }]));
    team.say("@claude hang");
    let child = team.event("claude", "child", 1).1.as_i64().unwrap();
    team.say("/stop");
    wait("the hung agent to be killed", || (!alive(child)).then_some(()));
    team.rules("claude", json!([]));
    team.say("@claude hello again");
    team.post("ok");
}

#[test]
fn stop_works_while_the_database_is_blocked() {
    let team = Team::start();
    team.rules("codex", json!([{ "when": "build", "do": [{ "sleep": 60_000 }] }]));
    team.say("@codex build");
    team.event("codex", "prompt", 1);

    let db = rusqlite::Connection::open(team.dir.path().join("state/team.db")).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let asked = now_ms();
    team.say("/stop");
    let cancelled = team.event("codex", "cancel", 1).0;
    assert!(cancelled - asked < 500, "took {} ms", cancelled - asked);
    assert_eq!(team.posted("Stopped"), 0, "the database was supposed to be blocked");
    db.execute_batch("COMMIT").unwrap();
    wait("the stop to be confirmed", || {
        (team.posted("Stopped 1 task") + team.posted("Nothing is running") == 1).then_some(())
    });
}

// ---- process lifetime ----------------------------------------------------------------------

#[test]
fn idle_agents_are_closed_and_their_session_continues_later() {
    let team = Team::with(Setup { service: "idle_timeout_secs = 1", ..Setup::default() }, |_| {});
    for agent in ["claude", "codex"] {
        team.say(&format!("@{agent} first"));
        team.event(agent, "turn_end", 1);
        team.event(agent, "eof", 1);
    }
    team.say("@claude @codex second");
    for agent in ["claude", "codex"] {
        team.event(agent, "turn_end", 2);
        assert_eq!(team.events(agent, "start").len(), 2);
        assert_eq!(team.events(agent, "session_new").len(), 1, "{agent} lost its session");
        let prompts = team.prompts(agent);
        assert!(prompts[0].starts_with("You are") && !prompts[1].contains("You are"));
    }
}

#[test]
fn a_lost_session_is_replaced_and_the_owner_is_told() {
    let team = Team::with(Setup { service: "idle_timeout_secs = 1", ..Setup::default() }, |_| {});
    for agent in ["claude", "codex"] {
        team.say(&format!("@{agent} remember the number 4711"));
        team.event(agent, "eof", 1);
        std::fs::remove_file(team.dir.path().join(agent).join("sessions")).unwrap();
        team.say(&format!("@{agent} which number?"));
        team.event(agent, "turn_end", 2);
        team.post(&format!("{agent} could not continue its earlier session"));
        assert!(team.prompts(agent)[1].contains("4711"), "no summary of the chat for {agent}");
    }
}

#[test]
fn a_crash_is_reported_and_not_repeated() {
    let team = Team::start();
    for agent in ["claude", "codex"] {
        team.rules(agent, json!([{ "when": "boom", "do": [{ "crash": "stack overflow in parser" }] }]));
    }
    team.say("@claude boom");
    assert!(team.post("claude stopped unexpectedly").text.contains("stack overflow in parser"));
    team.say("@codex boom");
    assert!(team.post("codex stopped unexpectedly").text.contains("stack overflow in parser"));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!((team.prompts("claude").len(), team.prompts("codex").len()), (1, 1), "a prompt was sent twice");
    team.say("@claude @codex fine now?");
    wait("both answers", || (team.posted("ok") == 2).then_some(()));
}

#[test]
fn provider_errors_and_garbage_are_handled() {
    let team = Team::start();
    let limit = json!({ "code": -32603, "message": "You hit your usage limit, resets at 5pm", "codexErrorInfo": "usageLimitExceeded" });
    for agent in ["claude", "codex"] {
        team.rules(agent, json!([
            { "when": "limit", "do": [{ "fail": limit }] },
            { "when": "noise", "do": [{ "garbage": "Loading plugins..." }, { "garbage": "{\"half\": " }, { "sleep": 200 }, { "say": "clean" }] },
        ]));
        team.say(&format!("@{agent} limit"));
        assert!(team.post(&format!("{agent} hit a usage limit")).text.contains("resets at 5pm"));
    }
    team.say("@codex noise");
    assert_eq!(team.post("clean").bot, "codex");
    team.say("@claude noise");
    wait("claude to survive the noise", || (team.posted("clean") == 2).then_some(()));
    assert_eq!(team.events("claude", "complaint").len(), 2, "an agent is told about lines that are not JSON");
}

#[test]
fn incompatible_and_wrongly_billed_agents_are_refused() {
    let team = Team::with(Setup { ..Setup::default() }, |team| {
        std::fs::write(team.dir.path().join("agy/options.json"), r#"{"version": 2}"#).unwrap();
        std::fs::write(team.dir.path().join("codex/options.json"), r#"{"account": "apiKey"}"#).unwrap();
    });
    team.say("@agy hello");
    assert!(team.post("agy does not support this").text.contains("protocol version 1"));
    team.say("@codex hello");
    team.post("allow_api_key");
    assert!(team.prompts("codex").is_empty(), "a prompt was billed to an API key");
}

#[test]
fn modes_can_also_be_offered_as_a_session_option() {
    let team = Team::with(Setup { ..Setup::default() }, |team| {
        std::fs::write(team.dir.path().join("claude/options.json"), r#"{"mode_option": true}"#).unwrap();
    });
    for n in 1..=2 {
        team.say("@claude hello");
        // Selected for every turn: an agent may leave a mode by itself.
        assert_eq!(team.event("claude", "mode", n).1, "plan");
        team.event("claude", "turn_end", n);
    }
}

#[test]
fn a_refusal_that_ends_the_turn_is_explained() {
    let team = Team::with(Setup { ..Setup::default() }, |team| {
        std::fs::write(team.dir.path().join("opencode/options.json"), r#"{"refusal_ends_turn": true}"#).unwrap();
    });
    team.rules("opencode", json!([{ "when": "edit", "do": [{ "ask": { "kind": "edit", "path": "README" } }] }]));
    team.say("@opencode edit");
    team.post("a request was refused");
    team.say("@opencode hello");
    team.post("ok");
}

// ---- restart ---------------------------------------------------------------------------------

#[test]
fn after_a_kill_the_interrupted_turn_is_reported_and_not_repeated() {
    let mut team = Team::start();
    team.rules("codex", json!([{ "when": "slow", "do": [{ "sleep": 60_000 }, { "say": "late" }] }]));
    team.say("@codex slow");
    team.event("codex", "prompt", 1);
    team.kill();
    let missed = team.say("@claude sent while the service was down");
    assert!(missed > 0);
    team.launch();
    team.post("interrupted");
    team.post("ok");
    assert_eq!(team.prompts("codex").len(), 1, "a prompt may have had effects and must not be repeated");
    assert_eq!(team.prompts("claude").len(), 1);

    // The agent noticed that its parent is gone.
    team.event("codex", "eof", 1);
    team.say("@codex hello");
    wait("codex to answer", || (team.posted("ok") == 2).then_some(()));
    assert_eq!(team.events("codex", "session_resume")[0].1["known"], true);
}

#[test]
fn a_normal_stop_is_quick_and_leaves_no_process_behind() {
    let mut team = Team::start();
    team.rules("claude", json!([{ "when": "slow", "do": [{ "child": 1 }, { "sleep": 60_000 }] }]));
    team.say("@claude slow");
    let child = team.event("claude", "child", 1).1.as_i64().unwrap();
    let took = team.stop();
    assert!(took < Duration::from_secs(3), "{took:?}");
    assert!(!alive(child));
}

#[test]
fn a_second_instance_is_refused() {
    let team = Team::start();
    let out = team.command(&["serve"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("another instance"));
}

// ---- approvals ---------------------------------------------------------------------------------

#[test]
fn an_approval_is_bound_to_the_owner_the_message_and_one_use() {
    let team = Team::start();
    for agent in ["claude", "codex"] {
        team.rules(
            agent,
            json!([{ "when": "run it", "do": [
            { "ask": { "kind": "execute", "command": format!("cargo test -p {agent}") } },
            { "ask": { "kind": "execute", "command": format!("rm -rf {agent}") } },
            { "say": format!("{agent} is through") },
        ] }]),
        );
    }
    for (agent, yes, no) in [("claude", "once", "no"), ("codex", "accept", "decline")] {
        team.say(&format!("@{agent} run it"));
        let first = team.post(&format!("$ cargo test -p {agent}"));
        assert_eq!((first.bot.as_str(), first.buttons.len()), ("claude", 2));

        team.press(OWNER + 1, &first, &first.buttons[0]);
        let other = support::Sent { id: first.id - 1, ..first.clone() };
        team.press(OWNER, &other, &first.buttons[0]);
        std::thread::sleep(Duration::from_millis(200));
        assert!(team.events(agent, "permission").is_empty(), "a wrong press was accepted");

        team.press(OWNER, &first, &first.buttons[0]);
        assert_eq!(team.event(agent, "permission", 1).1, yes);

        // The same button again must not answer the next question.
        let second = team.post(&format!("$ rm -rf {agent}"));
        team.press(OWNER, &first, &first.buttons[0]);
        team.press(OWNER, &second, &first.buttons[0]);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(team.events(agent, "permission").len(), 1, "an approval was replayed");

        team.press(OWNER, &second, &second.buttons[1]);
        assert_eq!(team.event(agent, "permission", 2).1, no);
        team.post(&format!("{agent} is through"));
    }
    wait("the buttons to disappear", || (team.telegram.calls("EditMessageText").len() == 4).then_some(()));
}

#[test]
fn an_unanswered_approval_expires_as_a_refusal() {
    let team = Team::with(Setup { service: "approval_timeout_secs = 1", ..Setup::default() }, |_| {});
    team.rules(
        "claude",
        json!([{ "when": "run", "do": [
        { "ask": { "kind": "execute", "command": "make" } }, { "say": "moved on" },
    ] }]),
    );
    team.say("@claude run");
    let ask = team.post("$ make");
    assert_eq!(team.event("claude", "permission", 1).1, "no");
    team.post("moved on");
    team.press(OWNER, &ask, &ask.buttons[0]);
    wait("the late press to be answered", || {
        team.telegram
            .calls("AnswerCallbackQuery")
            .first()
            .map(|c| assert!(c["text"].as_str().unwrap().contains("no longer open")))
    });
}

#[test]
fn edits_in_a_read_only_turn_are_refused_without_asking() {
    let team = Team::start();
    for (agent, no) in [("claude", "no"), ("codex", "decline")] {
        team.rules(
            agent,
            json!([{ "when": "edit", "do": [
            { "ask": { "kind": "edit", "path": "README" } }, { "say": format!("{agent} asked") },
        ] }]),
        );
        team.say(&format!("@{agent} edit"));
        team.post(&format!("{agent} asked"));
        assert_eq!(team.events(agent, "permission")[0].1, no);
    }
    assert!(team.telegram.sent().iter().all(|s| s.buttons.is_empty()));
}

// ---- writing --------------------------------------------------------------------------------------

#[test]
fn an_implementation_is_reviewed_on_its_own_branch() {
    let team = Team::start();
    // Uncommitted work of the owner, which nobody may touch.
    std::fs::write(team.project().join("README"), "my own edit\n").unwrap();
    // A filter from the repository's settings runs inside our Git commands.
    let seen = team.dir.path().join("git-env");
    git(&team, &["config", "filter.spy.clean", &format!("sh -c 'env >> {}; cat'", seen.display())]);
    std::fs::write(team.project().join(".git/info/attributes"), "*.txt filter=spy\n").unwrap();
    team.rules("codex", json!([
        { "when": "what about zero", "do": [{ "write": { "path": "lib.txt", "text": "v2\n" } }, { "say": "Handled zero." }] },
        { "when": "Do your part", "do": [
            { "ask": { "kind": "edit", "path": "lib.txt" } },
            { "write": { "path": "lib.txt", "text": "v1\n" } },
            { "say": "Added lib.txt." },
        ] },
    ]));
    let review = |verdict: &str, comments: &str| {
        act("Reviewed.", json!([{ "type": "review", "verdict": verdict, "comments": comments }]))
    };
    team.rules(
        "claude",
        json!([
            { "when": "Handled zero", "do": [{ "say": review("approve", "good") }] },
            { "when": "Review the change", "do": [{ "say": review("changes", "what about zero?") }] },
        ]),
    );
    team.say("/implement @codex @claude add lib.txt");
    team.post("Handled zero.");
    wait("the task to end", || team.telegram.sent().into_iter().rev().find(|s| s.text.contains("git merge")));

    assert_eq!(team.events("codex", "permission")[0].1, "accept", "an edit inside the worktree needs no question");
    assert!(team.events("codex", "sandbox").iter().any(|(_, s)| s == "workspace-write"));
    assert_eq!(team.events("claude", "mode")[0].1, "plan", "reviewers cannot write");
    let cwd = team.events("codex", "start")[0].1["cwd"].as_str().unwrap().to_owned();
    assert!(cwd.contains("worktrees"), "{cwd}");

    let env = std::fs::read_to_string(seen).unwrap();
    assert!(env.contains("PATH=") && !env.contains("bot-secret"), "Git got a bot token");
    assert_eq!(std::fs::read_to_string(team.project().join("README")).unwrap(), "my own edit\n");
    assert!(!team.project().join("lib.txt").exists());
    assert_eq!(git(&team, &["log", "--format=%s", "main"]).trim(), "first", "main was changed");
    let branches = git(&team, &["branch", "--list", "--format=%(refname:short)"]);
    let branch = branches.lines().find(|b| *b != "main").unwrap();
    assert_eq!(git(&team, &["show", &format!("{branch}:lib.txt")]), "v2\n");
    assert_eq!(git(&team, &["rev-list", "--count", &format!("main..{branch}")]).trim(), "2");
}

#[test]
fn stopping_waits_for_a_commit_and_the_next_start_goes_on() {
    let mut team = Team::start();
    let begun = team.dir.path().join("commit-begun");
    let slow = format!("sh -c 'touch {}; sleep 1; cat'", begun.display());
    git(&team, &["config", "filter.slow.clean", &slow]);
    std::fs::write(team.project().join(".git/info/attributes"), "*.txt filter=slow\n").unwrap();
    team.rules(
        "codex",
        json!([{ "when": "Do your part", "do": [
            { "write": { "path": "lib.txt", "text": "v1\n" } }, { "say": "Added lib.txt." },
        ] }]),
    );
    let approve = act("Reviewed.", json!([{ "type": "review", "verdict": "approve", "comments": "good" }]));
    team.rules("claude", json!([{ "when": "Review the change", "do": [{ "say": approve }] }]));
    team.say("/implement @codex @claude add lib.txt");
    wait("the commit to begin", || begun.exists().then_some(()));
    team.stop();
    let worktrees = std::fs::read_dir(team.project().join(".git/worktrees")).unwrap();
    for tree in worktrees {
        assert!(!tree.unwrap().path().join("index.lock").exists(), "Git was killed while it was writing");
    }

    team.launch();
    team.post("git merge");
}

// ---- shared work, rooms and the command line --------------------------------------------------------

#[test]
fn work_is_shared_out_and_comes_together_on_one_branch() {
    let team = Team::with(Setup { rooms: true, ..Setup::default() }, |_| {});
    let part = |id: &str, agent: &str, task: &str| json!({ "id": id, "agent": agent, "title": task, "task": task });
    let plan = json!([{ "type": "plan_work", "parts": [
        part("1", "codex", "write the parser"),
        part("2", "opencode", "write the printer"),
    ] }]);
    let both = "Solve the conflicts";
    let write = |path: &str, text: &str| json!({ "write": { "path": path, "text": text } });
    let review = act("Read it.", json!([{ "type": "review", "verdict": "approve", "comments": "good" }]));
    let question = act("One thing.", json!([{ "type": "send_message", "to": ["claude"], "text": "Tabs or spaces?" }]));
    team.rules(
        "claude",
        json!([
            { "when": "Decide on the plan", "do": [{ "say": act("Two parts.", plan) }] },
            { "when": "Say how you would share this out", "do": [{ "say": "Parser and printer." }] },
            { "when": "Tabs or spaces?", "do": [{ "say": "Tabs." }] },
            { "when": "All parts are in this folder", "do": [{ "say": "Both work together." }] },
            { "when": "Review the change", "do": [{ "say": review }] },
        ]),
    );
    team.rules(
        "codex",
        json!([
            { "when": "Say how you would share this out", "do": [{ "say": "As you like." }] },
            { "when": "Review the change", "do": [{ "say": review }] },
            // Both write the same file, so whoever comes second has a conflict.
            { "when": both, "do": [write("shared.txt", "both\n"), { "say": "Put together." }] },
            { "when": "write the parser", "do": [
                write("parser.txt", "p\n"), write("shared.txt", "parser\n"), { "say": "The parser is there." },
            ] },
        ]),
    );
    team.rules(
        "opencode",
        json!([
            { "when": "Say how you would share this out", "do": [{ "say": "As you like." }] },
            { "when": "Review the change", "do": [{ "say": review }] },
            { "when": both, "do": [write("shared.txt", "both\n"), { "say": "Put together." }] },
            { "when": "Tabs.", "do": [
                write("printer.txt", "t\n"), write("shared.txt", "printer\n"), { "say": "The printer is there." },
            ] },
            { "when": "write the printer", "do": [{ "say": question }] },
        ]),
    );
    team.say("/work @claude @codex @opencode a parser and a printer");
    let end = team.post("All 2 parts are done.");

    let sent = team.telegram.sent();
    let place = |needle: &str| sent.iter().find(|s| s.text.contains(needle)).map(|s| (s.chat, s.silent));
    assert_eq!((end.chat, end.silent), (CHAT, false));
    for text in ["1. codex: write the parser, review opencode", "Both work together.", "Part 1 is done (codex)"] {
        assert_eq!(place(text), Some((CHAT, false)), "{text}");
    }
    for text in
        ["Parser and printer.", "[demo, part 2] → @claude\nTabs or spaces?", "The parser is there.", "Put together."]
    {
        assert_eq!(place(text), Some((INNER, true)), "{text}: {sent:#?}");
    }

    let branches = git(&team, &["branch", "--list", "--format=%(refname:short)"]);
    let branches: Vec<&str> = branches.lines().filter(|b| *b != "main").collect();
    assert_eq!(branches.len(), 1, "the branches of the parts are gone: {branches:?}");
    let show = |file: &str| git(&team, &["show", &format!("{}:{file}", branches[0])]);
    assert_eq!(
        (show("parser.txt"), show("printer.txt"), show("shared.txt")),
        ("p\n".into(), "t\n".into(), "both\n".into())
    );
    assert_eq!(git(&team, &["log", "--format=%s", "main"]).trim(), "first", "main was changed");
    assert_eq!(std::fs::read_dir(team.dir.path().join("state/worktrees/demo")).unwrap().count(), 1);
    let folder =
        |agent: &str| team.events(agent, "start").into_iter().map(|(_, d)| d["cwd"].to_string()).collect::<Vec<_>>();
    assert!(
        folder("codex").iter().any(|f| f.ends_with("-1\"")) && folder("opencode").iter().any(|f| f.ends_with("-2\""))
    );

    // What the reporter makes of it.
    // Buttons would not work in its room, so it is never asked for permission.
    team.rules(
        "agy",
        json!([{ "when": "Write the report", "do": [
            { "ask": { "kind": "execute", "command": "make" } }, { "say": "A parser and a printer are ready." },
        ] }]),
    );
    team.say("/report");
    let report = team.post("A parser and a printer are ready.");
    assert_eq!((report.chat, report.bot.as_str(), report.silent), (REPORTS, "agy", false));
    assert!(report.text.starts_with("📋 Report\n"));
    assert_eq!(team.event("agy", "permission", 1).1, "no");
    assert!(team.telegram.sent().iter().all(|s| s.buttons.is_empty()));
}

#[test]
fn the_command_line_starts_work_and_follows_the_rooms() {
    let mut team = Team::start();
    let unknown = format!("{}:{}", 99_887_766, "x".repeat(35));
    let text = format!("All green. \u{1b}[2J 1234:bot-secret-agy {unknown}");
    team.rules("codex", json!([{ "when": "nightly", "do": [{ "say": text }] }]));
    let run = |args: &[&str]| {
        let out = team.command(args).output().unwrap();
        (out.status.success(), String::from_utf8(out.stdout).unwrap() + &String::from_utf8(out.stderr).unwrap())
    };
    assert_eq!(run(&["say", "@codex", "check the nightly build"]), (true, "sent\n".into()));
    assert_eq!(team.post("From your computer:\n@codex check the nightly build").bot, "claude");
    assert_eq!(team.post("All green.").bot, "codex");

    let mut watch = team.command(&["watch"]).stdout(std::process::Stdio::piped()).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    watch.kill().unwrap();
    let seen = String::from_utf8(watch.wait_with_output().unwrap().stdout).unwrap();
    let shown = "main · codex\nAll green. [2J [redacted] [redacted]\n";
    assert!(seen.contains(shown), "no control characters and no tokens: {seen:?}");

    // Nobody is there to take it, and nothing is lost.
    team.stop();
    let out = team.command(&["say", "@codex nightly again"]).output().unwrap();
    assert!(String::from_utf8(out.stdout).unwrap().starts_with("saved;"));
    team.launch();
    team.post("nightly again");
    wait("the second answer", || (team.posted("All green.") == 2).then_some(()));
}

// ---- schedules ---------------------------------------------------------------------------------------

#[test]
fn a_due_schedule_starts_a_task() {
    let team = Team::start();
    team.rules("codex", json!([{ "when": "summarise", "do": [{ "say": "two open issues" }] }]));
    team.say("/schedule add 0 8 * * 1-5 @codex summarise the issues");
    team.post("Schedule 1 added");
    let db = rusqlite::Connection::open(team.dir.path().join("state/team.db")).unwrap();
    db.execute("UPDATE schedules SET next_ms = 1", []).unwrap();
    assert_eq!(team.post("two open issues").bot, "codex");
    let next: i64 = db.query_row("SELECT next_ms FROM schedules", [], |r| r.get(0)).unwrap();
    assert!(u64::try_from(next).unwrap() > now_ms());
}

// ---- Telegram trouble --------------------------------------------------------------------------------

#[test]
fn posts_survive_rate_limits_and_are_never_doubled() {
    let team = Team::start();
    let count = |text: &str| team.posted(text);
    for (i, failure) in [Failure::RetryAfter(1), Failure::DropReply, Failure::Reject].into_iter().enumerate() {
        team.rules("codex", json!([{ "when": "say", "do": [{ "say": format!("answer {i}") }] }]));
        team.telegram.fail_next(failure);
        team.say("@codex say");
        team.event("codex", "turn_end", i + 1);
        if i == 0 {
            team.post("answer 0");
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    assert_eq!((count("answer 0"), count("answer 1"), count("answer 2")), (1, 1, 0));
    team.say("/status");
    team.post("2 message(s) may not have reached Telegram");
    assert!(team.log().contains("may or may not have been posted") && team.log().contains("refused a message"));
}

#[test]
fn long_answers_arrive_complete_and_in_order() {
    let team = Team::start();
    let long: String = (0..900).map(|i| format!("line {i}\n")).collect();
    team.rules("codex", json!([{ "when": "long", "do": [{ "say": long }] }]));
    team.say("@codex long");
    team.post("line 899");
    let parts: Vec<String> = team.telegram.sent().into_iter().map(|s| s.text).collect();
    assert!(parts.len() > 1);
    assert_eq!(parts.join("\n"), long.trim());
}

// ---- command line --------------------------------------------------------------------------------------

#[test]
fn doctor_and_backup_work_next_to_a_running_service() {
    let team = Team::start();
    team.say("@codex hello");
    team.post("ok");
    let out = team.command(&["doctor", "--account"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    for part in ["fake-agent 1.2.3", "ACP v1, session continuity: resume", "ChatGPT sign-in, plan plus"] {
        assert!(text.contains(part), "{part} is missing in\n{text}");
    }
    assert!(!text.contains("bot-secret"));
    assert_eq!(team.prompts("codex").len(), 1, "doctor sent a prompt");

    let target = team.dir.path().join("copy.db");
    assert!(team.command(&["backup", target.to_str().unwrap()]).status().unwrap().success());
    let copy = rusqlite::Connection::open(&target).unwrap();
    let n: i64 = copy.query_row("SELECT count(*) FROM messages", [], |r| r.get(0)).unwrap();
    assert!(n >= 2);
    assert!(!team.command(&["backup", target.to_str().unwrap()]).status().unwrap().success(), "overwrote a file");
}

#[test]
fn the_service_is_ready_quickly_and_adds_little_delay() {
    let mut team = Team::start();
    team.stop();
    let started = Instant::now();
    team.launch();
    let startup = started.elapsed();
    team.say("@codex warm up");
    team.event("codex", "turn_end", 1);
    let mut delays: Vec<u64> = (2..22)
        .map(|i| {
            let asked = now_ms();
            team.say("@codex again");
            let (answered, prompt) = (team.event("codex", "turn_end", i).0, team.events("codex", "prompt")[i - 1].0);
            let posted = wait("the post", || team.telegram.sent().get(i - 1).map(|s| s.at));
            (prompt - asked) + (posted - answered)
        })
        .collect();
    delays.sort();
    println!("startup {startup:?}, coordinator delay per turn: median {} ms, worst {} ms", delays[10], delays[19]);
    assert!(startup < Duration::from_secs(1), "{startup:?}");
    assert!(delays[18] < 100, "{delays:?}");
}
