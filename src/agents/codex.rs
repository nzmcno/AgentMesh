//! Native client for `codex app-server` over stdio.
//!
//! The wire format is JSON-RPC without the `jsonrpc` field, one object per
//! line. Message shapes follow `codex app-server generate-json-schema` of
//! codex-cli 0.174.0; what is used here is the same in 0.178.0.

use futures_util::StreamExt;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_util::codec::{FramedRead, LinesCodec};
use tokio_util::sync::CancellationToken;

use super::process::{self, MAX_FRAME, Process};
use super::{
    AgentEvent, Connection, Context, ErrorKind, Operation, PermissionRequest, TOOL_SERVER, Turn, TurnError, fields,
};
use crate::domain::{Access, clip};
use crate::policy::visible;

/// Fields of a command approval that say nothing about what would happen: ids,
/// Codex' own reading of the command, and offers that we never take up.
const COMMAND_FIELDS: [&str; 11] = [
    "command",
    "approvalId",
    "availableDecisions",
    "commandActions",
    "environmentId",
    "itemId",
    "proposedExecpolicyAmendment",
    "proposedNetworkPolicyAmendments",
    "startedAtMs",
    "threadId",
    "turnId",
];

pub struct Codex {
    process: Process,
    stdin: ChildStdin,
    /// Not written yet. Lives here because `idle` is dropped when a turn comes
    /// in: half a line would spoil the next message.
    unsent: VecDeque<u8>,
    lines: FramedRead<ChildStdout, LinesCodec>,
    next_id: i64,
    thread: Option<String>,
    /// Answers from the owner, on their way back to Codex: request id, allowed.
    answers: JoinSet<(Value, bool)>,
}

struct Running<'a> {
    cx: &'a Context,
    turn: &'a Turn,
    codex_turn: Option<String>,
    /// Last message marked as the final answer, and last message of any kind.
    answer: Option<String>,
    message: Option<String>,
    /// Paths and diffs of announced file changes, by item id.
    changes: HashMap<String, Value>,
    end: Option<Result<(), TurnError>>,
}

impl Connection for Codex {
    async fn start(cx: &Context, cancel: &CancellationToken) -> Result<Self, TurnError> {
        let (process, stdin, stdout) =
            process::spawn(&cx.spec, &cx.workspace).map_err(|e| TurnError::new(ErrorKind::Start, format!("{e:#}")))?;
        let mut this = Self::new(process, stdin, stdout);
        match this.handshake(cx, cancel).await {
            Ok(()) => Ok(this),
            Err(e) => {
                this.shutdown(Duration::from_millis(200)).await;
                Err(e)
            }
        }
    }

    async fn run(&mut self, cx: &Context, turn: &Turn) -> Result<String, TurnError> {
        let setup_deadline = Instant::now() + cx.start_timeout;
        let fresh = self.open_thread(cx, turn, setup_deadline).await?;
        let Some(thread) = self.thread.clone() else {
            return Err(TurnError::new(ErrorKind::Start, "no thread"));
        };
        let text = if fresh { format!("{}\n\n{}", turn.preamble, turn.prompt) } else { turn.prompt.clone() };
        let mut running =
            Running { cx, turn, codex_turn: None, answer: None, message: None, changes: HashMap::new(), end: None };
        let result = self.run_turn(&thread, &text, &mut running).await;
        self.answers.abort_all();
        while self.answers.join_next().await.is_some() {}
        result.map_err(TurnError::sent)?;
        Ok(running.answer.or(running.message).unwrap_or_default())
    }

    async fn idle(&mut self) {
        loop {
            tokio::select! {
                _ = self.process.exited() => return,
                line = self.lines.next() => {
                    let Some(Ok(line)) = line else { return };
                    if let Some(request) = parse(&line).filter(is_request) {
                        let _ = self.refuse(&request).await;
                    }
                }
            }
        }
    }

    async fn shutdown(self, grace: Duration) {
        let Self { process, stdin, .. } = self;
        drop(stdin);
        process.shutdown(grace).await;
    }
}

impl Codex {
    fn new(process: Process, stdin: ChildStdin, stdout: ChildStdout) -> Self {
        Self {
            process,
            stdin,
            unsent: VecDeque::new(),
            lines: FramedRead::new(stdout, LinesCodec::new_with_max_length(MAX_FRAME)),
            next_id: 0,
            thread: None,
            answers: JoinSet::new(),
        }
    }

    async fn handshake(&mut self, cx: &Context, cancel: &CancellationToken) -> Result<(), TurnError> {
        let deadline = Instant::now() + cx.start_timeout;
        let info = json!({
            "clientInfo": { "name": "clawmesh", "title": "ClawMesh", "version": env!("CARGO_PKG_VERSION") }
        });
        self.call("initialize", info, deadline, cancel).await?;
        self.send(json!({ "method": "initialized" })).await
    }

    /// How Codex is signed in, without naming the account. `Err` if it must not
    /// be used like this.
    pub async fn check_account(&mut self, cx: &Context, cancel: &CancellationToken) -> Result<String, TurnError> {
        let deadline = Instant::now() + cx.start_timeout;
        let reply = self.call("account/read", json!({ "refreshToken": false }), deadline, cancel).await?;
        let account = &reply["account"];
        match account["type"].as_str() {
            Some("chatgpt") => {
                Ok(format!("ChatGPT sign-in, plan {}", account["planType"].as_str().unwrap_or("unknown")))
            }
            Some(other) if cx.settings.allow_api_key => Ok(format!("{other} sign-in, billed per use")),
            Some(other) => Err(TurnError::new(
                ErrorKind::Auth,
                format!(
                    "Codex uses a {other} sign-in, not a ChatGPT plan. Set allow_api_key = true to accept per-use billing."
                ),
            )),
            None if reply["requiresOpenaiAuth"] == json!(false) => Ok("no OpenAI sign-in needed".into()),
            None => Err(TurnError::new(ErrorKind::Auth, "run `codex login` as the service user")),
        }
    }

    /// Returns true if a new thread was started.
    async fn open_thread(&mut self, cx: &Context, turn: &Turn, deadline: Instant) -> Result<bool, TurnError> {
        if self.thread.is_some() && self.thread == turn.session {
            return Ok(false);
        }
        self.thread = None;
        self.check_account(cx, &turn.cancel).await?;
        let settings = |extra: Value| {
            let mut params = json!({
                "cwd": cx.workspace,
                "sandbox": match turn.access { Access::ReadOnly => "read-only", Access::Write => "workspace-write" },
                "approvalPolicy": "on-request",
                "approvalsReviewer": "user",
                "config": thread_config(cx),
            });
            if let (Some(params), Value::Object(extra)) = (params.as_object_mut(), extra) {
                params.extend(extra);
            }
            params
        };

        if let Some(id) = &turn.session {
            let params = settings(json!({ "threadId": id, "excludeTurns": true }));
            match self.call("thread/resume", params, deadline, &turn.cancel).await {
                Ok(_) => {
                    self.thread = Some(id.clone());
                    cx.emit(AgentEvent::Session { turn: turn.id, native_id: id.clone(), fresh: false }).await;
                    return Ok(false);
                }
                // The error code is generic, only the text tells "gone" from trouble.
                Err(e)
                    if e.kind == ErrorKind::Agent
                        && (e.message.contains("no rollout found") || e.message.contains("invalid session id")) =>
                {
                    tracing::warn!(agent = %cx.agent, error = %e, "thread is gone, starting a new one");
                }
                Err(e) => return Err(e),
            }
        }
        let reply = self.call("thread/start", settings(json!({})), deadline, &turn.cancel).await?;
        let id = reply["thread"]["id"]
            .as_str()
            .ok_or_else(|| TurnError::new(ErrorKind::Unsupported, "thread/start returned no thread id"))?
            .to_owned();
        self.thread = Some(id.clone());
        cx.emit(AgentEvent::Session { turn: turn.id, native_id: id, fresh: true }).await;
        Ok(true)
    }

    async fn run_turn(&mut self, thread: &str, text: &str, running: &mut Running<'_>) -> Result<(), TurnError> {
        let (cx, turn) = (running.cx, running.turn);
        let sandbox = match turn.access {
            Access::ReadOnly => json!({ "type": "readOnly", "networkAccess": false }),
            Access::Write => json!({
                "type": "workspaceWrite", "writableRoots": [cx.workspace], "networkAccess": false,
            }),
        };
        let start = self
            .request(
                "turn/start",
                json!({
                    "threadId": thread,
                    "input": [{ "type": "text", "text": text }],
                    "cwd": cx.workspace,
                    "sandboxPolicy": sandbox,
                    "approvalPolicy": "on-request",
                    "approvalsReviewer": "user",
                }),
            )
            .await?;

        let mut deadline = Instant::now() + cx.turn_timeout;
        let (mut cancelling, mut interrupt_sent) = (false, false);
        loop {
            if let Some(end) = running.end.take() {
                return end;
            }
            if cancelling
                && !interrupt_sent
                && let Some(id) = &running.codex_turn
            {
                interrupt_sent = true;
                self.request("turn/interrupt", json!({ "threadId": thread, "turnId": id })).await?;
            }
            tokio::select! {
                biased;
                () = turn.cancel.cancelled(), if !cancelling => {
                    cancelling = true;
                    deadline = Instant::now() + cx.cancel_grace;
                }
                Some(answer) = self.answers.join_next() => {
                    if let Ok((id, allowed)) = answer {
                        // "cancel" would end the whole turn, "decline" only this step.
                        let decision = if allowed { "accept" } else { "decline" };
                        self.send(json!({ "id": id, "result": { "decision": decision } })).await?;
                    }
                }
                line = self.lines.next() => {
                    let Some(message) = self.read(line).await? else { continue };
                    if is_request(&message) {
                        self.server_request(message, running).await?;
                    } else if message.get("id").is_some() {
                        if message["id"] == json!(start) {
                            let reply = result_of(message)?;
                            running.codex_turn = reply["turn"]["id"].as_str().map(str::to_owned);
                        }
                    } else {
                        running.notification(&message, thread).await;
                    }
                }
                () = sleep_until(deadline) => {
                    let why = if cancelling { "did not react to the cancellation" } else { "no answer within the time limit" };
                    return Err(TurnError::new(ErrorKind::Timeout, why));
                }
            }
        }
    }

    async fn server_request(&mut self, message: Value, running: &mut Running<'_>) -> Result<(), TurnError> {
        let params = &message["params"];
        let request = match message["method"].as_str().unwrap_or_default() {
            "item/commandExecution/requestApproval" => {
                let command = params["command"].as_str().unwrap_or("(command not given)");
                let more = fields(params, &COMMAND_FIELDS);
                PermissionRequest {
                    operation: Operation::Execute,
                    summary: visible(&format!("$ {command}{more}")),
                    detail: params.to_string(),
                    paths: vec![],
                }
            }
            "item/fileChange/requestApproval" => {
                let item = params["itemId"].as_str().unwrap_or_default();
                let changes = running.changes.get(item).cloned().unwrap_or(Value::Null);
                // A wider grant is more than these files, so it is not "just an edit".
                let paths = if params["grantRoot"].is_null() {
                    changed_paths(&changes, &running.cx.workspace).unwrap_or_default()
                } else {
                    vec![]
                };
                let more = fields(params, &["itemId", "startedAtMs", "threadId", "turnId"]);
                PermissionRequest {
                    operation: Operation::Edit,
                    summary: visible(&format!("change files:{}{more}", describe(&changes))),
                    detail: json!({ "request": params, "changes": changes }).to_string(),
                    paths,
                }
            }
            _ => return self.refuse(&message).await,
        };
        let id = message["id"].clone();
        let (reply, answer) = oneshot::channel();
        running.cx.emit(AgentEvent::Permission { turn: running.turn.id, request, reply }).await;
        self.answers.spawn(async move { (id, answer.await.unwrap_or(false)) });
        Ok(())
    }

    /// Answer a request we do not offer to the owner with "no".
    async fn refuse(&mut self, message: &Value) -> Result<(), TurnError> {
        let result = match message["method"].as_str().unwrap_or_default() {
            "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                json!({ "decision": "decline" })
            }
            "item/permissions/requestApproval" => json!({ "permissions": {} }),
            "item/tool/requestUserInput" => json!({ "answers": {} }),
            "mcpServer/elicitation/request" => json!({ "action": "decline" }),
            method => {
                let error = json!({ "code": -32601, "message": format!("{method} is not supported by this client") });
                return self.send(json!({ "id": message["id"], "error": error })).await;
            }
        };
        self.send(json!({ "id": message["id"], "result": result })).await
    }

    /// Send a request and return its result; only used while no turn is running.
    async fn call(
        &mut self,
        method: &str,
        params: Value,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Value, TurnError> {
        let id = self.request(method, params).await?;
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(TurnError::new(ErrorKind::Cancelled, "")),
                line = self.lines.next() => {
                    let Some(message) = self.read(line).await? else { continue };
                    if is_request(&message) {
                        self.refuse(&message).await?;
                    } else if message["id"] == json!(id) {
                        return result_of(message);
                    }
                }
                () = sleep_until(deadline) => {
                    return Err(TurnError::new(ErrorKind::Timeout, format!("no reply to {method}")));
                }
            }
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<i64, TurnError> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({ "id": id, "method": method, "params": params })).await?;
        Ok(id)
    }

    /// Safe to cancel: what is left of the line goes out before the next one.
    async fn send(&mut self, message: Value) -> Result<(), TurnError> {
        self.unsent.extend(format!("{message}\n").into_bytes());
        match timeout(Duration::from_secs(10), self.stdin.write_all_buf(&mut self.unsent)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(self.crashed().await),
            Err(_) => Err(TurnError::new(ErrorKind::Timeout, "stopped reading its input")),
        }
    }

    /// Unparseable lines are skipped; a closed or broken stream is an error.
    async fn read(
        &mut self,
        line: Option<Result<String, tokio_util::codec::LinesCodecError>>,
    ) -> Result<Option<Value>, TurnError> {
        match line {
            Some(Ok(line)) => {
                let message = parse(&line);
                if message.is_none() && !line.trim().is_empty() {
                    tracing::warn!("codex sent a line that is not a JSON object, ignored");
                }
                Ok(message)
            }
            Some(Err(e)) => Err(TurnError::new(ErrorKind::Crashed, format!("unreadable output: {e}"))),
            None => Err(self.crashed().await),
        }
    }

    async fn crashed(&mut self) -> TurnError {
        TurnError::new(ErrorKind::Crashed, self.process.last_words().await)
    }
}

impl Running<'_> {
    async fn notification(&mut self, message: &Value, thread: &str) {
        let params = &message["params"];
        // Sub-threads may report on the same connection.
        if params["threadId"].as_str().is_some_and(|t| t != thread) {
            return;
        }
        let item = &params["item"];
        match message["method"].as_str().unwrap_or_default() {
            "turn/started" => {
                let id = params["turn"]["id"].as_str().map(str::to_owned);
                self.codex_turn = self.codex_turn.take().or(id);
            }
            "item/started" => {
                let progress = match item["type"].as_str().unwrap_or_default() {
                    "commandExecution" => item["command"].as_str().map(|c| format!("$ {c}")),
                    "fileChange" => {
                        if let Some(id) = item["id"].as_str() {
                            self.changes.insert(id.to_owned(), item["changes"].clone());
                        }
                        Some("editing files".into())
                    }
                    "webSearch" => Some("searching the web".into()),
                    "mcpToolCall" => Some("using a tool".into()),
                    _ => None,
                };
                if let Some(text) = progress {
                    let text = clip(&text, 120);
                    self.cx.emit(AgentEvent::Progress { turn: self.turn.id, text }).await;
                }
            }
            "item/fileChange/patchUpdated" => {
                if let Some(id) = params["itemId"].as_str() {
                    self.changes.insert(id.to_owned(), params["changes"].clone());
                }
            }
            "item/completed" if item["type"] == json!("agentMessage") => {
                let text = item["text"].as_str().unwrap_or_default().to_owned();
                if item["phase"] == json!("final_answer") {
                    self.answer = Some(text);
                } else if !text.trim().is_empty() {
                    self.message = Some(text);
                }
            }
            "turn/completed" => {
                let turn = &params["turn"];
                self.end = Some(match turn["status"].as_str() {
                    Some("completed") => Ok(()),
                    Some("interrupted") if self.turn.cancel.is_cancelled() => {
                        Err(TurnError::new(ErrorKind::Cancelled, ""))
                    }
                    Some("interrupted") => Err(TurnError::new(ErrorKind::Agent, "it stopped by itself")),
                    _ => Err(turn_error(&turn["error"])),
                });
            }
            _ => {}
        }
    }
}

/// Settings for this thread only. The owner's `config.toml` is not touched.
///
/// The folder is named as not trusted. Codex would otherwise trust it by itself
/// as soon as a turn may write there, note that in the owner's settings, and
/// start the programs that the project's own `.codex/config.toml` names.
///
/// Our tools check every call themselves, so Codex need not ask for each one.
/// And it has to wait for them: otherwise the first question of a session goes to
/// the model before our tools are there.
fn thread_config(cx: &Context) -> Value {
    let mut config = json!({ "projects": { cx.workspace.to_string_lossy(): { "trust_level": "untrusted" } } });
    if let Some(tools) = &cx.tools {
        let env: serde_json::Map<String, Value> = tools.env.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        config[format!("mcp_servers.{TOOL_SERVER}")] = json!({
            "command": tools.command, "args": tools.args, "env": env, "default_tools_approval_mode": "approve",
            "required": true,
        });
    }
    config
}

fn parse(line: &str) -> Option<Value> {
    serde_json::from_str(line).ok().filter(Value::is_object)
}

fn is_request(message: &Value) -> bool {
    message.get("id").is_some() && message.get("method").is_some()
}

fn result_of(mut message: Value) -> Result<Value, TurnError> {
    match message.get("error") {
        None => Ok(message["result"].take()),
        Some(error) => {
            let text = error["message"].as_str().unwrap_or("unknown error");
            let kind = match error["code"].as_i64() {
                Some(-32601) => ErrorKind::Unsupported,
                Some(-32001) => ErrorKind::RateLimit,
                _ => ErrorKind::Agent,
            };
            Err(TurnError::new(kind, text))
        }
    }
}

fn turn_error(error: &Value) -> TurnError {
    let text = error["message"].as_str().unwrap_or("the turn failed without a reason");
    let info = &error["codexErrorInfo"];
    // Either a word, or an object named after the problem with the answer of the
    // provider in it.
    let status = info.as_object().and_then(|o| o.values().find_map(|v| v["httpStatusCode"].as_u64()));
    let kind = match (info.as_str(), status) {
        (Some("unauthorized"), _) | (_, Some(401)) => ErrorKind::Auth,
        (_, Some(429)) => ErrorKind::RateLimit,
        (Some(code), _) if code.ends_with("LimitExceeded") || code == "serverOverloaded" => ErrorKind::RateLimit,
        _ => ErrorKind::Agent,
    };
    TurnError::new(kind, text)
}

/// Every file that the changes touch. `None` if there is something among them
/// that we do not know.
fn changed_paths(changes: &Value, workspace: &Path) -> Option<Vec<PathBuf>> {
    let mut paths = vec![];
    for change in changes.as_array()? {
        paths.push(workspace.join(change["path"].as_str()?));
        match (change["kind"]["type"].as_str()?, &change["kind"]["move_path"]) {
            ("add" | "delete" | "update", Value::Null) => {}
            ("update", Value::String(target)) => paths.push(workspace.join(target)),
            _ => return None,
        }
    }
    Some(paths)
}

/// The changes as a person reads them: what happens to which file, and the diff.
fn describe(changes: &Value) -> String {
    let Some(all) = changes.as_array().filter(|all| !all.is_empty()) else { return " (not given)".into() };
    let one = |change: &Value| {
        let field = |name: &str| change[name].as_str().unwrap_or("(not given)");
        let kind = change["kind"]["type"].as_str().unwrap_or("change");
        let target = change["kind"]["move_path"].as_str().map(|to| format!(" and move it to {to}")).unwrap_or_default();
        format!("\n{kind} {}{target}\n{}", field("path"), field("diff").trim_end())
    };
    all.iter().map(one).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_are_classified() {
        let limit = turn_error(&json!({ "message": "slow down", "codexErrorInfo": "usageLimitExceeded" }));
        assert_eq!(limit.kind, ErrorKind::RateLimit);
        let auth = turn_error(&json!({ "message": "no", "codexErrorInfo": "unauthorized" }));
        assert_eq!(auth.kind, ErrorKind::Auth);
        let http = |status: Value| {
            let info = json!({ "httpConnectionFailed": { "httpStatusCode": status } });
            turn_error(&json!({ "message": "x", "codexErrorInfo": info })).kind
        };
        assert_eq!(http(json!(401)), ErrorKind::Auth);
        assert_eq!(http(json!(429)), ErrorKind::RateLimit);
        assert_eq!(http(json!(500)), ErrorKind::Agent);
        assert_eq!(http(Value::Null), ErrorKind::Agent);
        assert!(result_of(json!({ "id": 1, "error": { "code": -32001, "message": "busy" } })).is_err());
    }

    #[tokio::test]
    async fn a_cancelled_send_does_not_damage_the_next_message() {
        let dir = tempfile::tempdir().unwrap();
        let script = "sleep 0.3; exec cat > received";
        let spec = process::Spec::plain("/bin/sh", &["-c", script]);
        let (process, stdin, stdout) = process::spawn(&spec, dir.path()).unwrap();
        let mut codex = Codex::new(process, stdin, stdout);

        // More than a pipe holds, so this stops in the middle of the line.
        let long = json!({ "id": 1, "result": "x".repeat(500_000) });
        assert!(timeout(Duration::from_millis(100), codex.send(long.clone())).await.is_err());
        let short = json!({ "id": 2 });
        codex.send(short.clone()).await.unwrap();

        let Codex { mut process, stdin, .. } = codex;
        drop(stdin);
        process.exited().await;
        let received = std::fs::read_to_string(dir.path().join("received")).unwrap();
        let messages: Vec<Option<Value>> = received.lines().map(parse).collect();
        assert_eq!(messages, [Some(long), Some(short)]);
    }

    #[test]
    fn every_file_of_a_change_counts() {
        let paths = |changes: Value| changed_paths(&changes, Path::new("/w"));
        let add = json!({ "path": "src/a.rs", "diff": "+x", "kind": { "type": "add" } });
        let moved = json!({ "path": "b", "diff": "", "kind": { "type": "update", "move_path": "/etc/cron.d/b" } });
        let all = json!([add, { "path": "c", "kind": { "type": "update", "move_path": null } }, moved]);
        let names = ["/w/src/a.rs", "/w/c", "/w/b", "/etc/cron.d/b"];
        assert_eq!(paths(all.clone()).unwrap(), names.map(PathBuf::from));
        assert!(describe(&all).contains("\nupdate b and move it to /etc/cron.d/b\n"));
        for unknown in [json!({ "type": "link" }), json!({ "type": "add", "move_path": "x" }), Value::Null] {
            assert_eq!(paths(json!([add, { "path": "c", "kind": unknown }])), None, "{unknown}");
        }
        assert_eq!(paths(Value::Null), None);
    }
}
