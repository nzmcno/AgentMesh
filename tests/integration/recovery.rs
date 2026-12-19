//! Crashes at awkward moments and answers that get lost.

use crate::support::{Failure, Mesh, OWNER, Setup, alive, message, user, wait};
use serde_json::json;
use std::collections::HashSet;
use std::time::{Duration, Instant};

#[test]
fn an_interrupted_writer_is_not_repeated_without_asking() {
    let mut mesh = Mesh::start();
    mesh.rules(
        "codex",
        json!([{ "when": "Carry out", "do": [
            { "write": { "path": "half.txt", "text": "half\n" } }, { "child": 1 }, { "sleep": 60_000 },
        ] }]),
    );
    let job = mesh.job("Write fix.txt");
    mesh.answer(job, "Approve plan:v1?", "Approve");
    mesh.event("codex", "child", 1);
    let before = mesh.prompts("codex").len();
    mesh.kill();
    mesh.launch();
    let question = mesh.post_in(Some(job.thread), "half.txt");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(mesh.prompts("codex").len(), before, "a writer was started again blindly");
    mesh.rules("codex", json!([]));
    mesh.press(&question, "Discard");
    let push = mesh.post_in(Some(job.thread), "Push ");
    assert!(!push.text.contains("half.txt"), "{}", push.text);
    let files = mesh.git("demo", &["ls-tree", "--name-only", "job/J-00001"]);
    assert_eq!(files, "README\nfix.txt");
}

#[test]
fn a_reader_is_simply_repeated_after_a_crash() {
    let mut mesh = Mesh::start();
    mesh.rules("claude", json!([{ "when": "kind plan", "do": [{ "sleep": 60_000 }] }]));
    let job = mesh.job("Write fix.txt");
    mesh.event("claude", "prompt", 1);
    mesh.kill();
    mesh.rules("claude", json!([]));
    mesh.launch();
    mesh.post_in(Some(job.thread), "Approve plan:v1?");
    assert_eq!(mesh.telegram.topics().len(), 1);
}

#[test]
fn a_topic_that_may_exist_is_not_created_twice() {
    let mesh = Mesh::start();
    mesh.telegram.fail_next("createForumTopic", Failure::DropReply);
    let job = mesh.job("Write fix.txt");
    let question = mesh.post_in(None, "did not say whether it created the topic");
    std::thread::sleep(Duration::from_millis(1_500));
    assert_eq!(mesh.telegram.topics().len(), 1, "created again without asking");
    assert!(mesh.prompts("claude").is_empty(), "worked without a place to report to");
    assert!(!question.buttons.is_empty());
    // The owner writes into the topic that is there after all.
    mesh.say(Some(job.thread), "/bind J-1");
    mesh.post_in(Some(job.thread), "Approve plan:v1?");
    assert_eq!(mesh.telegram.topics().len(), 1);
}

#[test]
fn a_deleted_topic_keeps_the_job_until_there_is_another_one() {
    let mesh = Mesh::start();
    let job = mesh.job("Write fix.txt");
    let plan = mesh.post_in(Some(job.thread), "Approve plan:v1?");
    mesh.telegram.delete_topic(job.thread);
    mesh.press(&plan, "Approve");
    let question = mesh.post_in(None, "Its topic is gone");
    // One turn may have started before that was known, but it goes no further.
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!((mesh.posted("Push "), mesh.prompts("claude").len()), (0, 1), "worked on unseen");
    mesh.press(&question, "Create another one");
    let thread = wait("another topic", || mesh.telegram.topics().first().map(|(id, _)| *id));
    mesh.post_in(Some(thread), "Push ");
    assert_eq!(mesh.git("demo", &["show", "job/J-00001:fix.txt"]), "fixed");
}

#[test]
fn a_merge_whose_answer_got_lost_is_looked_up() {
    for lose in ["pr merge", "pr create"] {
        let mesh = Mesh::with(Setup::default(), |mesh| mesh.options("github", json!({ "lose": lose })));
        let job = mesh.job("Write fix.txt");
        mesh.answer(job, "Approve plan:v1?", "Approve");
        mesh.answer(job, "Push ", "Push");
        mesh.answer(job, "Merge pull request 5", "Approve");
        mesh.post_in(Some(job.thread), "Merged as");
        assert_eq!((mesh.github("pr create"), mesh.github("pr merge")), (1, 1), "{lose}");
        assert_eq!(mesh.git("github/demo.git", &["rev-list", "--count", "main"]), "2");
    }
}

#[test]
fn an_update_that_comes_twice_counts_once() {
    let mut mesh = Mesh::start();
    let m = message(mesh.telegram.next_id(), user(OWNER), None, "Write fix.txt");
    let id = mesh.telegram.update("message", m.clone());
    let thread = wait("a topic", || mesh.telegram.topics().first().map(|(id, _)| *id));
    mesh.post_in(Some(thread), "Approve plan:v1?");
    mesh.stop();
    // As after a crash between storing the update and asking for the next one.
    mesh.db().execute("UPDATE ingress SET update_id = update_id", []).unwrap();
    mesh.telegram.repeat(id, "message", m);
    mesh.launch();
    let next = mesh.job("Write fix.txt again");
    mesh.post_in(Some(next.thread), "Approve plan:v1?");
    assert_eq!(mesh.telegram.topics().len(), 2);
}

#[test]
fn an_update_that_cannot_be_stored_is_not_forgotten() {
    let mesh = Mesh::start();
    let full = "CREATE TRIGGER full BEFORE INSERT ON ingress BEGIN SELECT RAISE(ABORT, 'the disk is full'); END";
    mesh.db().execute_batch(full).unwrap();
    mesh.say(None, "Write fix.txt");
    wait("the failure", || mesh.log().contains("was not stored").then_some(()));
    assert!(mesh.telegram.topics().is_empty());
    mesh.db().execute_batch("DROP TRIGGER full").unwrap();
    let thread = wait("a topic", || mesh.telegram.topics().first().map(|(id, _)| *id));
    mesh.post_in(Some(thread), "Approve plan:v1?");
    assert_eq!(mesh.telegram.topics().len(), 1);
}

/// After a week without any update, Telegram goes on counting from anywhere.
#[test]
fn update_numbers_may_start_again_lower() {
    let mut mesh = Mesh::start();
    let job = mesh.job("Write fix.txt");
    mesh.post_in(Some(job.thread), "Approve plan:v1?");
    mesh.stop();
    let m = message(mesh.telegram.next_id(), user(OWNER), None, "Write another one");
    mesh.telegram.repeat(3, "message", m);
    mesh.launch();
    wait("the second topic", || (mesh.telegram.topics().len() == 2).then_some(()));
}

/// With an older copy of the database, or a new one, the folders and branches
/// of later jobs are still there.
#[test]
fn a_number_is_not_used_again_after_a_backup_was_put_back() {
    let mut mesh = Mesh::start();
    let first = mesh.job("Write fix.txt");
    mesh.post_in(Some(first.thread), "Approve plan:v1?");
    mesh.stop();
    for name in ["state.sqlite3", "state.sqlite3-wal", "state.sqlite3-shm"] {
        let _ = std::fs::remove_file(mesh.path("data").join(name));
    }
    mesh.git("demo", &["update-ref", "refs/remotes/origin/job/J-00004", "main"]);
    mesh.launch();
    mesh.job("Write fix.txt");
    assert_eq!(mesh.telegram.topics()[1].1, "J-00005 | Write fix.txt");
}

#[test]
fn a_stop_does_not_wait_for_the_rest_of_a_long_message() {
    let mut mesh = Mesh::start();
    // Telegram counts each of these signs as two.
    let long = format!("Because {}", "🙂🙂🙂 ".repeat(1_000));
    mesh.rules("claude", json!([{ "when": "The owner has written to you", "do": [{ "say": long }] }]));
    let job = mesh.job("Write fix.txt");
    mesh.telegram.fail_next("sendMessage (2)", Failure::RetryAfter(60));
    mesh.say(Some(job.thread), "Why?");
    mesh.post_in(Some(job.thread), "Because 🙂");
    std::thread::sleep(Duration::from_millis(300));
    let took = mesh.stop();
    assert!(took < Duration::from_secs(3), "{took:?}");
}

#[test]
fn posts_survive_rate_limits_and_refusals() {
    let mesh = Mesh::start();
    mesh.telegram.fail_next("sendMessage", Failure::RetryAfter(1));
    mesh.say(None, "/help");
    let help = mesh.post_in(None, "/status").text;
    mesh.telegram.fail_next("sendMessage", Failure::Reject("Bad Request: something new"));
    mesh.say(None, "/jobs");
    wait("the refusal", || mesh.log().contains("Telegram refused a post").then_some(()));
    mesh.say(None, "/help");
    wait("the next post", || (mesh.posted(&help) == 2).then_some(()));
}

#[test]
fn a_normal_stop_is_quick_and_leaves_no_process_behind() {
    let mut mesh = Mesh::start();
    mesh.rules("claude", json!([{ "when": "kind plan", "do": [{ "child": 1 }, { "sleep": 60_000 }] }]));
    mesh.job("Write fix.txt");
    let child = mesh.event("claude", "child", 1).1.as_i64().unwrap();
    let took = mesh.stop();
    assert!(took < Duration::from_secs(3), "{took:?}");
    assert!(!alive(child));
}

/// Kill the service again and again while a job runs. Whatever the moment, the
/// job comes to its end, and nothing that counts happens twice.
#[test]
fn a_job_survives_a_crash_at_any_moment() {
    for shift in [0, 5, 9] {
        crash_all_the_way(shift, "Write fix.txt");
    }
}

#[test]
fn a_supervised_job_survives_a_crash_at_any_moment() {
    let mesh = crash_all_the_way(3, "/new --supervised Write fix.txt");
    // Whatever was interrupted, what was merged had a passing audit of its commit.
    let sql = "SELECT count(*) FROM artifacts WHERE kind = 'quality_audit' AND subject LIKE
               (SELECT head_sha FROM jobs) || ':%'";
    let audits: i64 = mesh.db().query_row(sql, [], |r| r.get(0)).unwrap();
    assert!(audits >= 1, "merged without an audit of its commit");
}

fn crash_all_the_way(shift: u64, task: &str) -> Mesh {
    let mut mesh = Mesh::with(Setup { orchestration: "cancel_grace_seconds = 1", ..Setup::default() }, |_| {});
    mesh.say(None, task);
    let mut answered = HashSet::new();
    let mut kills = 0u64;
    let finished = |mesh: &Mesh| mesh.posted("Merged as") > 0;
    while !finished(&mesh) {
        assert!(kills < 400, "never came to an end\n{}", mesh.log());
        // Longer and longer, so that it gets somewhere in the end.
        let until = Instant::now() + Duration::from_millis(20 + (kills + shift) * 13 % 150 + kills * 2);
        while Instant::now() < until && !finished(&mesh) {
            for post in mesh.telegram.sent().iter().filter(|s| !s.buttons.is_empty()) {
                if answered.insert(post.id) {
                    // The first button goes on in every question.
                    mesh.press(post, &post.buttons[0].0);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        mesh.kill();
        kills += 1;
        mesh.launch_at_once();
    }
    println!("{kills} kills");
    assert_eq!(mesh.git("github/demo.git", &["show", "main:fix.txt"]), "fixed");
    assert_eq!(mesh.git("github/demo.git", &["rev-list", "--count", "main"]), "2", "merged twice");
    assert!(mesh.github("pr merge") >= 1 && mesh.github("pr create") >= 1);
    let jobs: i64 = mesh.db().query_row("SELECT count(*) FROM jobs", [], |r| r.get(0)).unwrap();
    assert_eq!(jobs, 1);
    mesh
}
