//! Runs the real `clawmesh` binary against local imitations of the Telegram
//! Bot API and of GitHub, with scripted agents. Nothing here leaves this
//! machine.
#![allow(dead_code, reason = "each test program uses another part of this")]

use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const CHAT: i64 = -1_001_234_567_890;
pub const OWNER: u64 = 7;
pub const BOT: u64 = 99;
pub const AGENTS: [&str; 4] = ["claude", "codex", "opencode", "agy"];
const PATIENCE: Duration = Duration::from_secs(20);

/// Scripts with which every job goes well.
pub const TEAM: &str = include_str!("../fixtures/team.json");

pub fn now_ms() -> u64 {
    u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap()
}

pub fn alive(pid: i64) -> bool {
    Command::new("kill").args(["-0", &pid.to_string()]).stderr(Stdio::null()).status().unwrap().success()
}

/// Wait until `check` gives a value.
#[track_caller]
pub fn wait<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + PATIENCE;
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

// ---- Telegram ----------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Sent {
    pub id: i64,
    pub text: String,
    pub silent: bool,
    pub thread: Option<i64>,
    /// Label and callback data.
    pub buttons: Vec<(String, String)>,
    pub at: u64,
}

pub enum Failure {
    RetryAfter(u64),
    /// The call is carried out, but the connection breaks before the reply.
    DropReply,
    Reject(&'static str),
}

#[derive(Default)]
struct TgState {
    updates: Vec<(u64, Value)>,
    sent: Vec<Sent>,
    /// Thread and name of every topic that was created.
    topics: Vec<(i64, String)>,
    /// All other calls.
    calls: Vec<(String, Value)>,
    failures: VecDeque<(String, Failure)>,
    next_id: i64,
}

#[derive(Clone)]
pub struct Telegram {
    pub url: String,
    state: Arc<(Mutex<TgState>, Condvar)>,
}

impl Telegram {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let this = Self { url: format!("http://{}", listener.local_addr().unwrap()), state: Arc::default() };
        this.lock().next_id = 100;
        let server = this.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let server = server.clone();
                std::thread::spawn(move || server.serve(stream));
            }
        });
        this
    }

    fn lock(&self) -> MutexGuard<'_, TgState> {
        self.state.0.lock().unwrap()
    }

    fn serve(&self, stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut stream = stream;
        while let Some((path, body)) = read_request(&mut reader) {
            // /bot99:bot-secret/SendMessage
            let method = path.rsplit('/').next().unwrap().to_lowercase();
            let Some((status, reply)) = self.call(&method, body) else { return };
            let reply = reply.to_string();
            let head = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
                reply.len()
            );
            if stream.write_all((head + &reply).as_bytes()).is_err() {
                return;
            }
        }
    }

    /// `None` closes the connection without a reply.
    fn call(&self, method: &str, body: Value) -> Option<(u16, Value)> {
        let ok = |result: Value| Some((200, json!({ "ok": true, "result": result })));
        let mut state = self.lock();
        let text = body["text"].as_str().unwrap_or_default();
        let fits = |m: &str| m.split_once(' ').map_or(m == method, |(m, words)| m == method && text.contains(words));
        let failure = if state.failures.front().is_some_and(|(m, _)| fits(m)) {
            state.failures.pop_front().map(|(_, f)| f)
        } else {
            None
        };
        match failure {
            Some(Failure::RetryAfter(seconds)) => {
                let text = format!("Too Many Requests: retry after {seconds}");
                let parameters = json!({ "retry_after": seconds });
                let reply = json!({ "ok": false, "error_code": 429, "description": text, "parameters": parameters });
                return Some((429, reply));
            }
            Some(Failure::Reject(text)) => {
                return Some((400, json!({ "ok": false, "error_code": 400, "description": text })));
            }
            _ => {}
        }
        let thread = body["message_thread_id"].as_i64();
        let reply = match method {
            "getme" => ok(json!({
                "id": BOT, "is_bot": true, "first_name": "mesh", "username": "mesh_bot",
                "can_join_groups": true, "can_read_all_group_messages": true, "supports_inline_queries": false,
                "can_connect_to_business": false, "has_main_web_app": false,
            })),
            "getchat" => ok(json!({
                "id": CHAT, "type": "supergroup", "title": "mesh", "is_forum": true, "max_reaction_count": 11,
                "accent_color_id": 1, "accepted_gift_types": {
                    "unlimited_gifts": false, "limited_gifts": false, "unique_gifts": false,
                    "premium_subscription": false,
                },
            })),
            "getchatmember" => ok(json!({
                "status": "administrator", "user": bot(), "can_be_edited": false, "is_anonymous": false,
                "can_manage_chat": true, "can_delete_messages": false, "can_manage_video_chats": false,
                "can_restrict_members": false, "can_promote_members": false, "can_change_info": false,
                "can_invite_users": false, "can_post_stories": false, "can_edit_stories": false,
                "can_delete_stories": false, "can_manage_topics": true, "can_pin_messages": false,
            })),
            "getupdates" => {
                let offset = body["offset"].as_u64().unwrap_or(0);
                let end = Instant::now() + Duration::from_secs(body["timeout"].as_u64().unwrap_or(0));
                // Once for each request. One of a service that was stopped
                // still waits here, and must not take what comes after it.
                state.updates.retain(|(id, _)| *id >= offset);
                loop {
                    if !state.updates.is_empty() || Instant::now() >= end {
                        let found: Vec<&Value> = state.updates.iter().map(|(_, u)| u).collect();
                        return ok(json!(found));
                    }
                    state = self.state.1.wait_timeout(state, Duration::from_millis(500)).unwrap().0;
                }
            }
            "createforumtopic" => {
                let id = state.id();
                let name = body["name"].as_str().unwrap().to_owned();
                assert!((1..=128).contains(&name.chars().count()), "{name:?}");
                state.topics.push((id, name.clone()));
                ok(json!({ "message_thread_id": id, "name": name, "icon_color": 7_322_096 }))
            }
            "sendmessage" => {
                let text = body["text"].as_str().unwrap().to_owned();
                assert!(text.encode_utf16().count() <= 4096 && !text.trim().is_empty());
                if let Some(id) = thread
                    && !state.topics.iter().any(|(t, _)| *t == id)
                {
                    let text = "Bad Request: message thread not found";
                    return Some((400, json!({ "ok": false, "error_code": 400, "description": text })));
                }
                let keys = body["reply_markup"]["inline_keyboard"].as_array().cloned().unwrap_or_default();
                let word = |b: &Value, name: &str| b[name].as_str().unwrap().to_owned();
                let buttons = keys.iter().flat_map(|row| row.as_array().unwrap().clone());
                let buttons = buttons.map(|b| (word(&b, "text"), word(&b, "callback_data")));
                let id = state.id();
                let sent = Sent {
                    id,
                    text: text.clone(),
                    silent: body["disable_notification"] == true,
                    thread,
                    buttons: buttons.inspect(|(_, data)| assert!(data.len() <= 64)).collect(),
                    at: now_ms(),
                };
                state.sent.push(sent);
                ok(message(id, bot(), thread, &text))
            }
            "editmessagetext" => {
                state.calls.push((method.into(), body.clone()));
                ok(message(body["message_id"].as_i64().unwrap(), bot(), None, "edited"))
            }
            _ => {
                state.calls.push((method.into(), body));
                ok(json!(true))
            }
        };
        if matches!(failure, Some(Failure::DropReply)) { None } else { reply }
    }

    pub fn update(&self, kind: &str, content: Value) -> u64 {
        let mut state = self.lock();
        let id = u64::try_from(state.id()).unwrap();
        state.updates.push((id, json!({ "update_id": id, kind: content })));
        self.state.1.notify_all();
        id
    }

    /// Deliver an update a second time.
    pub fn repeat(&self, id: u64, kind: &str, content: Value) {
        self.lock().updates.insert(0, (id, json!({ "update_id": id, kind: content })));
        self.state.1.notify_all();
    }

    pub fn next_id(&self) -> i64 {
        self.lock().id()
    }

    /// `method` may be followed by words that the text of the message has.
    pub fn fail_next(&self, method: &str, failure: Failure) {
        self.lock().failures.push_back((method.to_lowercase(), failure));
    }

    /// As if somebody had deleted the topic.
    pub fn delete_topic(&self, thread: i64) {
        self.lock().topics.retain(|(t, _)| *t != thread);
    }

    pub fn topics(&self) -> Vec<(i64, String)> {
        self.lock().topics.clone()
    }

    pub fn sent(&self) -> Vec<Sent> {
        self.lock().sent.clone()
    }

    /// Forget what was posted, so that long runs do not measure this mock.
    pub fn take_sent(&self) -> Vec<Sent> {
        std::mem::take(&mut self.lock().sent)
    }

    pub fn calls(&self, method: &str) -> Vec<Value> {
        let state = self.lock();
        state.calls.iter().filter(|(m, _)| m.eq_ignore_ascii_case(method)).map(|(_, b)| b.clone()).collect()
    }
}

impl TgState {
    fn id(&mut self) -> i64 {
        self.next_id += 1;
        self.next_id
    }
}

pub fn read_request(reader: &mut BufReader<TcpStream>) -> Option<(String, Value)> {
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return None;
    }
    let path = line.split(' ').nth(1)?.to_owned();
    let mut length = 0;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).ok()?;
        if header.trim().is_empty() {
            break;
        }
        if let Some(value) = header.to_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().ok()?;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some((path, serde_json::from_slice(&body).unwrap_or(json!({}))))
}

pub fn user(id: u64) -> Value {
    json!({ "id": id, "is_bot": false, "first_name": "U" })
}

fn bot() -> Value {
    json!({ "id": BOT, "is_bot": true, "first_name": "mesh", "username": "mesh_bot" })
}

pub fn message(id: i64, from: Value, thread: Option<i64>, text: &str) -> Value {
    let chat = json!({ "id": CHAT, "type": "supergroup", "title": "mesh", "is_forum": true });
    let mut m = json!({ "message_id": id, "date": 1, "from": from, "text": text, "chat": chat });
    if let Some(thread) = thread {
        m["message_thread_id"] = thread.into();
        m["is_topic_message"] = true.into();
    }
    m
}

// ---- the service --------------------------------------------------------------------

pub struct Mesh {
    pub dir: tempfile::TempDir,
    pub telegram: Telegram,
    pub process: Option<Child>,
    /// Last, so that it ends after the service.
    _turn: Turn,
}

/// A test that measures time runs alone. Otherwise it measures the tests
/// beside it, on a small machine of a CI more than the service.
static MEASURING: RwLock<()> = RwLock::new(());

enum Turn {
    Shared(RwLockReadGuard<'static, ()>),
    Alone(RwLockWriteGuard<'static, ()>),
}

pub struct Setup {
    /// Lines for these tables of the configuration.
    pub orchestration: &'static str,
    pub security: &'static str,
    pub storage: &'static str,
    /// Agents that are there at all.
    pub agents: &'static [&'static str],
    /// What the project `demo` is worked on for.
    pub completion: &'static str,
}

impl Default for Setup {
    fn default() -> Self {
        Self { orchestration: "", security: "", storage: "", agents: &AGENTS, completion: "manual_merge" }
    }
}

/// A finished job, or one that waits in its topic.
#[derive(Debug, Clone, Copy)]
pub struct Job {
    pub thread: i64,
}

impl Mesh {
    pub fn start() -> Self {
        Self::with(Setup::default(), |_| {})
    }

    pub fn with(setup: Setup, prepare: impl FnOnce(&Self)) -> Self {
        let turn = Turn::Shared(MEASURING.read().unwrap_or_else(PoisonError::into_inner));
        Self::build(setup, prepare, turn)
    }

    /// For a test that measures time: no other service runs meanwhile.
    pub fn alone(setup: Setup) -> Self {
        // Asking for the lock would stop all tests that start later until the
        // slowest one before has ended. This one waits for a quiet moment.
        let guard = loop {
            match MEASURING.try_write() {
                Ok(guard) => break guard,
                Err(TryLockError::Poisoned(e)) => break e.into_inner(),
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        Self::build(setup, |_| {}, Turn::Alone(guard))
    }

    fn build(setup: Setup, prepare: impl FnOnce(&Self), turn: Turn) -> Self {
        let telegram = Telegram::start();
        // Short, because of the limit for socket names.
        let dir = tempfile::Builder::new().prefix("cm").tempdir_in("/tmp").unwrap();
        let mut this = Self { dir, telegram, process: None, _turn: turn };
        let root = this.dir.path().canonicalize().unwrap();

        let project = root.join("demo");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(project.join("README"), "demo\n").unwrap();
        let bare = root.join("github/example/demo.git");
        std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["add", "."],
            &[&identity[..], &["commit", "-qm", "first"]].concat(),
            &["clone", "-q", "--bare", ".", bare.to_str().unwrap()],
            &["remote", "add", "origin", "git@github.com:example/demo.git"],
        ] {
            assert!(Command::new("git").args(args).current_dir(&project).status().unwrap().success());
        }

        let binary = Path::new(env!("CARGO_BIN_EXE_clawmesh"));
        let fake = binary.with_file_name("examples").join("fake_agent");
        assert!(fake.exists(), "build it first: cargo build --example fake_agent (with --release if you test with it)");
        // The name `gh` gets neither arguments nor variables of ours.
        let hub = root.join("github");
        std::os::unix::fs::symlink(&bare, hub.join("demo.git")).unwrap();
        script(&root.join("gh"), &format!("FAKE_DIR={hub:?} exec {fake:?} gh \"$@\""));
        // The server is a folder: what Git would run there is run here.
        script(&root.join("ssh"), &format!("for wanted; do :; done\ncd {hub:?} && eval \"exec $wanted\""));

        let Setup { orchestration, security, storage, agents, completion } = setup;
        let mut config = format!(
            "[telegram]\nbot_token_env = \"T_BOT\"\nallowed_chat_ids = [{CHAT}]\nowner_user_ids = [{OWNER}]\n\
             api_url = \"{}\"\n[orchestration]\n{orchestration}\n[security]\n{security}\n\
             [storage]\npath = \"data/state.sqlite3\"\nartifact_dir = \"data/artifacts\"\nworkspace_dir = \"data/work\"\n\
             {storage}\n[integration]\ngithub_cli = {:?}\n\
             [projects.demo]\npath = \"demo\"\ncompletion = \"{completion}\"\ngithub = \"example/demo\"\n\
             required_checks = [\"test\"]\nallow_unsandboxed_checks = true\n\
             commands = {{ test = {{ argv = [\"grep\", \"-q\", \"fixed\", \"fix.txt\"] }} }}\n",
            this.telegram.url,
            root.join("gh"),
        );
        for name in AGENTS {
            std::fs::create_dir(root.join(name)).unwrap();
            let enabled = agents.contains(&name);
            let modes = if name == "claude" { "read_only_mode = \"plan\"\nwrite_mode = \"default\"\n" } else { "" };
            config.push_str(&format!(
                "[agents.{name}]\nenabled = {enabled}\ncommand = {fake:?}\n{modes}[agents.{name}.env]\nFAKE_DIR = {:?}\n\
                 OPENCODE_DISABLE_PROJECT_CONFIG = \"1\"\n\
                 OPENCODE_CONFIG_CONTENT = '{{\"permission\":{{\"*\":\"deny\"}}}}'\n",
                root.join(name),
            ));
            std::fs::write(root.join(name).join("rules.json"), TEAM).unwrap();
        }
        std::fs::write(root.join("config.toml"), config).unwrap();
        prepare(&this);
        this.launch();
        this
    }

    /// The `clawmesh` binary with our config and the test token.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_clawmesh"));
        command.arg("--config").arg(self.dir.path().join("config.toml")).args(args);
        command.env("T_BOT", "99:bot-secret").env("GIT_SSH_COMMAND", self.path("ssh"));
        command
    }

    /// Run a command to its end. Returns what it printed.
    pub fn run(&self, args: &[&str]) -> (bool, String) {
        let out = self.command(args).output().unwrap();
        (out.status.success(), String::from_utf8(out.stdout).unwrap() + &String::from_utf8(out.stderr).unwrap())
    }

    pub fn launch(&mut self) {
        let before = self.log().matches(" ready ").count();
        self.launch_at_once();
        wait("the service to start", || (self.log().matches(" ready ").count() > before).then_some(()));
    }

    /// Without waiting until it is there.
    pub fn launch_at_once(&mut self) {
        let log = std::fs::File::options().create(true).append(true).open(self.dir.path().join("log")).unwrap();
        self.process = Some(self.command(&["run"]).stderr(log).spawn().unwrap());
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default()
    }

    /// SIGKILL: no chance to clean up.
    pub fn kill(&mut self) {
        let mut process = self.process.take().unwrap();
        process.kill().unwrap();
        process.wait().unwrap();
    }

    /// SIGTERM, and wait for a clean exit.
    pub fn stop(&mut self) -> Duration {
        let process = self.process.as_mut().unwrap();
        let started = Instant::now();
        Command::new("kill").arg(process.id().to_string()).status().unwrap();
        let status = wait("the service to stop", || process.try_wait().unwrap());
        self.process = None;
        assert!(status.success(), "{status}\n{}", self.log());
        started.elapsed()
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join(name)
    }

    pub fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.path("data/state.sqlite3")).unwrap()
    }

    pub fn git(&self, dir: &str, args: &[&str]) -> String {
        let out = Command::new("git").arg("-C").arg(self.path(dir)).args(args).output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// Put rules before those of `TEAM`.
    pub fn rules(&self, agent: &str, rules: Value) {
        let mut all: Vec<Value> = rules.as_array().unwrap().clone();
        all.extend(serde_json::from_str::<Vec<Value>>(TEAM).unwrap());
        // New rules: every rule that runs once may run again.
        for entry in std::fs::read_dir(self.path(agent)).unwrap().flatten() {
            if entry.file_name().to_string_lossy().starts_with("used-") {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
        std::fs::write(self.path(agent).join("rules.json"), json!(all).to_string()).unwrap();
    }

    pub fn options(&self, program: &str, options: Value) {
        std::fs::write(self.path(program).join("options.json"), options.to_string()).unwrap();
    }

    // ---- the owner ----------------------------------------------------------------

    pub fn say(&self, thread: Option<i64>, text: &str) {
        self.say_as(OWNER, thread, text);
    }

    pub fn say_as(&self, who: u64, thread: Option<i64>, text: &str) {
        let mut m = message(self.telegram.next_id(), user(who), thread, text);
        // As Telegram does it: a message in a topic refers to the first one.
        if let Some((id, name)) = self.telegram.topics().into_iter().find(|(t, _)| Some(*t) == thread) {
            let mut first = message(id, bot(), Some(id), "");
            first.as_object_mut().unwrap().remove("text");
            first["forum_topic_created"] = json!({ "name": name, "icon_color": 7_322_096 });
            m["reply_to_message"] = first;
        }
        self.telegram.update("message", m);
    }

    /// A message in General that becomes a job, and its topic.
    #[track_caller]
    pub fn job(&self, text: &str) -> Job {
        let before = self.telegram.topics().len();
        self.say(None, text);
        let thread = wait("a topic", || self.telegram.topics().get(before).map(|(id, _)| *id));
        Job { thread }
    }

    pub fn press_as(&self, who: u64, on: &Sent, label: &str) {
        let (_, data) = on.buttons.iter().find(|(l, _)| l.contains(label)).unwrap_or_else(|| panic!("{on:?}"));
        let query = json!({
            "id": "q1", "from": user(who), "chat_instance": "x", "data": data,
            "message": message(on.id, bot(), on.thread, &on.text),
        });
        self.telegram.update("callback_query", query);
    }

    pub fn press(&self, on: &Sent, label: &str) {
        self.press_as(OWNER, on, label);
    }

    /// Wait for a question and answer it.
    #[track_caller]
    pub fn answer(&self, job: Job, question: &str, label: &str) -> Sent {
        let post = self.post_in(Some(job.thread), question);
        self.press(&post, label);
        post
    }

    // ---- what happened ----------------------------------------------------------------

    /// The first post whose text contains `needle`.
    #[track_caller]
    pub fn post(&self, needle: &str) -> Sent {
        self.find_post(needle, |_| true)
    }

    #[track_caller]
    pub fn post_in(&self, thread: Option<i64>, needle: &str) -> Sent {
        self.find_post(needle, |s| s.thread == thread)
    }

    #[track_caller]
    fn find_post(&self, needle: &str, fits: impl Fn(&Sent) -> bool) -> Sent {
        let end = Instant::now() + PATIENCE;
        loop {
            if let Some(post) = self.telegram.sent().into_iter().find(|s| s.text.contains(needle) && fits(s)) {
                return post;
            }
            if Instant::now() > end {
                let posts: Vec<String> =
                    self.telegram.sent().iter().map(|s| format!("[{:?}] {}", s.thread, s.text)).collect();
                let agents =
                    AGENTS.map(|a| std::fs::read_to_string(self.path(a).join("log.jsonl")).unwrap_or_default());
                let (posts, agents) = (posts.join("\n"), agents.join("\n"));
                panic!("no post with {needle:?}\nposts:\n{posts}\nlog:\n{}\nagents:\n{agents}", self.log());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn posted(&self, needle: &str) -> usize {
        self.telegram.sent().iter().filter(|s| s.text.contains(needle)).count()
    }

    /// Log entries of an agent or of `github`: time and data.
    pub fn events(&self, program: &str, event: &str) -> Vec<(u64, Value)> {
        let text = std::fs::read_to_string(self.path(program).join("log.jsonl")).unwrap_or_default();
        text.lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|v| v["event"] == event)
            .map(|v| (v["t"].as_u64().unwrap(), v["data"].clone()))
            .collect()
    }

    /// Wait for the `n`th event of a kind, counted from 1.
    #[track_caller]
    pub fn event(&self, program: &str, event: &str, n: usize) -> (u64, Value) {
        wait(&format!("{event} of {program}\n{}", self.log()), || self.events(program, event).get(n - 1).cloned())
    }

    /// Texts of all prompts an agent was given.
    pub fn prompts(&self, agent: &str) -> Vec<String> {
        self.events(agent, "prompt").into_iter().map(|(_, d)| d["text"].as_str().unwrap().to_owned()).collect()
    }

    /// Calls of `gh` that start with these words.
    pub fn github(&self, command: &str) -> usize {
        let words: Vec<&str> = command.split(' ').collect();
        let fits = |args: &Value| words.iter().enumerate().all(|(i, w)| args[i] == *w);
        self.events("github", "gh").iter().filter(|(_, d)| fits(&d["args"])).count()
    }
}

/// An executable shell script.
pub fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

impl Drop for Mesh {
    fn drop(&mut self) {
        if let Some(mut process) = self.process.take() {
            let _ = Command::new("kill").arg(process.id().to_string()).status();
            // One that does not stop fails its test, and must not outlive it.
            let end = Instant::now() + Duration::from_secs(5);
            while matches!(process.try_wait(), Ok(None)) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = process.kill();
            let _ = process.wait();
        }
    }
}
