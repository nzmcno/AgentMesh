//! Telegram commands, the command line and the limits of the service.

use crate::support::{Mesh, Setup, now_ms, script, wait};
use serde_json::json;
use std::process::Stdio;
use std::time::{Duration, Instant};

#[test]
fn the_command_line_does_what_telegram_does() {
    let mut mesh = Mesh::start();
    let unknown = format!("{}:{}", 99_887_766, "x".repeat(35));
    let text = format!("Understood. \u{1b}[2J 99:bot-secret {unknown}");
    mesh.rules("claude", json!([{ "when": "The owner has written to you", "do": [{ "say": text }] }]));
    assert_eq!(mesh.run(&["say", "Write", "fix.txt"]), (true, "sent\n".into()));
    let thread = wait("a topic", || mesh.telegram.topics().first().map(|(id, _)| *id));
    mesh.post_in(Some(thread), "Approve plan:v1?");
    assert_eq!(mesh.run(&["say", "--job", "J-1", "Is it safe?"]), (true, "sent\n".into()));
    mesh.post_in(Some(thread), "Understood.");
    assert!(!mesh.run(&["say", "--job", "J-9", "hello"]).0);

    let mut watch = mesh.command(&["watch", "--job", "1"]).stdout(Stdio::piped()).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    watch.kill().unwrap();
    let seen = String::from_utf8(watch.wait_with_output().unwrap().stdout).unwrap();
    assert!(seen.contains("── J-00001\n") && seen.contains("Understood. \\u{1b}[2J"), "{seen:?}");
    assert!(!seen.contains("bot-secret") && !seen.contains(&unknown) && !seen.contains('\u{1b}'), "{seen:?}");

    // Nobody is there to take it, and nothing is lost.
    mesh.stop();
    let status = mesh.run(&["status", "J-1"]).1;
    let code = status.split("plan waits for you, code ").nth(1).unwrap().lines().next().unwrap();
    assert!(mesh.run(&["say", "--job", "J-1", "/approve", code]).1.starts_with("saved;"));
    mesh.launch();
    // Agents run under the same account, so nothing can be approved from here.
    mesh.post_in(Some(thread), "Questions can be answered only in Telegram.");
    assert_eq!(mesh.posted("Push "), 0);
    mesh.say(Some(thread), &format!("/approve {code}"));
    mesh.post_in(Some(thread), "Push ");
}

#[test]
fn doctor_and_backup_work_next_to_a_running_service() {
    let mesh = Mesh::start();
    let job = mesh.job("Write fix.txt");
    mesh.post_in(Some(job.thread), "Approve plan:v1?");
    let (before, (good, text)) = (mesh.prompts("codex").len(), mesh.run(&["doctor", "--online"]));
    assert!(good, "{text}");
    for part in [
        "fake-agent 1.2.3",
        "ACP v1, session continuity: resume",
        "ChatGPT sign-in, plan plus",
        "signed in as mesh_bot",
        "example/demo, you may WRITE and push",
    ] {
        assert!(text.contains(part), "{part} is missing in\n{text}");
    }
    assert!(!text.contains("bot-secret"));
    assert_eq!(mesh.prompts("codex").len(), before, "doctor sent a prompt");
    assert_eq!(mesh.git("github/demo.git", &["branch", "--list"]), "* main", "doctor pushed something");

    let target = mesh.path("copy.db");
    let target = target.to_str().unwrap();
    assert!(mesh.run(&["backup", target]).0);
    let copy = rusqlite::Connection::open(target).unwrap();
    let title: String = copy.query_row("SELECT title FROM jobs", [], |r| r.get(0)).unwrap();
    assert_eq!(title, "Write fix.txt");
    assert!(!mesh.run(&["backup", target]).0, "overwrote a file");
    assert!(mesh.run(&["config", "check"]).1.contains("is fine: 1 projects"));
}

#[test]
fn doctor_finds_what_is_missing() {
    let mut mesh = Mesh::start();
    mesh.stop();
    let path = mesh.path("config.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    let text = text.replace("argv = [\"grep\"", "argv = [\"no-such-program\"");
    std::fs::write(&path, text.replace("github = \"example/demo\"", "github = \"somebody/else\"")).unwrap();
    let (good, text) = mesh.run(&["doctor"]);
    assert!(!good);
    for part in ["no-such-program was not found", "the remote origin is not somebody/else on github.com"] {
        assert!(text.contains(part), "{part} is missing in\n{text}");
    }
}

#[test]
fn a_check_may_be_a_script_of_the_repository() {
    let mesh = Mesh::with(Setup { completion: "local_only", ..Setup::default() }, |mesh| {
        script(&mesh.path("demo/check.sh"), "grep -q fixed fix.txt");
        for args in [&["add", "."][..], &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-qm", "x"]]
        {
            mesh.git("demo", args);
        }
        let path = mesh.path("config.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        let argv = "argv = [\"grep\", \"-q\", \"fixed\", \"fix.txt\"]";
        assert!(text.contains(argv));
        std::fs::write(&path, text.replace(argv, "argv = [\"./check.sh\"]")).unwrap();
    });
    let job = mesh.job("Write fix.txt");
    mesh.answer(job, "Approve plan:v1?", "Approve");
    mesh.post_in(Some(job.thread), "job/J-00001");
    wait("the job to end", || (mesh.run(&["status", "J-1"]).1.contains("local complete")).then_some(()));
}

#[test]
fn the_example_needs_no_configuration() {
    let program = std::process::Command::new(env!("CARGO_BIN_EXE_clawmesh"))
        .args(["--config", "/nowhere", "config", "example"])
        .output()
        .unwrap();
    assert!(program.status.success());
    assert_eq!(String::from_utf8(program.stdout).unwrap(), include_str!("../../config.example.toml"));
}

#[test]
fn a_second_instance_is_refused() {
    let mesh = Mesh::start();
    let (good, text) = mesh.run(&["run"]);
    assert!(!good && text.contains("another instance"), "{text}");
}

#[test]
fn files_of_the_service_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let mesh = Mesh::start();
    for name in ["data", "data/artifacts", "data/work"] {
        let mode = std::fs::metadata(mesh.path(name)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{name}");
    }
    for name in ["data/state.sqlite3", "data/state.sqlite3-wal"] {
        let mode = std::fs::metadata(mesh.path(name)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{name}");
    }
}

#[test]
fn a_folder_that_others_may_open_is_refused_and_left_as_it_is() {
    use std::os::unix::fs::PermissionsExt;
    let mut mesh = Mesh::start();
    mesh.stop();
    let shared = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(mesh.path("data"), shared).unwrap();
    let (good, text) = mesh.run(&["run"]);
    assert!(!good && text.contains("other users can open it (755)"), "{text}");
    assert_eq!(std::fs::metadata(mesh.path("data")).unwrap().permissions().mode() & 0o777, 0o755);
}

#[test]
fn the_service_is_ready_quickly_and_adds_little_delay() {
    let mut mesh = Mesh::with(Setup { orchestration: "max_job_turns = 500", ..Setup::default() }, |_| {});
    mesh.stop();
    let started = Instant::now();
    mesh.launch();
    let startup = started.elapsed();
    mesh.rules("claude", json!([{ "when": "The owner has written to you", "do": [{ "say": "Understood." }] }]));
    let job = mesh.job("Write fix.txt");
    mesh.post_in(Some(job.thread), "Approve plan:v1?");
    let mut delays: Vec<u64> = (1..=20)
        .map(|i| {
            let asked = now_ms();
            mesh.say(Some(job.thread), "Is it safe?");
            let prompt = mesh.event("claude", "prompt", i + 1).0;
            let ended = mesh.event("claude", "turn_end", i + 1).0;
            let posted = wait("the answer", || {
                let sent = mesh.telegram.sent();
                sent.iter().filter(|s| s.text.contains("Understood.")).nth(i - 1).map(|s| s.at)
            });
            (prompt - asked) + (posted.saturating_sub(ended))
        })
        .collect();
    delays.sort_unstable();
    println!("startup {startup:?}, delay per turn: median {} ms, worst {} ms", delays[10], delays[19]);
    assert!(startup < Duration::from_secs(1), "{startup:?}");
    assert!(delays[18] < 150, "{delays:?}");
}
