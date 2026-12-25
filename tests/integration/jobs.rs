//! The way of a job, from a message to a merge.

use crate::support::{AGENTS, Mesh, OWNER, Setup, wait};
use serde_json::json;
use std::time::Duration;

#[test]
fn a_message_becomes_a_merged_pull_request() {
    let mesh = Mesh::start();
    let job = mesh.job("Write fix.txt\nIt must say fixed.");
    assert_eq!(mesh.telegram.topics()[0].1, "J-00001 | Write fix.txt");
    mesh.post_in(None, &format!("https://t.me/c/1234567890/{}", job.thread));
    let first = mesh.post_in(Some(job.thread), "It must say fixed.").text;
    assert!(first.contains("You approve: the plan, the push, the merge"), "{first}");

    mesh.answer(job, "Approve plan:v1?", "Approve");
    let push = mesh.post_in(Some(job.thread), "Push ");
    assert!(push.text.contains("\n\nWrite fix.txt\n\n"), "{}", push.text);
    assert_eq!(mesh.git("github/demo.git", &["branch", "--list", "job/*"]), "", "pushed without approval");
    mesh.press(&push, "Push");
    let merge = mesh.post_in(Some(job.thread), "Merge pull request 5");
    assert_eq!(mesh.github("pr merge"), 0);
    mesh.press(&merge, "Approve");

    let report = mesh.post_in(Some(job.thread), "Merged as").text;
    assert!(report.contains("nobody reads it") && report.contains("independent"), "{report}");
    assert_eq!(mesh.git("github/demo.git", &["show", "main:fix.txt"]), "fixed");
    assert_eq!(mesh.git("demo", &["status", "--porcelain"]), "", "the owner's own checkout was touched");
    assert_eq!(mesh.git("demo", &["log", "--format=%s", "main"]), "first");

    // Claude plans and reviews the code, Codex reviews the plan and writes.
    assert_eq!(mesh.events("claude", "tool").len(), 3, "{:?}", mesh.events("claude", "tool"));
    assert_eq!(mesh.events("codex", "tool").len(), 2);
    for agent in ["claude", "codex"] {
        assert!(mesh.events(agent, "tool").iter().all(|(_, t)| t["failed"] == false));
        for (_, start) in mesh.events(agent, "start") {
            assert_eq!(start["leaked"], json!([]), "an agent saw the bot token");
        }
    }
    assert!(mesh.events("agy", "start").is_empty() && mesh.events("opencode", "start").is_empty());
    assert!(mesh.events("github", "gh").iter().all(|(_, d)| d["leaked"] == false));
    // Who may write is enforced by the agent's own program as well.
    let boxes: Vec<_> = mesh.events("codex", "sandbox").into_iter().map(|(_, s)| s).collect();
    assert_eq!(boxes, ["read-only", "workspace-write"]);
    // Or they start what the settings of the project name.
    assert!(mesh.events("codex", "trust").iter().all(|(_, level)| level == "untrusted"));
    let sources: Vec<_> = mesh.events("claude", "setting_sources").into_iter().map(|(_, s)| s).collect();
    assert!(!sources.is_empty() && sources.iter().all(|s| *s == json!(["user"])), "{sources:?}");
    let told = mesh.prompts("claude").concat();
    assert!(told.contains("AGENTS.md"), "nobody told it where the conventions are");
    assert!(mesh.events("claude", "mode").iter().all(|(_, m)| m == "plan"));
    assert!(!mesh.log().contains("bot-secret"));
}

#[test]
fn the_next_job_starts_from_what_was_merged() {
    let mesh = Mesh::start();
    let first = mesh.job("Write fix.txt");
    mesh.answer(first, "Approve plan:v1?", "Approve");
    mesh.answer(first, "Push ", "Push");
    mesh.answer(first, "Merge pull request 5", "Approve");
    mesh.post_in(Some(first.thread), "Merged as");
    let second = mesh.job("Look at fix.txt");
    mesh.post_in(Some(second.thread), "Approve plan:v1?");
    assert_eq!(mesh.git("data/work/J-00002/work", &["show", "HEAD:fix.txt"]), "fixed");
    // Nothing that belongs to the owner moved.
    assert_eq!(mesh.git("demo", &["log", "--format=%s", "main"]), "first");
    assert_eq!(mesh.git("demo", &["for-each-ref", "refs/remotes/origin/main", "refs/tags"]), "");
    assert!(!mesh.path("demo/.git/FETCH_HEAD").exists());
}

#[test]
fn the_text_of_a_pull_request_follows_a_repair() {
    let mesh = Mesh::with(Setup::default(), |mesh| mesh.options("github", json!({ "checks": "red" })));
    mesh.rules(
        "codex",
        json!([{ "when": "Repair the problem above.", "do": [
            { "write": { "path": "fix.txt", "text": "now it is fixed\n" } }, { "say": "Repaired." },
        ] }]),
    );
    let job = mesh.job("Write fix.txt");
    mesh.answer(job, "Approve plan:v1?", "Approve");
    let push = mesh.post_in(Some(job.thread), "Push ");
    let text = json!({ "kind": "pr_text", "title": "Repair fix.txt", "body": "The second try." });
    let rule = json!({ "tool": { "name": "report_result", "arguments": text } });
    mesh.rules("claude", json!([{ "when": "kind pr_text", "do": [rule, { "say": "Ready." }] }]));
    mesh.press(&push, "Push");
    mesh.post_in(Some(job.thread), "CI failed: build");
    mesh.options("github", json!({ "checks": "green" }));
    mesh.answer(job, "Repair fix.txt", "Push");
    mesh.post_in(Some(job.thread), "Merge pull request 5");
    let pr: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(mesh.path("github/pr.json")).unwrap()).unwrap();
    assert_eq!(pr["title"], "Repair fix.txt");
    assert!(pr["body"].as_str().unwrap().contains("The second try."), "{pr}");
    assert_eq!(mesh.github("pr create"), 1);
}

#[test]
fn a_supervised_job_goes_through_findings_without_anybody_copying_them() {
    let mesh = Mesh::start();
    let finding = |summary: &str| json!({ "severity": "major", "summary": summary, "evidence": "fix.txt" });
    let report = |arguments: serde_json::Value| json!({ "tool": { "name": "report_result", "arguments": arguments } });
    // Codex reviews the plan and finds something the first time.
    let objection = json!({ "kind": "review", "reviewed": "$REVIEWED", "verdict": "changes_requested",
                            "findings": [finding("The plan does not say how fix.txt is checked")] });
    mesh.rules(
        "codex",
        json!([
            { "when": "kind review", "once": true, "do": [report(objection), { "say": "Not yet." }] },
            { "when": "Repair the problem above.", "do": [
                { "write": { "path": "fix.txt", "text": "fixed, and checked\n" } }, { "say": "Repaired." },
            ] },
        ]),
    );
    // OpenCode, which neither writes nor reviews the code, audits; the first audit finds a gap.
    let gap = json!({ "kind": "audit", "subject": "$SUBJECT", "verdict": "changes_requested",
                      "coverage": [{ "criterion": "AC-1", "status": "gap", "evidence": "nothing reads fix.txt" }],
                      "findings": [finding("No check reads fix.txt")], "verification": "Read the diff." });
    let pass = json!({ "kind": "audit", "subject": "$SUBJECT", "verdict": "approved",
                       "coverage": [{ "criterion": "AC-1", "status": "verified", "evidence": "grep reads fix.txt",
                                      "checks": ["test"] }],
                       "prior_findings": [{ "id": "F-1", "disposition": "fixed", "evidence": "the check greps it" }],
                       "verification": "Read the diff and the check." });
    mesh.rules(
        "opencode",
        json!([
            { "when": "kind audit", "once": true, "do": [report(gap), { "say": "A gap." }] },
            { "when": "kind audit", "do": [report(pass), { "say": "Fine now." }] },
        ]),
    );

    let job = mesh.job("/new --supervised Write fix.txt");
    mesh.post_in(Some(job.thread), "The plan does not say how fix.txt is checked");
    mesh.answer(job, "Approve plan:v2?", "Approve");
    mesh.post_in(Some(job.thread), "OpenCode audits commit");
    mesh.post_in(Some(job.thread), "No check reads fix.txt");
    let push = mesh.post_in(Some(job.thread), "Push ");
    assert!(
        push.text.contains("Quality audit: passed, 1 of 1 criteria verified, by OpenCode (independent)"),
        "{}",
        push.text
    );
    mesh.press(&push, "Push");
    mesh.answer(job, "Merge pull request 5", "Approve");
    let report = mesh.post_in(Some(job.thread), "Merged as").text;
    assert!(report.contains("not assessed"), "{report}");
    assert_eq!(mesh.git("github/demo.git", &["show", "main:fix.txt"]), "fixed, and checked");

    // Nobody carried a finding from one agent to the next: the runtime did.
    let audits = mesh.prompts("opencode");
    assert_eq!(audits.len(), 2, "one audit per commit");
    assert!(audits[1].contains("F-1 [major] No check reads fix.txt"), "{}", audits[1]);
    let claude = mesh.prompts("claude");
    let objection = "The plan does not say how fix.txt is checked";
    assert!(claude.iter().any(|p| p.contains("kind plan") && p.contains(objection)), "the lead saw the plan review");
    let diagnosis = claude.iter().find(|p| p.contains("What has to be repaired")).expect("the lead diagnoses");
    assert!(diagnosis.contains("F-1 [major] No check reads fix.txt"), "{diagnosis}");
    let second_review = claude.iter().filter(|p| p.contains("kind review")).nth(1).expect("a second code review");
    assert!(second_review.contains("Findings of earlier rounds that are still open") && second_review.contains("F-1"));
    let repair = mesh.prompts("codex").into_iter().find(|p| p.contains("Repair the problem above.")).unwrap();
    assert!(repair.contains("F-1 [major] No check reads fix.txt"), "{repair}");
}

#[test]
fn a_local_project_is_never_pushed() {
    let mesh = Mesh::with(Setup { completion: "local_only", ..Setup::default() }, |_| {});
    let job = mesh.job("Write fix.txt");
    mesh.answer(job, "Approve plan:v1?", "Approve");
    mesh.post_in(Some(job.thread), "job/J-00001");
    wait("the job to end", || (mesh.run(&["status", "J-1"]).1.contains("local complete")).then_some(()));
    assert_eq!(mesh.git("demo", &["show", "job/J-00001:fix.txt"]), "fixed");
    assert!(mesh.events("github", "gh").is_empty());
    assert_eq!(mesh.git("github/demo.git", &["branch", "--list"]), "* main");
}

#[test]
fn strangers_have_no_effect() {
    let mesh = Mesh::start();
    mesh.say_as(OWNER + 1, None, "Delete everything");
    mesh.say_as(OWNER + 1, None, "/new Delete everything");
    let job = mesh.job("Write fix.txt");
    let plan = mesh.post_in(Some(job.thread), "Approve plan:v1?");
    mesh.press_as(OWNER + 1, &plan, "Approve");
    mesh.say_as(OWNER + 1, Some(job.thread), "/approve");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(mesh.telegram.topics().len(), 1);
    assert_eq!(mesh.posted("implements"), 0);
    assert!(mesh.telegram.calls("answerCallbackQuery").is_empty());
}

#[test]
fn two_jobs_run_next_to_each_other_and_stay_apart() {
    let mesh = Mesh::start();
    for agent in AGENTS {
        mesh.rules(agent, json!([{ "when": "The owner has written to you", "do": [{ "say": "Understood." }] }]));
    }
    let first = mesh.job("Write fix.txt because of the lighthouse");
    let second = mesh.job("Write fix.txt because of the submarine");
    mesh.say(Some(first.thread), "The keyword is marzipan.");
    mesh.post_in(Some(first.thread), "Understood.");
    for job in [first, second] {
        mesh.answer(job, "Approve plan:v1?", "Approve");
        mesh.post_in(Some(job.thread), "Push ");
    }
    for agent in AGENTS {
        for prompt in mesh.prompts(agent) {
            assert!(!(prompt.contains("lighthouse") && prompt.contains("submarine")), "{prompt}");
            assert!(!prompt.contains("marzipan") || prompt.contains("lighthouse") || !prompt.contains("J-00002"));
        }
    }
    assert!(mesh.telegram.sent().iter().all(|s| s.thread != Some(second.thread) || !s.text.contains("marzipan")));
    // Each has a folder and a branch of its own.
    let heads = mesh.git("demo", &["for-each-ref", "--format=%(refname:short)", "refs/heads/job"]);
    assert_eq!(heads, "job/J-00001\njob/J-00002");
}

#[test]
fn a_second_approval_of_the_same_question_does_nothing() {
    let mesh = Mesh::start();
    let job = mesh.job("Write fix.txt");
    let plan = mesh.answer(job, "Approve plan:v1?", "Approve");
    mesh.press(&plan, "Approve");
    mesh.answer(job, "Push ", "Push");
    mesh.post_in(Some(job.thread), "Merge pull request 5");
    // An old button is not an answer to a later question.
    mesh.press(&plan, "Approve");
    wait("three answers to the first question", || {
        (mesh.telegram.calls("answerCallbackQuery").len() == 4).then_some(())
    });
    assert_eq!(mesh.github("pr merge"), 0);
    assert_eq!(mesh.github("pr create"), 1);
}

#[test]
fn red_ci_never_leads_to_a_merge() {
    let mesh = Mesh::with(Setup { orchestration: "max_repair_rounds = 1", ..Setup::default() }, |mesh| {
        mesh.options("github", json!({ "checks": "red" }));
    });
    let job = mesh.job("Write fix.txt");
    mesh.answer(job, "Approve plan:v1?", "Approve");
    mesh.answer(job, "Push ", "Push");
    mesh.post_in(Some(job.thread), "CI failed: build");
    mesh.event("codex", "prompt", 3);
    wait("the job to stop", || mesh.run(&["status", "J-1"]).1.contains("blocked").then_some(()));
    assert_eq!((mesh.posted("Merge pull request"), mesh.github("pr merge")), (0, 0));
}

#[test]
fn a_failing_check_is_repaired_before_anything_is_pushed() {
    let mesh = Mesh::start();
    mesh.rules(
        "codex",
        json!([{ "when": "Carry out the approved plan.", "do": [
            { "write": { "path": "fix.txt", "text": "broken\n" } }, { "say": "Done, all tests pass!" },
        ] }, { "when": "Repair the problem above.", "do": [
            { "write": { "path": "fix.txt", "text": "now it is fixed\n" } }, { "say": "Repaired." },
        ] }]),
    );
    let job = mesh.job("Write fix.txt");
    mesh.answer(job, "Approve plan:v1?", "Approve");
    let push = mesh.post_in(Some(job.thread), "Push ");
    assert!(push.text.contains("test: passed"), "{}", push.text);
    assert_eq!(mesh.git("demo", &["show", "job/J-00001:fix.txt"]), "now it is fixed");
    assert_eq!(mesh.git("demo", &["rev-list", "--count", "main..job/J-00001"]), "2");
    // Claude has seen both versions.
    let reviews = mesh.prompts("claude").iter().filter(|p| p.contains("and reviewed \"")).count();
    assert_eq!(reviews, 2);
}
