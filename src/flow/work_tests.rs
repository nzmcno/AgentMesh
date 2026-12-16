//! Rooms, shared work, reports and messages from the computer, with scripted
//! agents and a fake Git.

use super::tests::*;
use super::*;
use crate::config::{Place, Reports};
use std::collections::HashSet;

const INNER: Place = Place { chat_id: -1001234567891, topic_id: None };
const REPORTS: i64 = -1001234567892;

fn with_rooms() -> Sim {
    let mut s = Sim::new("");
    let telegram = &mut Arc::get_mut(&mut s.env.cfg).unwrap().telegram;
    telegram.inner = Some(INNER);
    telegram.reports =
        Some(Reports { chat_id: REPORTS, topic_id: None, schedule: "0 */4 * * *".into(), agent: Some("agy".into()) });
    s
}

fn plan(parts: &[(&str, &str, &[&str])]) -> String {
    let part = |(id, agent, after): &(&str, &str, &[&str])| {
        serde_json::json!({
            "id": id, "agent": agent, "title": format!("title {id}"), "task": format!("task text {id}"), "after": after,
        })
    };
    let parts: Vec<_> = parts.iter().map(part).collect();
    act("This is how we do it.", &serde_json::json!({ "type": "plan_work", "parts": parts }).to_string())
}

fn review(verdict: &str) -> String {
    act("Read it.", &format!(r#"{{"type":"review","verdict":"{verdict}","comments":"off by one"}}"#))
}

/// Answers everything around the parts in the simplest way.
fn usual(kind: Kind, parts: &[(&str, &str, &[&str])]) -> String {
    match kind {
        Kind::SplitRequest => "I would do it like this.".into(),
        Kind::PlanRequest => plan(parts),
        Kind::ReviewRequest => review("approve"),
        _ => "done, tests pass".into(),
    }
}

/// Share out and plan; the turns that follow are those of the parts.
fn planned(s: &mut Sim, command: &str, parts: &[(&str, &str, &[&str])]) {
    s.say(command);
    loop {
        let (info, _) = s.start().unwrap();
        let kind = info.trigger().kind;
        s.flow(|f| f.turn_succeeded(&info, &usual(kind, parts)));
        if kind == Kind::PlanRequest {
            s.git();
            return;
        }
    }
}

fn main_room(s: &Sim) -> Vec<String> {
    s.posts_in("main").into_iter().map(|(who, text)| format!("{who}: {text}")).collect()
}

#[test]
fn the_owner_sees_the_result_and_the_inner_room_the_talk() {
    let mut s = with_rooms();
    s.say("@claude is the lock fair?");
    s.run(|agent, kind, prompt| match (agent, kind) {
        ("claude", Kind::User) => act("I will ask.", r#"{"type":"send_message","to":["codex"],"text":"Is it FIFO?"}"#),
        // Asks somebody else before it answers: none of this is for the owner.
        ("codex", Kind::Question) => {
            assert!(prompt.contains("Your reply goes to the agent that asked"));
            act("Let me check.", r#"{"type":"send_message","to":["agy"],"text":"Which lock is it?"}"#)
        }
        ("agy", Kind::Question) => "The one in store.rs.".into(),
        ("codex", Kind::Answer) => "Then I was wrong.".into(),
        ("claude", Kind::Answer) => "It is unfair.".into(),
        other => panic!("unexpected turn {other:?}"),
    });
    assert_eq!(main_room(&s), ["claude: It is unfair."]);
    let inner: Vec<String> = s.posts_in("inner").into_iter().map(|(who, text)| format!("{who}: {text}")).collect();
    assert_eq!(
        inner,
        [
            "claude: I will ask.",
            "claude: Is it FIFO?",
            "codex: Let me check.",
            "codex: Which lock is it?",
            "agy: The one in store.rs.",
            "codex: Then I was wrong.",
        ]
    );
}

#[test]
fn a_plain_answer_goes_straight_to_the_owner() {
    let mut s = with_rooms();
    s.say("@codex hi");
    s.run(|_, _, _| act("Hello.", r#"{"type":"remember","note":"greets"}"#));
    // Told to ask somebody who is not there: no answer will come, so this is it.
    s.say("@codex ask grok");
    s.run(|_, _, _| act("I asked.", r#"{"type":"send_message","to":["grok"],"text":"Well?"}"#));
    assert_eq!(main_room(&s), ["codex: Hello.", "codex: I asked."]);
}

#[test]
fn a_debate_shows_the_owner_only_the_outcome() {
    let mut s = with_rooms();
    s.say("/debate @claude @codex Which database?");
    s.run(|agent, kind, _| match kind {
        Kind::CritiqueRequest => act("ok", r#"{"type":"prefer","option":"A"}"#),
        Kind::VoteRequest => vote("approve", 1),
        _ => format!("idea of {agent}"),
    });
    let main = main_room(&s);
    assert_eq!(main.len(), 1, "{main:?}");
    assert!(main[0].contains("D1 v1 approved by claude, codex") && main[0].contains("idea of"));
    assert!(s.posts_in("inner").len() > 6);
}

#[test]
fn work_is_shared_out_built_merged_and_checked() {
    let mut s = with_rooms();
    let parts: &[(&str, &str, &[&str])] = &[("1", "codex", &[]), ("2", "claude", &[]), ("3", "agy", &["1"])];
    s.say("/work build the importer");
    let mut order = vec![];
    s.run(|agent, kind, prompt| {
        order.push(format!("{agent} {kind}"));
        match kind {
            Kind::PlanRequest => {
                assert_eq!(prompt.matches("would share it out").count(), 4, "{prompt}");
            }
            Kind::Implement if prompt.contains("task text 3") => {
                assert!(prompt.contains("Finished before, and in this folder already:\n- 1 by codex"), "{prompt}");
            }
            Kind::Implement if prompt.contains("All parts are in this folder") => {
                assert!(prompt.contains("Part 2 by claude, done") && prompt.contains("build the importer"));
                assert!(prompt.contains("owner's phone"));
                return "The importer works, 12 tests pass.".into();
            }
            _ => {}
        }
        usual(kind, parts)
    });
    assert_eq!(
        order[4..],
        [
            "claude plan_request",
            "codex implement",
            "claude implement",
            "agy review_request",
            "codex review_request",
            "agy implement",
            "opencode review_request",
            "claude implement",
        ]
    );
    let main = main_room(&s);
    assert!(main[0].contains("claude, codex, agy, opencode share this out"));
    assert!(main[1].contains("This is how we do it.") && main[1].contains("3. agy: title 3, after 1, review opencode"));
    assert!(main[1].ends_with("Then claude checks the whole."));
    assert!(main.contains(&"claude: The importer works, 12 tests pass.".to_owned()));
    assert!(main.last().unwrap().contains("All 3 parts are done.\nBranch team/"), "{main:#?}");
    assert!(!main.iter().any(|text| text.contains("done, tests pass")), "what helpers report is in the inner room");
    assert_eq!(s.running(), 0);
}

#[test]
fn helpers_work_side_by_side_in_their_own_folders() {
    let mut s = Sim::new("");
    planned(&mut s, "/work @codex @claude do it", &[("1", "codex", &[]), ("2", "claude", &[]), ("3", "codex", &[])]);
    let (one, job_one) = s.start().unwrap();
    let (two, job_two) = s.start().unwrap();
    assert!(s.start().is_none(), "part 3 waits: codex has one helper");
    assert_eq!((one.label().as_str(), two.label().as_str()), ("codex (part 1)", "claude (part 2)"));
    assert_eq!((job_one.workspace, job_two.workspace), (s.folder("-1"), s.folder("-2")));
    assert_eq!((job_one.access, job_two.access), (Access::Write, Access::Write));
    assert!(job_one.preamble.contains("a helper of codex") && job_one.prompt.contains("task text 1"));
    assert!(!job_one.prompt.contains("task text 2"), "it knows the titles of the others, not their tasks");

    s.say("/status");
    assert!(s.posted("3. codex: title 3, waits until the helper of codex is free"));
    s.flow(|f| f.turn_succeeded(&one, "ok"));
    s.flow(|f| f.turn_succeeded(&two, "ok"));
    assert_eq!(s.git(), ["commit 1", "commit 2"]);
    let mut merged = vec![];
    while let Some((info, _)) = s.start() {
        let reply = usual(info.trigger().kind, &[]);
        s.flow(|f| f.turn_succeeded(&info, &reply));
        merged.extend(s.git());
    }
    assert_eq!(merged, ["merge 1", "create 3", "merge 2", "commit 3", "merge 3", "commit final"]);
    assert!(s.posted("All 3 parts are done."));
}

#[test]
fn a_helper_waits_for_an_answer_and_goes_on() {
    let mut s = with_rooms();
    planned(&mut s, "/work @codex @claude do it", &[("1", "codex", &[])]);
    let (helper, _) = s.start().unwrap();
    let ask = act("I need to know the port.", r#"{"type":"send_message","to":["claude","agy"],"text":"Which port?"}"#);
    s.flow(|f| f.turn_succeeded(&helper, &ask));
    assert!(s.git().is_empty(), "nothing is committed while it waits");

    for who in ["agy", "claude"] {
        let (info, job) = s.start().unwrap();
        assert_eq!((info.agent.as_str(), job.access), (who, Access::ReadOnly));
        assert!(job.workspace.ends_with("demo"), "the main agent answers");
        assert!(job.prompt.contains("1. codex: title 1, in progress"), "and knows what is going on: {}", job.prompt);
        s.flow(|f| f.turn_succeeded(&info, &format!("{who} says 8080")));
    }
    let (helper, job) = s.start().unwrap();
    assert_eq!((helper.label().as_str(), helper.messages.len(), job.access), ("codex (part 1)", 2, Access::Write));
    assert!(job.prompt.contains("claude says 8080") && job.prompt.contains("agy says 8080"));
    assert_eq!(job.workspace, s.folder(""), "a single part works on the shared branch");
    s.flow(|f| f.turn_succeeded(&helper, "Uses 8080 now."));
    s.run(|_, kind, _| usual(kind, &[]));

    let main = main_room(&s);
    assert!(main.contains(&"codex: Uses 8080 now.".to_owned()));
    assert!(main.last().unwrap().contains("Done and approved by claude."), "{main:#?}");
    assert!(!main.iter().any(|text| text.contains("port?")));
}

#[test]
fn another_agent_takes_over_after_a_usage_limit() {
    let mut s = Sim::new("");
    planned(&mut s, "/work @codex @claude @agy do it", &[("1", "codex", &[]), ("2", "claude", &["1"])]);
    let (helper, _) = s.start().unwrap();
    s.flow(|f| f.turn_failed(&helper, "hit a usage limit", DeliveryState::Failed));
    assert!(s.posted("codex (part 1) hit a usage limit"));
    assert!(s.posted("claude takes over part 1 from codex."));
    let (helper, job) = s.start().unwrap();
    assert_eq!((helper.agent.as_str(), job.workspace), ("claude", s.folder("-1")), "in the same folder");
    assert!(job.prompt.contains("codex had to give this up") && job.prompt.contains("task text 1"));
    s.flow(|f| f.turn_succeeded(&helper, "ok"));
    s.run(|agent, kind, _| {
        assert!(kind != Kind::ReviewRequest || agent != "claude", "nobody reviews their own work");
        usual(kind, &[])
    });
    assert!(s.posted("All 2 parts are done."));
}

#[test]
fn what_cannot_be_done_ends_the_parts_that_need_it() {
    let mut s = Sim::new("");
    planned(
        &mut s,
        "/work @codex @claude do it",
        &[("1", "codex", &[]), ("2", "claude", &["1"]), ("3", "claude", &[])],
    );
    let mut last = String::new();
    while let Some((info, job)) = s.start() {
        if job.prompt.contains("task text 1") && info.trigger().kind == Kind::Implement {
            s.flow(|f| f.turn_failed(&info, "stopped unexpectedly", DeliveryState::Failed));
        } else {
            last = job.prompt;
            let reply = usual(info.trigger().kind, &[]);
            s.flow(|f| f.turn_succeeded(&info, &reply));
        }
        s.git();
    }
    assert!(last.contains("Part 1 by claude, NOT finished") && last.contains("Part 3 by claude, done"), "{last}");
    assert!(s.posted("Finished with gaps:"));
    assert!(s.posted("2. claude: title 2, failed: not started, because part 1 did not finish"));
    assert_eq!(s.running(), 0);
}

#[test]
fn a_helper_continues_once_after_a_restart() {
    let mut s = Sim::new("");
    planned(&mut s, "/work @codex do it", &[("1", "codex", &[])]);
    for again in [true, false] {
        s.start().unwrap();
        s.flow(|f| f.recover());
        assert_eq!(s.running() == 1, again);
    }
    let (_, _, prompt) = s.prompts.last().unwrap();
    assert!(prompt.contains("The service was restarted while you worked"));
    assert!(s.posted("Stopped: codex was interrupted by a restart"));
}

#[test]
fn git_jobs_lost_in_a_restart_are_repeated_once_each() {
    let mut s = Sim::new("");
    planned(&mut s, "/work @codex @claude do it", &[("1", "codex", &[]), ("2", "claude", &[])]);
    let (one, _) = s.start().unwrap();
    s.flow(|f| f.turn_succeeded(&one, "ok"));
    s.start().unwrap();
    s.effects.clear(); // the crash
    s.flow(|f| f.recover());
    assert_eq!(s.git(), ["commit 1"]);
    s.run(|_, kind, _| usual(kind, &[]));
    assert!(s.posted("All 2 parts are done."));

    s.say("/implement @codex again");
    s.effects.clear();
    s.flow(|f| f.recover());
    assert_eq!(s.git(), ["create shared"]);
}

#[test]
fn a_conflict_goes_back_to_the_helper_of_the_later_part() {
    let mut s = Sim::new("");
    planned(&mut s, "/work @codex @claude do it", &[("1", "codex", &[]), ("2", "claude", &[])]);
    let branch = |s: &Sim, part| s.folder(part).strip_prefix("/w").unwrap().to_string_lossy().into_owned();
    s.conflicts.insert(branch(&s, "-2"));
    let mut solved = 0;
    s.run(|agent, kind, prompt| {
        if prompt.contains("Solve the conflicts") {
            assert!(agent == "claude" && kind == Kind::Implement && prompt.contains("a.rs"));
            solved += 1;
        }
        usual(kind, &[])
    });
    assert_eq!(solved, 1);
    assert!(s.posted("Part 2 conflicts with the others in a.rs.") && s.posted("All 2 parts are done."));
}

#[test]
fn an_unusable_plan_may_be_corrected_once() {
    for (second, outcome) in [("codex", "Done and approved by claude."), ("grok", "the plan of codex cannot be used")] {
        let mut s = Sim::new("");
        s.say("/work @codex @claude do it");
        let mut plans = 0;
        s.run(|_, kind, prompt| match kind {
            Kind::PlanRequest => {
                plans += 1;
                assert_eq!(prompt.contains("cannot be used: \"grok\" does not take part"), plans == 2);
                plan(&[("1", if plans == 1 { "grok" } else { second }, &[])])
            }
            _ => usual(kind, &[]),
        });
        assert!(s.posted(outcome), "{:#?}", s.posts());
        assert_eq!((plans, s.running()), (2, 0));
    }
}

#[test]
fn whoever_cannot_answer_is_left_out() {
    let mut s = Sim::new("");
    s.say("/work @claude @codex @agy do it");
    while let Some((info, job)) = s.start() {
        if info.agent == "claude" {
            s.flow(|f| f.turn_failed(&info, "needs you to sign in on the host", DeliveryState::Failed));
        } else {
            let kind = info.trigger().kind;
            assert!(
                kind != Kind::PlanRequest || info.agent == "codex" && job.prompt.contains("Taking part: codex, agy.")
            );
            s.flow(|f| f.turn_succeeded(&info, &usual(kind, &[("1", "agy", &[])])));
        }
        s.git();
    }
    assert!(s.posted("Done and approved by codex."), "{:#?}", s.posts());
}

#[test]
fn one_agent_alone_plans_and_builds() {
    let mut s = Sim::new("");
    s.env.available = vec!["codex".into()];
    s.say("/work do it");
    s.run(|_, kind, _| usual(kind, &[("1", "codex", &[]), ("2", "codex", &[])]));
    let kinds: Vec<Kind> = s.turns.iter().map(|(_, kind)| *kind).collect();
    assert_eq!(kinds, [Kind::PlanRequest, Kind::Implement, Kind::Implement, Kind::Implement]);
    assert!(s.posted("All 2 parts are done."));
}

#[test]
fn an_agent_has_one_helper_in_a_project() {
    let mut s = Sim::new("");
    planned(&mut s, "/work @codex first", &[("1", "codex", &[])]);
    let (first, _) = s.start().unwrap();
    planned(&mut s, "/work @codex second", &[("1", "codex", &[])]);
    assert!(s.start().is_none());
    s.flow(|f| f.tick(0));
    assert!(s.start().is_none(), "the helper is still busy with the first task");
    s.flow(|f| f.turn_succeeded(&first, "ok"));
    s.git();
    s.flow(|f| f.tick(0));
    let (second, job) = s.start().unwrap();
    assert_ne!(second.root_id, first.root_id);
    assert!(job.prompt.contains("second"));
}

#[test]
fn the_owner_can_talk_while_helpers_work() {
    let mut s = with_rooms();
    planned(&mut s, "/work @codex @claude do it", &[("1", "codex", &[]), ("2", "claude", &["1"])]);
    let (helper, _) = s.start().unwrap();
    s.say("how is it going?");
    let (info, job) = s.start().unwrap();
    assert_eq!((info.label().as_str(), job.access), ("codex", Access::ReadOnly), "the lead, in its main session");
    assert!(job.workspace.ends_with("demo") && job.prompt.contains("2. claude: title 2, waits for part 1"));
    s.flow(|f| f.turn_succeeded(&info, "Part 1 is being written."));
    assert_eq!(main_room(&s).last().unwrap(), "codex: Part 1 is being written.");

    // A reply to a message of the work is meant for the work.
    let sql = "SELECT id FROM messages WHERE kind = 'plan'";
    let of_plan: String = s.c.query_row(sql, [], |r| r.get(0)).unwrap();
    store::record_post(&s.c, CHAT, 4711, &of_plan).unwrap();
    let mut m = s.inbound("no new dependencies please");
    m.reply_to = Some(4711);
    s.flow(|f| f.owner_message(&m, ""));
    assert!(s.start().is_none() && s.posted("Added to the running task"));
    s.flow(|f| f.turn_succeeded(&helper, "ok"));
    s.git();
    let (_, job) = s.start().unwrap();
    assert!(job.prompt.contains("- no new dependencies please"));
}

#[test]
fn a_reply_with_work_builds_what_was_proposed() {
    let mut s = Sim::new("");
    s.say("@claude what should we do about the lock?");
    s.run(|_, _, _| "Replace it with a queue.".into());
    let sql = "SELECT id FROM messages WHERE sender = 'claude'";
    let id: String = s.c.query_row(sql, [], |r| r.get(0)).unwrap();
    store::record_post(&s.c, CHAT, 99, &id).unwrap();
    let mut m = s.inbound("/work @codex");
    m.reply_to = Some(99);
    s.flow(|f| f.owner_message(&m, ""));
    let (info, job) = s.start().unwrap();
    assert_eq!((info.agent.as_str(), info.trigger().kind), ("codex", Kind::PlanRequest));
    assert!(job.prompt.contains("Write the plan for this goal:\nReplace it with a queue."));
}

#[test]
fn helpers_cannot_start_anything() {
    let mut s = Sim::new("");
    planned(&mut s, "/work @codex do it", &[("1", "codex", &[])]);
    let (helper, _) = s.start().unwrap();
    let more = r#"{"type":"delegate_task","to":"claude","description":"half of it"},
                  {"type":"plan_work","parts":[{"id":"9","agent":"codex","title":"x","task":"y"}]}"#;
    s.flow(|f| f.turn_succeeded(&helper, &act("ok", more)));
    assert!(s.posted("Not done for codex (part 1): a helper can only ask questions."));
    s.git();
    assert!(s.start().is_none());
}

#[test]
fn a_used_up_budget_ends_the_work_and_names_what_there_is() {
    let mut s = Sim::new("[limits]\nwork_turns = 4\n");
    s.say("/work @codex @claude do it");
    s.run(|_, kind, _| usual(kind, &[("1", "codex", &[]), ("2", "claude", &["1"])]));
    assert!(s.posted("turn limit reached after 4 of 4 turns"));
    assert!(s.posted("1. codex: title 1, in review by claude") && s.posted("Work so far: branch team/"));
}

#[test]
fn a_report_comes_every_four_hours_if_there_is_something_to_say() {
    let hour = 3_600_000;
    let mut s = with_rooms();
    let start = now_ms();
    s.flow(|f| f.tick(start));
    s.flow(|f| f.tick(start + 5 * hour));
    assert!(s.start().is_none(), "nothing happened");

    s.say("@codex is it ready?");
    s.run(|_, _, _| "Yes, it is ready.".into());
    let before = s.posts().len();
    s.flow(|f| f.tick(start + 10 * hour));
    s.flow(|f| f.tick(start + 10 * hour));
    s.run(|agent, kind, prompt| {
        assert_eq!((agent, kind), ("agy", Kind::ReportRequest));
        assert!(
            prompt.contains("Done\n• demo: @codex is it ready?") && prompt.contains("Yes, it is ready."),
            "{prompt}"
        );
        "One question was answered.".into()
    });
    assert_eq!(s.posts().len(), before + 1, "one report, and nothing else");
    let post = store::posts_after(&s.c, store::posts_before_last(&s.c, 1).unwrap()).unwrap().remove(0);
    assert_eq!((post.chat_id, post.kind, post.body.as_str()), (REPORTS, Kind::Report, "One question was answered."));

    s.flow(|f| f.tick(start + 15 * hour));
    assert!(s.start().is_none(), "the report itself is no news");
    s.say("/report");
    assert!(s.posted("Nothing happened since the last report."));
}

#[test]
fn a_report_does_not_depend_on_its_writer() {
    let mut s = with_rooms();
    s.say("@codex hi");
    s.run(|_, _, _| "Hello.".into());
    s.say("/report");
    assert!(s.posted("It comes in the reports room."));
    let (info, _) = s.start().unwrap();
    s.flow(|f| f.turn_failed(&info, "hit a usage limit", DeliveryState::Failed));
    assert!(s.posted("Done\n• demo: @codex hi"));
    assert_eq!(s.running(), 0);

    // Without a room for it, `/report` answers where it was asked.
    let mut s = Sim::new("");
    s.say("@codex hi");
    s.run(|_, _, _| "Hello.".into());
    s.say("/report");
    assert!(s.start().is_none() && s.posted("Done\n• demo: @codex hi"));
}

#[test]
fn work_can_be_started_from_the_computer() {
    let mut s = with_rooms();
    store::add_to_inbox(&s.c, None, "@codex is the build green?").unwrap();
    store::add_to_inbox(&s.c, Some(7), "/status").unwrap();
    s.flow(|f| f.read_inbox(""));
    s.flow(|f| f.read_inbox(""));
    s.run(|_, _, _| "Yes.".into());
    assert_eq!(s.turns, [("codex".to_string(), Kind::User)], "once");
    let main = main_room(&s);
    assert_eq!(main[0], "owner: @codex is the build green?", "it is shown in the chat");
    assert!(main.contains(&"codex: Yes.".to_owned()));
    assert!(main.iter().any(|text| text.contains("Project demo, mode auto")));
    let topics: HashSet<Option<i32>> = store::posts_after(&s.c, 0).unwrap().into_iter().map(|p| p.topic_id).collect();
    assert_eq!(topics, HashSet::from([None, Some(7)]));
}

#[test]
fn finished_parts_are_merged_one_after_the_other() {
    let mut s = Sim::new("");
    planned(&mut s, "/work @codex @claude do it", &[("1", "codex", &[]), ("2", "claude", &[])]);
    let mut turns = vec![s.start().unwrap().0, s.start().unwrap().0];
    for _ in 0..2 {
        for info in std::mem::take(&mut turns) {
            s.flow(|f| f.turn_succeeded(&info, &usual(info.trigger().kind, &[])));
        }
        let merges =
            |e: &&Effect| matches!(e, Effect::Git { job, .. } if matches!(**job, crate::workspace::Job::Merge { .. }));
        if s.effects.iter().filter(merges).count() > 0 {
            assert_eq!(s.effects.len(), 1, "the second waits for the first");
            assert_eq!(s.git(), ["merge 1", "merge 2"]);
            return;
        }
        s.git();
        turns.extend([s.start().unwrap().0, s.start().unwrap().0]);
    }
    panic!("nothing was merged");
}

#[test]
fn the_same_agent_can_answer_as_itself_and_wait_as_a_helper() {
    // The depth limit must not swallow an answer that a helper waits for.
    let mut s = Sim::new("[limits]\nmax_generation = 1\n");
    planned(&mut s, "/work @codex @claude do it", &[("1", "codex", &[]), ("2", "claude", &[])]);
    let (codex, _) = s.start().unwrap();
    let (claude, _) = s.start().unwrap();
    let ask = |who: &str| act("?", &format!(r#"{{"type":"send_message","to":["{who}"],"text":"Which port?"}}"#));
    s.flow(|f| f.turn_succeeded(&codex, &ask("claude")));
    let (answer, _) = s.start().unwrap();
    s.flow(|f| f.turn_succeeded(&answer, "8080"));
    s.flow(|f| f.turn_succeeded(&claude, &ask("codex")));

    // Now codex has an answer for its helper and a question for its main session.
    let (first, job_first) = s.start().unwrap();
    let (second, job_second) = s.start().unwrap();
    assert_eq!((first.label().as_str(), second.label().as_str()), ("codex (part 1)", "codex"));
    assert_eq!((job_first.access, job_second.access), (Access::Write, Access::ReadOnly));
    assert!(job_first.prompt.contains("8080") && job_first.workspace != job_second.workspace);
}

#[test]
fn a_reviewer_does_not_replace_a_missing_writer() {
    let mut s = Sim::new("");
    s.env.available.retain(|a| a != "codex");
    s.say("/implement @codex @claude add it");
    assert!(s.posted("Not available on this host: codex") && s.effects.is_empty() && s.running() == 0);
}

fn ask(to: &[&str], text: &str) -> String {
    serde_json::json!({ "type": "send_message", "to": to, "text": text }).to_string()
}

/// The steps of all parts of the only running task.
fn steps(s: &Sim) -> Vec<Step> {
    let root = store::running_roots(&s.c, None).unwrap().pop().unwrap();
    root_data(&root).unwrap().work.unwrap().parts.iter().map(|p| p.step).collect()
}

#[test]
fn a_late_answer_does_not_bring_back_who_gave_up() {
    for after_the_change in [true, false] {
        let mut s = Sim::new("");
        planned(&mut s, "/work @codex @claude @agy do it", &[("1", "codex", &[]), ("2", "claude", &["1"])]);
        let (helper, _) = s.start().unwrap();
        let two = format!("{},{}", ask(&["claude"], "Port?"), ask(&["agy"], "Host?"));
        s.flow(|f| f.turn_succeeded(&helper, &act("Two things.", &two)));
        let (claude, _) = s.start().unwrap();
        let (agy, _) = s.start().unwrap();
        s.flow(|f| f.turn_succeeded(&claude, "8080"));
        let (helper, _) = s.start().unwrap();
        if !after_the_change {
            s.flow(|f| f.turn_succeeded(&agy, "localhost"));
        }
        s.flow(|f| f.turn_failed(&helper, "hit a usage limit", DeliveryState::Failed));
        let (next, job) = s.start().unwrap();
        assert_eq!((next.label().as_str(), job.access), ("claude (part 1)", Access::Write));
        assert!(s.start().is_none(), "codex must not work in this folder any more");

        // Claude does not have to wait for what codex wanted to know.
        s.flow(|f| f.turn_succeeded(&next, "done"));
        assert_eq!(steps(&s)[0], Step::Committing);
        if after_the_change {
            s.flow(|f| f.turn_succeeded(&agy, "localhost"));
        }
        assert!(s.start().is_none());
        assert_eq!(s.git(), ["commit 1"]);
    }
}

#[test]
fn one_restart_counts_once() {
    let mut s = Sim::new("");
    planned(&mut s, "/work @codex @claude @agy do it", &[("1", "codex", &[]), ("2", "claude", &["1"])]);
    let (helper, _) = s.start().unwrap();
    s.flow(|f| f.turn_succeeded(&helper, &act("?", &ask(&["claude", "agy"], "Port?"))));
    for _ in 0..2 {
        let (info, _) = s.start().unwrap();
        s.flow(|f| f.turn_succeeded(&info, "8080"));
    }
    let (helper, _) = s.start().unwrap();
    assert_eq!(helper.messages.len(), 2);
    s.flow(|f| f.recover());
    let (again, job) = s.start().unwrap();
    assert!(again.label() == "codex (part 1)" && job.prompt.contains("The service was restarted"));
    assert!(s.start().is_none() && !s.posted("takes over"));
}

#[test]
fn a_part_is_not_finished_while_its_helper_has_turns_left() {
    let mut s = Sim::new("");
    planned(&mut s, "/work @codex @claude @agy do it", &[("1", "codex", &[]), ("2", "claude", &["1"])]);
    let (helper, _) = s.start().unwrap();
    let two = format!("{},{}", ask(&["claude"], "Port?"), ask(&["agy"], "Host?"));
    s.flow(|f| f.turn_succeeded(&helper, &act("Two things.", &two)));
    let (claude, _) = s.start().unwrap();
    s.start().unwrap();
    s.flow(|f| f.turn_succeeded(&claude, "8080"));
    s.start().unwrap();
    s.flow(|f| f.recover());

    let (first, job) = s.start().unwrap();
    assert!(job.prompt.contains("The service was restarted"));
    s.flow(|f| f.turn_succeeded(&first, "done"));
    assert!(s.git().is_empty() && steps(&s)[0] == Step::Working);
    let (second, job) = s.start().unwrap();
    assert!(job.prompt.contains("agy did not answer"));
    s.flow(|f| f.turn_succeeded(&second, "still done"));
    assert_eq!(s.git(), ["commit 1"]);
    assert!(s.start().is_some_and(|(info, _)| info.label() == "claude (review of part 1)") && s.start().is_none());
}

#[test]
fn a_question_that_reached_nobody_is_not_a_result() {
    let mut s = with_rooms();
    planned(&mut s, "/work @codex @claude do it", &[("1", "codex", &[]), ("2", "claude", &["1"])]);
    for round in 0..2 {
        let (helper, job) = s.start().unwrap();
        assert_eq!(job.prompt.contains("Your message reached nobody"), round == 1);
        s.flow(|f| f.turn_succeeded(&helper, &act("Delete the table?", &ask(&["owner"], "Delete it?"))));
        assert_eq!(s.git().len(), round, "asked again once, then the review decides");
    }
}

#[test]
fn a_part_without_anybody_at_work_goes_to_the_next() {
    let mut s = Sim::new("");
    planned(&mut s, "/work @codex @claude do it", &[("1", "codex", &[]), ("2", "claude", &["1"])]);
    s.flow(|f| f.tick(0));
    let (helper, _) = s.start().unwrap();
    s.flow(|f| f.tick(0));
    assert!(s.start().is_none(), "nothing is missing");
    s.flow(|f| f.turn_failed(&helper, "was cancelled", DeliveryState::Cancelled));
    assert!(s.start().is_none());
    s.flow(|f| f.tick(0));
    assert_eq!(s.start().unwrap().0.label(), "claude (part 1)");
}

#[test]
fn a_restart_does_not_end_the_planning() {
    let mut s = Sim::new("");
    s.say("/work @codex @claude do it");
    let parts: &[(&str, &str, &[&str])] = &[("1", "codex", &[])];
    for kind in [Kind::SplitRequest, Kind::PlanRequest, Kind::ReviewRequest] {
        let mut turns = vec![];
        while let Some((info, _)) = s.start() {
            turns.push(info);
        }
        assert!(turns.iter().all(|t| t.trigger().kind == kind), "{kind}");
        s.flow(|f| f.recover());
        s.effects.clear();
        let again: Vec<TurnInfo> = std::iter::from_fn(|| s.start().map(|(info, _)| info)).collect();
        assert_eq!(again.len(), turns.len(), "{kind}");
        for info in again {
            s.flow(|f| f.turn_succeeded(&info, &usual(kind, parts)));
        }
        s.git();
        if kind == Kind::PlanRequest {
            let (helper, _) = s.start().unwrap();
            s.flow(|f| f.turn_succeeded(&helper, "done"));
            s.git();
        }
    }
    assert!(s.posted("Done and approved by claude.") && !s.posted("interrupted"), "{:#?}", s.posts());
}

#[test]
fn a_withdrawn_permission_counts_after_a_restart() {
    let mut s = Sim::new("");
    planned(&mut s, "/work @codex @claude do it", &[("1", "codex", &[]), ("2", "claude", &["1"])]);
    Arc::get_mut(&mut s.env.cfg).unwrap().agents.get_mut("codex").unwrap().can_write = false;
    let (helper, job) = s.start().unwrap();
    assert_eq!((helper.label().as_str(), job.access), ("claude (part 1)", Access::Write));
    assert!(s.posted("codex (part 1) may no longer change files"));

    s.env.available.retain(|a| a != "claude");
    s.flow(|f| f.recover());
    while let Some((info, job)) = s.start() {
        assert!(info.agent != "claude" && job.access == Access::ReadOnly, "{}", info.label());
        s.flow(|f| f.turn_succeeded(&info, "ok"));
    }
    assert!(s.posted("claude (part 1) is no longer available") && s.posted("Finished with gaps"));

    let mut s = Sim::new("");
    planned(&mut s, "/work @codex do it", &[("1", "codex", &[])]);
    Arc::get_mut(&mut s.env.cfg).unwrap().projects.get_mut("demo").unwrap().writable = false;
    s.flow(|f| f.recover());
    assert!(s.posted("the project is read-only now") && s.start().is_none());
}

#[test]
fn the_owner_gets_an_answer_also_if_the_agents_ask_back() {
    let mut s = with_rooms();
    s.say("@claude is the lock fair?");
    s.run(|agent, kind, prompt| match (agent, kind) {
        ("claude", Kind::User) => act("I will ask.", &ask(&["codex"], "Is it FIFO?")),
        ("codex", Kind::Question) => act("No.", &ask(&["claude"], "Do you see starvation?")),
        ("claude", _) => {
            assert!(prompt.contains("Reply now, to the owner"));
            "It is unfair.".into()
        }
        _ => {
            assert!(prompt.contains("It is unfair.") && prompt.contains("to the agent that asked"));
            "Thanks.".into()
        }
    });
    assert_eq!(main_room(&s), ["claude: It is unfair."]);
}

#[test]
fn the_owner_gets_the_last_word_if_the_exchange_is_cut_off() {
    for already_sent in [false, true] {
        let mut s = with_rooms();
        Arc::get_mut(&mut s.env.cfg).unwrap().limits.max_generation = 1;
        s.say("@claude is the lock fair?");
        let (claude, _) = s.start().unwrap();
        s.flow(|f| f.turn_succeeded(&claude, &act("I think not.", &ask(&["codex"], "Is it FIFO?"))));
        if already_sent {
            s.c.execute("UPDATE deliveries SET state = 'done' WHERE channel = 'telegram'", []).unwrap();
        }
        let (codex, _) = s.start().unwrap();
        s.flow(|f| f.turn_succeeded(&codex, "No."));
        assert!(s.running() == 0 && s.start().is_none());
        assert_eq!(main_room(&s), ["claude: I think not."]);
    }
}
