//! An imitation of `gh` for one repository, whose files are in a bare clone.
//! `FAKE_DIR` holds the pull request (`pr.json`), the calls (`log.jsonl`) and
//! `options.json`: `checks` (`green`, `red`, `pending` or `none`) and `lose`, a
//! command whose answer gets lost once.

use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, exit};

fn read(path: &Path) -> Value {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)
}

fn fail(text: &str) -> ! {
    eprintln!("{text}");
    exit(1)
}

pub fn run() {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let dir = std::env::var("FAKE_DIR").expect("FAKE_DIR");
    let dir = Path::new(&dir);
    let mut log = std::fs::File::options().create(true).append(true).open(dir.join("log.jsonl")).unwrap();
    let data = json!({ "args": args, "leaked": std::env::vars().any(|(_, v)| v.contains("bot-secret")) });
    let line = json!({ "t": crate::now_ms(), "pid": std::process::id(), "event": "gh", "data": data });
    log.write_all(format!("{line}\n").as_bytes()).unwrap();

    let options = read(&dir.join("options.json"));
    let value = |name: &str| args.iter().position(|a| a == name).and_then(|at| args.get(at + 1)).map(String::as_str);
    let git = |git_args: &[&str]| {
        let out = Command::new("git").arg("-C").arg(dir.join("demo.git")).args(git_args).output().unwrap();
        let text = String::from_utf8(out.stdout).unwrap().trim().to_owned();
        out.status.success().then_some(text)
    };
    let head_of = |branch: &str| git(&["rev-parse", "--verify", "-q", &format!("refs/heads/{branch}")]);
    let file = dir.join("pr.json");
    let pr = read(&file);
    let base = || format!("refs/heads/{}", pr["base"].as_str().unwrap_or("main"));
    // Like on GitHub, a merge has happened or not, and nothing in between. So the
    // only trace of it is the commit itself.
    let merged = || {
        let head = head_of(pr["head"].as_str()?)?;
        git(&["log", "-1", "--format=%H", &format!("--grep=^squashed {head}$"), &base()]).filter(|c| !c.is_empty())
    };
    let command = format!("{} {}", args[0], args[1]);
    let answer = match command.as_str() {
        "repo view" => json!({ "viewerPermission": "WRITE" }).to_string(),
        "pr list" => {
            let fits = pr["head"].as_str().is_some_and(|head| Some(head) == value("--head")) && merged().is_none();
            if fits {
                json!([{ "number": 5, "url": pr["url"], "isCrossRepository": false }]).to_string()
            } else {
                "[]".into()
            }
        }
        "pr create" => {
            let (head, base) = (value("--head").unwrap(), value("--base").unwrap());
            if !pr.is_null() {
                fail("a pull request for this branch already exists");
            }
            if head_of(head).is_none() {
                fail("the branch was not pushed");
            }
            let mut body = String::new();
            std::io::stdin().read_to_string(&mut body).unwrap();
            let new = json!({
                "head": head, "base": base, "title": value("--title"), "body": body,
                "url": "https://github.com/example/demo/pull/5",
            });
            let draft = dir.join(format!("pr.json.{}", std::process::id()));
            std::fs::write(&draft, new.to_string()).unwrap();
            std::fs::rename(&draft, &file).unwrap();
            String::new()
        }
        "pr edit" => {
            let mut body = String::new();
            std::io::stdin().read_to_string(&mut body).unwrap();
            let mut new = pr.clone();
            (new["title"], new["body"]) = (json!(value("--title")), json!(body));
            std::fs::write(&file, new.to_string()).unwrap();
            String::new()
        }
        "pr view" => {
            let (state, conclusion) = match options["checks"].as_str().unwrap_or("green") {
                "red" => ("COMPLETED", "FAILURE"),
                "pending" => ("IN_PROGRESS", ""),
                _ => ("COMPLETED", "SUCCESS"),
            };
            let check = json!({ "name": "build", "status": state, "conclusion": conclusion });
            let checks = if options["checks"] == "none" { json!([]) } else { json!([check]) };
            let commit = merged();
            let state = if commit.is_some() { "MERGED" } else { "OPEN" };
            json!({
                "number": 5, "url": pr["url"], "state": state, "headRefOid": head_of(pr["head"].as_str().unwrap()),
                "baseRefName": pr["base"], "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
                "statusCheckRollup": checks, "reviewDecision": "", "isDraft": false,
                "mergeCommit": commit.map(|oid| json!({ "oid": oid })),
            })
            .to_string()
        }
        "pr merge" => {
            let head = head_of(pr["head"].as_str().unwrap()).unwrap();
            // Before the look whether it is open, so that only one of two wins.
            let before = git(&["rev-parse", &base()]).unwrap();
            if merged().is_some() || value("--match-head-commit") != Some(head.as_str()) {
                fail("the head of the pull request is another one, or it is merged");
            }
            let (tree, words) = (format!("{head}^{{tree}}"), format!("squashed {head}"));
            let who = ["-c", "user.name=gh", "-c", "user.email=gh@example.com"];
            let commit = [&who[..], &["commit-tree", &tree, "-p", &before, "-m", &words]].concat();
            let commit = git(&commit).unwrap();
            if git(&["update-ref", &base(), &commit, &before]).is_none() {
                fail("merge already in progress");
            }
            String::new()
        }
        other => fail(&format!("unknown command {other}")),
    };
    let lost = dir.join("lost");
    if options["lose"] == command.as_str() && !lost.exists() {
        std::fs::write(lost, "").unwrap();
        fail("connection reset by peer");
    }
    println!("{answer}");
}
