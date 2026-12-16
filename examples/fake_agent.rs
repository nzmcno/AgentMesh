//! A scripted stand-in for the real agent programs, used by the integration
//! tests. It speaks ACP (`fake_agent acp`) and the Codex App Server protocol
//! (`fake_agent app-server`), written out by hand so that a mistake in our
//! clients is not mirrored here.
//!
//! `FAKE_DIR` holds `rules.json`, a list of `{"when": "...", "do": [...]}`. The
//! first rule whose text occurs in the prompt decides what happens; without one
//! the agent answers "ok". Everything noteworthy is appended to `log.jsonl`.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn now_ms() -> u64 {
    u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap()
}

#[derive(Default)]
struct State {
    cancelled: bool,
    answers: HashMap<u64, Value>,
    next_request: u64,
    /// ACP answers the prompt request itself when the turn is over.
    prompt_id: Value,
}

struct Agent {
    dir: PathBuf,
    codex: bool,
    options: Value,
    state: Mutex<State>,
    changed: Condvar,
    out: Mutex<std::io::Stdout>,
}

impl Agent {
    fn log(&self, event: &str, data: Value) {
        let line = json!({ "t": now_ms(), "pid": std::process::id(), "event": event, "data": data });
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join("log.jsonl")).unwrap();
        // One write call, so lines of several processes do not mix.
        file.write_all(format!("{line}\n").as_bytes()).unwrap();
    }

    fn raw(&self, line: &str) {
        let mut out = self.out.lock().unwrap();
        // The reader may be gone, which is not our problem.
        let _ = writeln!(out, "{line}").and_then(|()| out.flush());
    }

    fn send(&self, mut message: Value) {
        if !self.codex {
            message["jsonrpc"] = json!("2.0");
        }
        self.raw(&message.to_string());
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(json!({ "method": method, "params": params }));
    }

    /// Send a request and wait for its answer or for a cancellation.
    fn request(&self, method: &str, params: Value) -> Option<Value> {
        let mut state = self.state.lock().unwrap();
        state.next_request += 1;
        let id = state.next_request;
        self.send(json!({ "id": id, "method": method, "params": params }));
        loop {
            if let Some(answer) = state.answers.remove(&id) {
                return Some(answer);
            }
            // ACP clients have to answer open requests even when they cancel.
            if state.cancelled && self.codex {
                return None;
            }
            state = self.changed.wait(state).unwrap();
        }
    }

    /// Returns false if the turn was cancelled meanwhile.
    fn sleep(&self, ms: u64) -> bool {
        let state = self.state.lock().unwrap();
        let time = Duration::from_millis(ms);
        let (state, _) = self.changed.wait_timeout_while(state, time, |s| !s.cancelled).unwrap();
        !state.cancelled
    }

    // ---- sessions, kept on disk like the real ones -------------------------

    fn sessions(&self) -> Vec<String> {
        let text = std::fs::read_to_string(self.dir.join("sessions")).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }

    fn new_session(&self) -> String {
        let id = format!("s-{}-{}", std::process::id(), self.sessions().len());
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join("sessions")).unwrap();
        writeln!(file, "{id}").unwrap();
        self.log("session_new", json!(id));
        id
    }

    fn resume(&self, id: &Value) -> bool {
        let known = self.sessions().iter().any(|s| Some(s.as_str()) == id.as_str());
        self.log("session_resume", json!({ "id": id, "known": known }));
        known
    }

    // ---- a turn --------------------------------------------------------------

    fn script(&self, prompt: &str) -> Vec<Value> {
        let text = std::fs::read_to_string(self.dir.join("rules.json")).unwrap_or("[]".into());
        let rules: Vec<Value> = serde_json::from_str(&text).unwrap();
        // Background such as earlier messages must not trigger a rule.
        let (_, task) = prompt.rsplit_once("For you now:").unwrap_or(("", prompt));
        let rule = rules.iter().find(|r| task.contains(r["when"].as_str().unwrap()));
        rule.map_or_else(|| vec![json!({ "say": "ok" })], |r| r["do"].as_array().unwrap().clone())
    }

    fn turn(&self, session: &str, prompt: &str) {
        self.log("prompt", json!({ "session": session, "text": prompt }));
        let mut failure = None;
        for step in self.script(prompt) {
            let (name, value) = step.as_object().unwrap().iter().next().unwrap();
            let go_on = match name.as_str() {
                "say" => {
                    self.say(session, value.as_str().unwrap());
                    true
                }
                "sleep" => self.sleep(value.as_u64().unwrap()),
                "hang" => loop {
                    std::thread::sleep(Duration::from_secs(60));
                },
                "crash" => {
                    eprintln!("{}", value.as_str().unwrap());
                    std::process::exit(3);
                }
                "garbage" => {
                    self.raw(value.as_str().unwrap());
                    true
                }
                "flood" => {
                    for i in 0..value.as_u64().unwrap() {
                        self.progress(session, &format!("step {i}"));
                    }
                    true
                }
                "child" => {
                    let mut child = std::process::Command::new("/bin/sh")
                        .args(["-c", "trap '' TERM; sleep 600 & wait"])
                        .spawn()
                        .unwrap();
                    self.log("child", json!(child.id()));
                    std::thread::spawn(move || child.wait());
                    true
                }
                "write" => {
                    let path = value["path"].as_str().unwrap();
                    std::fs::write(path, value["text"].as_str().unwrap()).unwrap();
                    true
                }
                "ask" => {
                    let answer = self.ask(session, value);
                    self.log("permission", json!(answer));
                    // Like OpenCode 2, which then gives up the whole turn.
                    if answer == "no" && self.options["refusal_ends_turn"] == json!(true) {
                        self.state.lock().unwrap().cancelled = true;
                        break;
                    }
                    answer != "cancelled"
                }
                "fail" => {
                    failure = Some(value.clone());
                    false
                }
                other => panic!("unknown step {other}"),
            };
            if !go_on {
                break;
            }
        }
        let cancelled = std::mem::take(&mut self.state.lock().unwrap().cancelled);
        self.log("turn_end", json!({ "cancelled": cancelled }));
        self.end(session, cancelled, failure);
    }

    fn say(&self, session: &str, text: &str) {
        if self.codex {
            let item = json!({ "type": "agentMessage", "id": "m", "text": text, "phase": "final_answer" });
            self.notify("item/completed", json!({ "threadId": session, "turnId": "t", "item": item }));
            return;
        }
        // In two pieces, as real agents stream.
        let middle = (text.len() / 2..=text.len()).find(|i| text.is_char_boundary(*i)).unwrap();
        for part in [&text[..middle], &text[middle..]] {
            let update = json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": part } });
            self.notify("session/update", json!({ "sessionId": session, "update": update }));
        }
    }

    fn progress(&self, session: &str, title: &str) {
        if self.codex {
            let item = json!({ "type": "commandExecution", "id": title, "command": title });
            self.notify("item/started", json!({ "threadId": session, "turnId": "t", "item": item }));
        } else {
            let update = json!({ "sessionUpdate": "tool_call", "toolCallId": title, "title": title, "kind": "other" });
            self.notify("session/update", json!({ "sessionId": session, "update": update }));
        }
    }

    /// `{"kind": "edit", "path": "…"}` or `{"kind": "execute", "command": "…"}`
    fn ask(&self, session: &str, what: &Value) -> String {
        let cwd = std::env::current_dir().unwrap();
        if self.codex {
            let (method, params) = if what["kind"] == "edit" {
                let changes = json!([{ "path": what["path"], "diff": "+x", "kind": { "type": "add" } }]);
                let item = json!({ "type": "fileChange", "id": "f", "changes": changes });
                self.notify("item/started", json!({ "threadId": session, "turnId": "t", "item": item }));
                ("item/fileChange/requestApproval", json!({ "threadId": session, "turnId": "t", "itemId": "f" }))
            } else {
                let params = json!({
                    "threadId": session, "turnId": "t", "itemId": "c", "command": what["command"], "cwd": cwd,
                });
                ("item/commandExecution/requestApproval", params)
            };
            let answer = self.request(method, params);
            return answer.map_or("cancelled".into(), |a| a["result"]["decision"].as_str().unwrap().to_owned());
        }
        let mut call = json!({ "toolCallId": "tool-1", "title": "a tool", "kind": what["kind"] });
        if let Some(path) = what["path"].as_str() {
            call["locations"] = json!([{ "path": cwd.join(path) }]);
        }
        if let Some(command) = what["command"].as_str() {
            call["rawInput"] = json!({ "command": command });
        }
        let options = json!([
            { "optionId": "always", "name": "Always", "kind": "allow_always" },
            { "optionId": "once", "name": "Once", "kind": "allow_once" },
            { "optionId": "no", "name": "No", "kind": "reject_once" },
        ]);
        let params = json!({ "sessionId": session, "toolCall": call, "options": options });
        let answer = self.request("session/request_permission", params).unwrap();
        let outcome = &answer["result"]["outcome"];
        outcome["optionId"].as_str().or(outcome["outcome"].as_str()).unwrap().to_owned()
    }

    fn end(&self, session: &str, cancelled: bool, failure: Option<Value>) {
        if self.codex {
            let status = if cancelled {
                "interrupted"
            } else if failure.is_some() {
                "failed"
            } else {
                "completed"
            };
            let turn = json!({ "id": "t", "status": status, "error": failure });
            return self.notify("turn/completed", json!({ "threadId": session, "turn": turn }));
        }
        let id = self.state.lock().unwrap().prompt_id.take();
        match failure {
            Some(error) => self.send(json!({ "id": id, "error": error })),
            None => {
                let reason = if cancelled { "cancelled" } else { "end_turn" };
                self.send(json!({ "id": id, "result": { "stopReason": reason } }));
            }
        }
    }

    // ---- requests from the client ----------------------------------------------

    fn handle(self: &Arc<Self>, method: &str, id: Value, params: &Value) {
        let result = match method {
            "initialize" if self.codex => Ok(json!({ "userAgent": "fake" })),
            "initialize" => Ok(json!({
                "protocolVersion": self.options.get("version").unwrap_or(&json!(1)),
                "agentCapabilities": { "loadSession": true, "sessionCapabilities": { "resume": {} } },
            })),
            "account/read" => {
                let kind = self.options["account"].as_str().unwrap_or("chatgpt");
                Ok(json!({ "account": { "type": kind, "planType": "plus" }, "requiresOpenaiAuth": true }))
            }
            "session/new" => {
                let mut reply = self.modes();
                reply["sessionId"] = json!(self.new_session());
                Ok(reply)
            }
            "session/resume" | "session/load" if self.resume(&params["sessionId"]) => Ok(self.modes()),
            "session/resume" | "session/load" => Err(json!({ "code": -32002, "message": "Resource not found" })),
            "session/set_mode" if !self.mode_option() => {
                self.log("mode", params["modeId"].clone());
                Ok(json!({}))
            }
            "session/set_config_option" if self.mode_option() && params["configId"] == json!("mode-id") => {
                self.log("mode", params["value"].clone());
                Ok(self.modes())
            }
            "session/prompt" => {
                self.state.lock().unwrap().prompt_id = id;
                let session = params["sessionId"].as_str().unwrap().to_owned();
                self.begin(session, params["prompt"][0]["text"].as_str().unwrap().to_owned());
                return;
            }
            "thread/start" | "thread/resume" => {
                self.log("sandbox", params["sandbox"].clone());
                if method == "thread/start" {
                    Ok(json!({ "thread": { "id": self.new_session() } }))
                } else if self.resume(&params["threadId"]) {
                    Ok(json!({ "thread": { "id": params["threadId"] } }))
                } else {
                    Err(json!({ "code": -32600, "message": "no rollout found for thread id x" }))
                }
            }
            "turn/start" => {
                self.send(json!({ "id": id, "result": { "turn": { "id": "t", "status": "inProgress" } } }));
                let session = params["threadId"].as_str().unwrap().to_owned();
                self.begin(session, params["input"][0]["text"].as_str().unwrap().to_owned());
                return;
            }
            "turn/interrupt" => {
                self.cancel();
                Ok(json!({}))
            }
            _ => Err(json!({ "code": -32601, "message": "Method not found" })),
        };
        match result {
            Ok(result) => self.send(json!({ "id": id, "result": result })),
            Err(error) => self.send(json!({ "id": id, "error": error })),
        }
    }

    fn mode_option(&self) -> bool {
        self.options["mode_option"] == json!(true)
    }

    /// Like claude-agent-acp, a new session starts in the mode that asks least.
    /// With `mode_option`, modes are offered the way OpenCode does it.
    fn modes(&self) -> Value {
        let ids = ["auto", "plan", "default"];
        if self.mode_option() {
            let choices = ids.map(|id| json!({ "value": id, "name": id }));
            let select = |id: &str, category: &str, options: Value| {
                json!({ "id": id, "name": id, "category": category, "type": "select",
                        "currentValue": options[0]["value"], "options": options })
            };
            let models = json!([{ "value": "plan", "name": "a model with a confusing name" }]);
            return json!({ "configOptions": [select("model", "model", models), select("mode-id", "mode", json!(choices))] });
        }
        let modes = ids.map(|id| json!({ "id": id, "name": id }));
        json!({ "modes": { "currentModeId": "auto", "availableModes": modes } })
    }

    fn begin(self: &Arc<Self>, session: String, prompt: String) {
        self.state.lock().unwrap().cancelled = false;
        let agent = self.clone();
        std::thread::spawn(move || agent.turn(&session, &prompt));
    }

    fn cancel(&self) {
        self.log("cancel", json!(null));
        self.state.lock().unwrap().cancelled = true;
        self.changed.notify_all();
    }
}

fn main() {
    let kind = std::env::args().nth(1).unwrap_or_default();
    let leaked: Vec<String> = std::env::vars().filter(|(_, v)| v.contains("bot-secret")).map(|(k, _)| k).collect();
    if kind == "--version" {
        assert!(leaked.is_empty(), "got a bot token");
        return println!("fake-agent 1.2.3");
    }
    let dir = PathBuf::from(std::env::var("FAKE_DIR").expect("FAKE_DIR"));
    let options = std::fs::read_to_string(dir.join("options.json")).unwrap_or("{}".into());
    let agent = Arc::new(Agent {
        dir,
        codex: kind == "app-server",
        options: serde_json::from_str(&options).unwrap(),
        state: Mutex::default(),
        changed: Condvar::new(),
        out: Mutex::new(std::io::stdout()),
    });
    agent.log("start", json!({ "cwd": std::env::current_dir().unwrap(), "leaked": leaked }));

    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let message: Value = serde_json::from_str(&line).unwrap();
        // Codex speaks JSON-RPC without the version field, ACP with it.
        assert_eq!(message.get("jsonrpc").is_none(), agent.codex, "{line}");
        match message["method"].as_str() {
            Some("session/cancel") => agent.cancel(),
            Some("initialized") => {}
            Some(method) => agent.handle(method, message["id"].clone(), &message["params"]),
            // The answer to a line nobody could read has no id.
            None if message["id"].is_null() => agent.log("complaint", message["error"].clone()),
            None => {
                let mut state = agent.state.lock().unwrap();
                state.answers.insert(message["id"].as_u64().unwrap(), message);
                agent.changed.notify_all();
            }
        }
    }
    agent.log("eof", json!(null));
}
