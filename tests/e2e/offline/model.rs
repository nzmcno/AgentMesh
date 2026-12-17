//! An imitation of the model behind an agent program. The program itself is the
//! real one; it only believes that this is its provider. So everything between
//! it and us can be tested without an account and without a network.
//!
//! It speaks as much of two APIs as the programs need, Responses for Codex and
//! Chat Completions for OpenCode, and follows the same kind of script as the
//! scripted agents: the first rule whose `when` occurs in what is asked for now.

use crate::support::read_request;
use serde_json::{Value, json};
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct Model {
    pub url: String,
    rules: Arc<Mutex<Value>>,
    seen: Arc<Mutex<Vec<Seen>>>,
}

/// One request of a program.
struct Seen {
    entries: Vec<Entry>,
    tools: Vec<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Role {
    User,
    Assistant,
    /// What a tool gave back.
    Output,
    Other,
}

struct Entry {
    role: Role,
    text: String,
}

#[derive(Clone, Copy)]
enum Api {
    Responses,
    Chat,
}

enum Reply {
    Say(String),
    /// Whether it is one of our tools, its name and its arguments.
    Call(bool, String, String),
    Refuse(u64, Value),
    /// An answer that never comes to its end.
    Hang,
}

impl Model {
    /// Each step is one of: `say`, `recall` (say it only if the conversation
    /// has it already), `tool` (one of ours), `call` (one of the program's
    /// own), `refuse` (the request, with a status and an error) and `hang`.
    /// `$OUTPUT` is what the last step gave back.
    pub fn start(rules: Value) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let this = Self { url, rules: Arc::new(Mutex::new(rules)), seen: Arc::default() };
        let server = this.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let server = server.clone();
                std::thread::spawn(move || server.serve(stream));
            }
        });
        this
    }

    pub fn teach(&self, rules: Value) {
        *self.rules.lock().unwrap() = rules;
    }

    /// Everything that tools and commands gave back to the model.
    pub fn outputs(&self) -> Vec<String> {
        let seen = self.seen.lock().unwrap();
        let last = seen.iter().filter_map(|s| s.entries.last());
        last.filter(|e| e.role == Role::Output).map(|e| e.text.clone()).collect()
    }

    /// The tools the model was offered, in each request.
    pub fn offered(&self) -> Vec<Vec<String>> {
        self.seen.lock().unwrap().iter().map(|s| s.tools.clone()).collect()
    }

    fn serve(&self, mut stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        while let Some((path, body)) = read_request(&mut reader) {
            let api = match path.rsplit('/').next() {
                Some("responses") => Api::Responses,
                Some("completions") => Api::Chat,
                _ => {
                    let _ = stream.write_all(b"HTTP/1.1 404 X\r\ncontent-length: 0\r\n\r\n");
                    continue;
                }
            };
            let seen = api.read(&body);
            // Such as finding a title for the session, in the background.
            let aside = seen.tools.is_empty();
            let reply = if aside { Reply::Say("A title".into()) } else { self.reply(&seen.entries) };
            let n = {
                let mut all = self.seen.lock().unwrap();
                if !aside {
                    all.push(seen);
                }
                all.len()
            };
            let (head, body) = match reply {
                Reply::Refuse(status, error) => {
                    (format!("{status} X\r\ncontent-type: application/json"), json!({ "error": error }).to_string())
                }
                Reply::Hang => {
                    let head = "HTTP/1.1 200 X\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
                    let _ = stream.write_all((head.to_owned() + &api.begin(n)).as_bytes());
                    // Until the program hangs up.
                    let _ = reader.read(&mut [0]);
                    return;
                }
                reply => ("200 X\r\ncontent-type: text/event-stream".into(), api.begin(n) + &api.write(n, reply)),
            };
            let head = format!("HTTP/1.1 {head}\r\ncontent-length: {}\r\n\r\n", body.len());
            if stream.write_all((head + &body).as_bytes()).is_err() {
                return;
            }
        }
    }

    fn reply(&self, entries: &[Entry]) -> Reply {
        let asked = entries.iter().rposition(|e| e.role == Role::User).unwrap();
        let prompt = &entries[asked].text;
        let (_, task) = prompt.rsplit_once("For you now:").unwrap_or(("", prompt));
        let outputs: Vec<&Entry> = entries[asked..].iter().filter(|e| e.role == Role::Output).collect();

        let rules = self.rules.lock().unwrap();
        let rule = rules.as_array().unwrap().iter().find(|r| task.contains(r["when"].as_str().unwrap()));
        let step = rule.and_then(|r| r["do"].get(outputs.len())).cloned().unwrap_or(json!({ "say": "ok" }));
        let (name, value) = step.as_object().unwrap().iter().next().unwrap();
        let reviewed = task.split("and reviewed \"").nth(1).and_then(|t| t.split('"').next()).unwrap_or_default();
        let call = |ours: bool| {
            let arguments = value["arguments"].to_string().replace("$REVIEWED", reviewed);
            Reply::Call(ours, value["name"].as_str().unwrap().to_owned(), arguments)
        };
        match name.as_str() {
            "say" => {
                let output = outputs.last().map_or("", |e| e.text.as_str());
                Reply::Say(value.as_str().unwrap().replace("$OUTPUT", output))
            }
            "recall" => {
                let word = value.as_str().unwrap();
                let said = entries[..asked].iter().any(|e| e.role == Role::Assistant && e.text.contains(word));
                Reply::Say(if said { word } else { "I do not know." }.to_owned())
            }
            "tool" => call(true),
            "call" => call(false),
            "refuse" => Reply::Refuse(value["status"].as_u64().unwrap(), value["error"].clone()),
            "hang" => Reply::Hang,
            other => panic!("unknown step {other}"),
        }
    }
}

impl Api {
    fn read(self, body: &Value) -> Seen {
        let items = body[if matches!(self, Self::Chat) { "messages" } else { "input" }].as_array().unwrap();
        let entries = items.iter().map(|item| {
            let role = match item["role"].as_str() {
                Some("user") => Role::User,
                Some("assistant") => Role::Assistant,
                Some("tool") => Role::Output,
                _ if item["type"] == "function_call_output" => Role::Output,
                _ => Role::Other,
            };
            let text = match &item[if item["output"].is_null() { "content" } else { "output" }] {
                Value::String(text) => text.clone(),
                Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
                other => other.to_string(),
            };
            Entry { role, text }
        });
        let entries = entries.collect();
        let name = |tool: &Value| tool["name"].as_str().or(tool["function"]["name"].as_str()).map(str::to_owned);
        let mut tools = Vec::new();
        for tool in body["tools"].as_array().into_iter().flatten() {
            // Codex puts the tools of a server together, below its name.
            if let Some(inner) = tool["tools"].as_array() {
                let server = name(tool).unwrap().replace("mcp__", "");
                tools.extend(inner.iter().filter_map(name).map(|name| format!("{server}_{name}")));
            } else {
                tools.extend(name(tool));
            }
        }
        Seen { entries, tools }
    }

    fn event(self, event: &Value) -> String {
        match self {
            Self::Responses => format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()),
            Self::Chat => format!("data: {event}\n\n"),
        }
    }

    fn chunk(n: usize, delta: &Value, reason: Option<&str>) -> Value {
        let choice = json!({ "index": 0, "delta": delta, "finish_reason": reason });
        json!({ "id": format!("r{n}"), "object": "chat.completion.chunk", "model": "imitation", "choices": [choice] })
    }

    fn begin(self, n: usize) -> String {
        self.event(&match self {
            Self::Responses => json!({ "type": "response.created", "response": { "id": format!("r{n}") } }),
            Self::Chat => Self::chunk(n, &json!({ "role": "assistant", "content": "" }), None),
        })
    }

    fn write(self, n: usize, reply: Reply) -> String {
        match self {
            Self::Responses => {
                let item = match reply {
                    Reply::Call(ours, name, arguments) => {
                        let mut item = json!({
                            "type": "function_call", "call_id": format!("i{n}"), "name": name, "arguments": arguments,
                        });
                        if ours {
                            item["namespace"] = "mcp__clawmesh".into();
                        }
                        item
                    }
                    Reply::Say(text) => {
                        let content = json!([{ "type": "output_text", "text": text }]);
                        json!({ "type": "message", "id": format!("i{n}"), "role": "assistant", "content": content })
                    }
                    Reply::Refuse(..) | Reply::Hang => unreachable!("these are no answers"),
                };
                let usage = json!({
                    "input_tokens": 1, "input_tokens_details": null, "output_tokens": 1,
                    "output_tokens_details": null, "total_tokens": 2,
                });
                let response = json!({ "id": format!("r{n}"), "usage": usage });
                self.event(&json!({ "type": "response.output_item.done", "item": item }))
                    + &self.event(&json!({ "type": "response.completed", "response": response }))
            }
            Self::Chat => {
                let (delta, reason) = match reply {
                    Reply::Call(ours, name, arguments) => {
                        // OpenCode wants its model to write code that calls
                        // the tools of servers.
                        let (name, arguments) = if ours {
                            let code = format!("return await tools.clawmesh.{name}({arguments})");
                            ("execute".to_owned(), json!({ "code": code }).to_string())
                        } else {
                            (name, arguments)
                        };
                        let function = json!({ "name": name, "arguments": arguments });
                        let call =
                            json!({ "index": 0, "id": format!("i{n}"), "type": "function", "function": function });
                        (json!({ "tool_calls": [call] }), "tool_calls")
                    }
                    Reply::Say(text) => (json!({ "content": text }), "stop"),
                    Reply::Refuse(..) | Reply::Hang => unreachable!("these are no answers"),
                };
                let mut last = Self::chunk(n, &json!({}), Some(reason));
                last["usage"] = json!({ "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 });
                self.event(&Self::chunk(n, &delta, None)) + &self.event(&last) + "data: [DONE]\n\n"
            }
        }
    }
}
