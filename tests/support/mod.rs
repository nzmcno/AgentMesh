//! Runs the real `team` binary against a local imitation of the Telegram Bot
//! API and scripted agents. Nothing here leaves this machine.
#![allow(dead_code, reason = "each test program uses another part of this")]

use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const CHAT: i64 = -1001234567890;
pub const INNER: i64 = -1001234567891;
pub const REPORTS: i64 = -1001234567892;
pub const OWNER: u64 = 7;
pub const AGENTS: [&str; 4] = ["claude", "codex", "agy", "opencode"];

pub fn now_ms() -> u64 {
    u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap()
}

pub fn alive(pid: i64) -> bool {
    Command::new("kill").args(["-0", &pid.to_string()]).stderr(Stdio::null()).status().unwrap().success()
}

/// Wait until `check` gives a value, for at most ten seconds.
#[track_caller]
pub fn wait<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(10);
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
    pub bot: String,
    pub chat: i64,
    pub id: i64,
    pub text: String,
    pub silent: bool,
    pub topic: Option<i64>,
    /// Callback data of the buttons.
    pub buttons: Vec<String>,
    pub at: u64,
}

pub enum Failure {
    RetryAfter(u64),
    /// The message is accepted, but the connection breaks before the reply.
    DropReply,
    Reject,
}

#[derive(Default)]
struct TgState {
    updates: Vec<(String, u64, Value)>,
    sent: Vec<Sent>,
    /// All other calls, with the bot and the method.
    calls: Vec<(String, String, Value)>,
    failures: VecDeque<Failure>,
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
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let path = line.split(' ').nth(1).unwrap().to_owned();
            let mut length = 0;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header.trim().is_empty() {
                    break;
                }
                if let Some(value) = header.to_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let body = serde_json::from_slice(&body).unwrap_or(json!({}));
            // /bot1234:bot-secret-codex/SendMessage
            let mut parts = path.trim_start_matches("/bot").split('/');
            let bot = parts.next().unwrap().rsplit('-').next().unwrap().to_owned();
            let Some((status, reply)) = self.call(&bot, parts.next().unwrap(), body) else { return };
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
    fn call(&self, bot: &str, method: &str, body: Value) -> Option<(u16, Value)> {
        let ok = |result: Value| Some((200, json!({ "ok": true, "result": result })));
        let mut state = self.lock();
        match method.to_lowercase().as_str() {
            "getme" => ok(json!({
                "id": 1, "is_bot": true, "first_name": bot, "username": format!("my_{bot}_bot"),
                "can_join_groups": true, "can_read_all_group_messages": true, "supports_inline_queries": false,
                "can_connect_to_business": false, "has_main_web_app": false,
            })),
            "getupdates" => {
                let offset = body["offset"].as_u64().unwrap_or(0);
                let end = Instant::now() + Duration::from_secs(body["timeout"].as_u64().unwrap_or(0));
                loop {
                    state.updates.retain(|(b, id, _)| b != bot || *id >= offset);
                    let mine: Vec<Value> =
                        state.updates.iter().filter(|(b, ..)| b == bot).map(|(_, _, u)| u.clone()).collect();
                    if !mine.is_empty() || Instant::now() >= end {
                        return ok(json!(mine));
                    }
                    state = self.state.1.wait_timeout(state, Duration::from_millis(500)).unwrap().0;
                }
            }
            "sendmessage" => {
                let failure = state.failures.pop_front();
                match failure {
                    Some(Failure::RetryAfter(seconds)) => {
                        return Some((
                            429,
                            json!({
                                "ok": false, "error_code": 429, "description": "Too Many Requests: retry after 1",
                                "parameters": { "retry_after": seconds },
                            }),
                        ));
                    }
                    Some(Failure::Reject) => {
                        let text = "Bad Request: message thread not found";
                        return Some((400, json!({ "ok": false, "error_code": 400, "description": text })));
                    }
                    _ => {}
                }
                let id = state.id();
                let text = body["text"].as_str().unwrap().to_owned();
                assert!(text.encode_utf16().count() <= 4096 && !text.trim().is_empty());
                let keys = body["reply_markup"]["inline_keyboard"].as_array().cloned().unwrap_or_default();
                let buttons = keys.iter().flat_map(|row| row.as_array().unwrap().clone());
                let buttons = buttons.map(|b| b["callback_data"].as_str().unwrap().to_owned()).collect();
                let topic = body["message_thread_id"].as_i64();
                let chat = body["chat_id"].as_i64().unwrap();
                let silent = body["disable_notification"] == true;
                let sent = Sent { bot: bot.into(), chat, id, text: text.clone(), silent, topic, buttons, at: now_ms() };
                state.sent.push(sent);
                if matches!(failure, Some(Failure::DropReply)) {
                    return None;
                }
                ok(message(id, json!({ "id": 1, "is_bot": true, "first_name": bot }), chat, &text))
            }
            "editmessagetext" => {
                state.calls.push((bot.into(), method.into(), body.clone()));
                let id = body["message_id"].as_i64().unwrap();
                ok(message(id, json!({ "id": 1, "is_bot": true, "first_name": bot }), CHAT, "edited"))
            }
            _ => {
                state.calls.push((bot.into(), method.into(), body));
                ok(json!(true))
            }
        }
    }

    pub fn update(&self, bots: &[&str], kind: &str, content: Value) {
        let mut state = self.lock();
        for bot in bots {
            let id = u64::try_from(state.id()).unwrap();
            state.updates.push((bot.to_string(), id, json!({ "update_id": id, kind: content })));
        }
        self.state.1.notify_all();
    }

    pub fn next_id(&self) -> i64 {
        self.lock().id()
    }

    pub fn fail_next(&self, failure: Failure) {
        self.lock().failures.push_back(failure);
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
        state.calls.iter().filter(|(_, m, _)| m.eq_ignore_ascii_case(method)).map(|(_, _, b)| b.clone()).collect()
    }
}

impl TgState {
    fn id(&mut self) -> i64 {
        self.next_id += 1;
        self.next_id
    }
}

pub fn user(id: u64) -> Value {
    json!({ "id": id, "is_bot": false, "first_name": "U" })
}

pub fn message(id: i64, from: Value, chat: i64, text: &str) -> Value {
    json!({
        "message_id": id, "date": 1, "from": from, "text": text,
        "chat": { "id": chat, "type": "supergroup", "title": "team" },
    })
}

// ---- the service --------------------------------------------------------------------

pub struct Team {
    pub dir: tempfile::TempDir,
    pub telegram: Telegram,
    pub process: Option<Child>,
    polled: Vec<&'static str>,
}

#[derive(Default)]
pub struct Setup {
    /// Lines for the `[service]` table.
    pub service: &'static str,
    /// Lines for the `[limits]` table.
    pub limits: &'static str,
    pub poll_all: bool,
    /// Separate chats for the agents' talk and for reports.
    pub rooms: bool,
}

impl Team {
    pub fn start() -> Self {
        Self::with(Setup::default(), |_| {})
    }

    pub fn with(setup: Setup, prepare: impl FnOnce(&Self)) -> Self {
        let telegram = Telegram::start();
        let dir = tempfile::tempdir().unwrap();
        let polled = if setup.poll_all { AGENTS.to_vec() } else { vec!["claude"] };
        let mut this = Self { dir, telegram, process: None, polled };
        let root = this.dir.path();

        let project = root.join("demo");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(project.join("README"), "demo\n").unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["add", "."],
            &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-qm", "first"],
        ] {
            assert!(Command::new("git").args(args).current_dir(&project).status().unwrap().success());
        }

        let binary = Path::new(env!("CARGO_BIN_EXE_team"));
        let fake = binary.with_file_name("examples").join("fake_agent");
        assert!(fake.exists(), "build it first: cargo build --example fake_agent (with --release if you test with it)");
        let mut config = format!(
            "[service]\nstate_dir = \"state\"\n{}\n[limits]\n{}\n[telegram]\nchat_id = {CHAT}\nowner_ids = [{OWNER}]\n\
             receiver = \"claude\"\npoll_all = {}\napi_url = \"{}\"\n[projects.demo]\npath = \"demo\"\nwritable = true\n",
            setup.service, setup.limits, setup.poll_all, this.telegram.url,
        );
        if setup.rooms {
            config.push_str(&format!(
                "[telegram.inner]\nchat_id = {INNER}\n[telegram.reports]\nchat_id = {REPORTS}\nagent = \"agy\"\n"
            ));
        }
        for name in AGENTS {
            std::fs::create_dir(root.join(name)).unwrap();
            let (arg, protocol) = if name == "codex" { ("app-server", "codex_app_server") } else { ("acp", "acp") };
            let modes = if name == "claude" { "read_only_mode = \"plan\"\nwrite_mode = \"default\"\n" } else { "" };
            config.push_str(&format!(
                "[agents.{name}]\ncommand = {fake:?}\nargs = [\"{arg}\"]\nprotocol = \"{protocol}\"\n\
                 bot_token_env = \"T_{name}\"\nenv = {{ FAKE_DIR = {:?} }}\n{modes}",
                root.join(name),
            ));
        }
        std::fs::write(root.join("config.toml"), config).unwrap();
        prepare(&this);
        this.launch();
        this
    }

    /// The `team` binary with our config and the test tokens.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_team"));
        command.args(args).arg("--config").arg(self.dir.path().join("config.toml"));
        for name in AGENTS {
            command.env(format!("T_{name}"), format!("1234:bot-secret-{name}"));
        }
        command
    }

    pub fn launch(&mut self) {
        let log = std::fs::File::options().create(true).append(true).open(self.dir.path().join("log")).unwrap();
        let before = self.log().matches("ready").count();
        self.process = Some(self.command(&["serve"]).stderr(log).spawn().unwrap());
        wait("the service to start", || (self.log().matches("ready").count() > before).then_some(()));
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
        let mut process = self.process.take().unwrap();
        let started = Instant::now();
        Command::new("kill").arg(process.id().to_string()).status().unwrap();
        let status = wait("the service to stop", || process.try_wait().unwrap());
        assert!(status.success(), "{status}\n{}", self.log());
        started.elapsed()
    }

    pub fn project(&self) -> PathBuf {
        self.dir.path().join("demo")
    }

    pub fn rules(&self, agent: &str, rules: Value) {
        std::fs::write(self.dir.path().join(agent).join("rules.json"), rules.to_string()).unwrap();
    }

    pub fn say(&self, text: &str) -> i64 {
        let id = self.telegram.next_id();
        self.telegram.update(&self.polled, "message", message(id, user(OWNER), CHAT, text));
        id
    }

    pub fn press(&self, who: u64, on: &Sent, data: &str) {
        let query = json!({
            "id": "q1", "from": user(who), "chat_instance": "x", "data": data,
            "message": message(on.id, json!({ "id": 1, "is_bot": true, "first_name": "b" }), CHAT, &on.text),
        });
        self.telegram.update(&["claude"], "callback_query", query);
    }

    /// The first post whose text contains `needle`.
    #[track_caller]
    pub fn post(&self, needle: &str) -> Sent {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(post) = self.telegram.sent().into_iter().find(|s| s.text.contains(needle)) {
                return post;
            }
            if Instant::now() > end {
                panic!("no post with {needle:?}\nposts: {:#?}\nlog:\n{}", self.telegram.sent(), self.log());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn posted(&self, needle: &str) -> usize {
        self.telegram.sent().iter().filter(|s| s.text.contains(needle)).count()
    }

    /// Log entries of one agent: time and data.
    pub fn events(&self, agent: &str, event: &str) -> Vec<(u64, Value)> {
        let text = std::fs::read_to_string(self.dir.path().join(agent).join("log.jsonl")).unwrap_or_default();
        text.lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|v| v["event"] == event)
            .map(|v| (v["t"].as_u64().unwrap(), v["data"].clone()))
            .collect()
    }

    /// Wait for the `n`th event of a kind, counted from 1.
    #[track_caller]
    pub fn event(&self, agent: &str, event: &str, n: usize) -> (u64, Value) {
        wait(&format!("{event} of {agent}"), || self.events(agent, event).get(n - 1).cloned())
    }

    /// Texts of all prompts an agent was given.
    pub fn prompts(&self, agent: &str) -> Vec<String> {
        self.events(agent, "prompt").into_iter().map(|(_, d)| d["text"].as_str().unwrap().to_owned()).collect()
    }
}

impl Drop for Team {
    fn drop(&mut self) {
        if let Some(mut process) = self.process.take() {
            let _ = Command::new("kill").arg(process.id().to_string()).status();
            let _ = process.wait();
        }
    }
}

/// An agent reply that ends with an action block.
pub fn act(text: &str, actions: Value) -> String {
    format!("{text}\n```team\n{actions}\n```")
}
