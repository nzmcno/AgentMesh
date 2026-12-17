//! Agent Client Protocol (v1) client on the official SDK, used for Claude,
//! Antigravity and OpenCode.
//!
//! We own the child process and hand the SDK only its pipes: every wait below
//! is raced against process exit, a deadline and cancellation.

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ContentBlock, EnvVariable, Implementation, InitializeRequest,
    LoadSessionRequest, McpServer, McpServerStdio, Meta, NewSessionRequest, PermissionOptionKind, PromptRequest,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse, ResumeSessionRequest,
    SelectedPermissionOutcome, SessionConfigId, SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigSelectOptions, SessionConfigValueId, SessionId, SessionModeState, SessionNotification, SessionUpdate,
    SetSessionConfigOptionRequest, SetSessionModeRequest, StopReason, TextContent, ToolCallContent, ToolCallUpdate,
    ToolKind,
};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{Agent, Client, Error, ErrorCode, Lines};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until};
use tokio_util::codec::{FramedRead, FramedWrite, LinesCodec, LinesCodecError};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::process::{self, MAX_FRAME, Process};
use super::{
    AgentEvent, Connection, Context, ErrorKind, Operation, PermissionRequest, ReplyText, TOOL_SERVER, Turn, TurnError,
    fields,
};
use crate::domain::{self, clip};
use crate::policy::visible;

enum Incoming {
    Update(Box<SessionUpdate>),
    Permission(Box<(RequestPermissionRequest, Responder<RequestPermissionResponse>)>),
}

pub struct Acp {
    process: Process,
    cx: ConnectionTo<Agent>,
    incoming: mpsc::Receiver<Incoming>,
    /// Runs the protocol; aborting it closes the agent's stdin.
    driver: AbortOnDropHandle<()>,
    capabilities: AgentCapabilities,
    session: Option<SessionId>,
    modes: Modes,
}

/// The modes an agent offers for the open session.
#[derive(Default)]
struct Modes {
    ids: Vec<String>,
    /// The session option that selects one, if the agent offers them that way.
    option: Option<SessionConfigId>,
}

impl Modes {
    fn offered(modes: Option<SessionModeState>, options: Option<Vec<SessionConfigOption>>) -> Self {
        if let Some(modes) = modes {
            let ids = modes.available_modes.iter().map(|mode| mode.id.0.to_string()).collect();
            return Self { ids, option: None };
        }
        let mut options = options.into_iter().flatten();
        let Some(option) = options.find(|o| o.category == Some(SessionConfigOptionCategory::Mode)) else {
            return Self::default();
        };
        let choices = match option.kind {
            SessionConfigKind::Select(select) => match select.options {
                SessionConfigSelectOptions::Ungrouped(choices) => choices,
                SessionConfigSelectOptions::Grouped(groups) => groups.into_iter().flat_map(|g| g.options).collect(),
                _ => vec![],
            },
            _ => vec![],
        };
        Self { ids: choices.iter().map(|c| c.value.0.to_string()).collect(), option: Some(option.id) }
    }
}

/// OpenCode gives up the whole turn when one request is refused. It is then
/// told this, at most [`REMINDERS`] times in a turn.
const REFUSED: &str = "Your last request was refused, and you stopped there. Go on without it, and do not ask for it \
                       again. If you cannot finish without it, say what you need and why.";
const REMINDERS: usize = 3;

/// State of the turn being run, as seen by [`Acp::drive`].
struct Running<'a> {
    cx: &'a Context,
    turn: &'a Turn,
    reply: ReplyText,
    /// Cancelled at the end of the turn, which settles open permission requests.
    over: CancellationToken,
    /// Whether a request was refused since the last prompt.
    refused: Arc<AtomicBool>,
}

impl Connection for Acp {
    async fn start(cx: &Context, cancel: &CancellationToken) -> Result<Self, TurnError> {
        let (process, stdin, stdout) =
            process::spawn(&cx.spec, &cx.workspace).map_err(|e| TurnError::new(ErrorKind::Start, format!("{e:#}")))?;

        let lines = FramedRead::new(stdout, LinesCodec::new_with_max_length(MAX_FRAME)).map(|l| l.map_err(io_error));
        let sink = SinkExt::<String>::sink_map_err(FramedWrite::new(stdin, LinesCodec::new()), io_error);

        // Bounded: a flooding agent is slowed down by its own pipe.
        let (updates, incoming) = mpsc::channel(256);
        let requests = updates.clone();
        let (ready, connected) = oneshot::channel();
        let client = Client
            .v1()
            .on_receive_notification(
                async move |n: SessionNotification, _cx| {
                    let _ = updates.send(Incoming::Update(Box::new(n.update))).await;
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |request: RequestPermissionRequest, responder, _cx| {
                    let _ = requests.send(Incoming::Permission(Box::new((request, responder)))).await;
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            );
        let driver = AbortOnDropHandle::new(tokio::spawn(async move {
            let result = client
                .connect_with(Lines::new(sink, lines), move |cx: ConnectionTo<Agent>| async move {
                    let _ = ready.send(cx);
                    std::future::pending::<Result<(), Error>>().await
                })
                .await;
            if let Err(e) = result {
                tracing::debug!(error = %e, "ACP connection closed");
            }
        }));
        let connection =
            connected.await.map_err(|_| TurnError::new(ErrorKind::Start, "the protocol connection did not open"))?;

        let mut this = Self {
            process,
            cx: connection,
            incoming,
            driver,
            capabilities: AgentCapabilities::default(),
            session: None,
            modes: Modes::default(),
        };
        match this.initialize(cx, cancel).await {
            Ok(()) => Ok(this),
            Err(e) => {
                this.shutdown(Duration::from_millis(200)).await;
                Err(e)
            }
        }
    }

    async fn run(&mut self, cx: &Context, turn: &Turn) -> Result<String, TurnError> {
        let setup_deadline = Instant::now() + cx.start_timeout;
        let fresh = self.open_session(cx, turn, setup_deadline).await?;
        self.select_mode(cx, turn, setup_deadline).await?;
        let Some(session) = self.session.clone() else {
            return Err(TurnError::new(ErrorKind::Start, "no session"));
        };

        let mut text = if fresh { format!("{}\n\n{}", turn.preamble, turn.prompt) } else { turn.prompt.clone() };
        let (reply, over, refused) = (ReplyText::default(), CancellationToken::new(), Arc::default());
        let mut running = Running { cx, turn, reply, over, refused };
        let _settle = running.over.clone().drop_guard();
        let deadline = Instant::now() + cx.turn_timeout;
        let mut reminders = 0;
        let stop_reason = loop {
            let prompt = PromptRequest::new(session.clone(), vec![ContentBlock::Text(TextContent::new(text))]);
            let request = self.cx.send_request(prompt).block_task();
            let response = self
                .drive(request, deadline, &turn.cancel, Some(&mut running), Some(session.clone()))
                .await
                .map_err(TurnError::sent)?;

            // The SDK delivers updates in order, so all of this turn's are queued.
            while let Ok(item) = self.incoming.try_recv() {
                self.handle(item, Some(&mut running)).await;
            }
            let was_refused = running.refused.swap(false, Ordering::Relaxed);
            let gave_up = response.stop_reason == StopReason::Cancelled && !turn.cancel.is_cancelled();
            if !(gave_up && was_refused && reminders < REMINDERS) {
                break response.stop_reason;
            }
            reminders += 1;
            text = REFUSED.to_owned();
            // What it says from here on is its answer.
            running.reply.tool_started();
        };
        match stop_reason {
            StopReason::EndTurn => Ok(running.reply.finish()),
            StopReason::Cancelled if turn.cancel.is_cancelled() => Err(TurnError::new(ErrorKind::Cancelled, "").sent()),
            StopReason::Cancelled => {
                Err(TurnError::new(ErrorKind::Agent, "it stopped by itself, probably because a request was refused")
                    .sent())
            }
            StopReason::Refusal => Err(TurnError::new(ErrorKind::Agent, "the model refused this request").sent()),
            // Cut off by a limit: what is there may still be useful.
            other => Ok(format!("{}\n\n[stopped early: {other:?}]", running.reply.finish())),
        }
    }

    async fn idle(&mut self) {
        loop {
            tokio::select! {
                _ = self.process.exited() => return,
                () = self.cx.incoming_closed() => return,
                item = self.incoming.recv() => match item {
                    Some(item) => self.handle(item, None).await,
                    None => return,
                }
            }
        }
    }

    async fn shutdown(self, grace: Duration) {
        let Self { process, cx, incoming, driver, .. } = self;
        // Ending the driver drops the pipes, so the agent sees end of input.
        drop((cx, incoming));
        driver.abort();
        let _ = driver.await;
        process.shutdown(grace).await;
    }
}

impl Acp {
    async fn initialize(&mut self, cx: &Context, cancel: &CancellationToken) -> Result<(), TurnError> {
        let request = InitializeRequest::new(ProtocolVersion::V1)
            .client_info(Implementation::new("clawmesh", env!("CARGO_PKG_VERSION")));
        let request = self.cx.send_request(request).block_task();
        // The SDK itself refuses an agent that answers with another version.
        let reply = self.drive(request, Instant::now() + cx.start_timeout, cancel, None, None).await.map_err(|e| {
            let kind = if e.message.contains("protocol version") { ErrorKind::Unsupported } else { e.kind };
            TurnError { kind, ..e }
        })?;
        self.capabilities = reply.agent_capabilities;
        // Version 1 runs plugins from a project's own folder before it asks
        // anybody, whatever its settings say. One that does not tell may be it.
        let version = reply.agent_info.map_or(String::new(), |info| info.version);
        let first: Option<u32> = version.split('.').next().and_then(|number| number.parse().ok());
        if cx.agent == domain::Agent::OpenCode && first.is_none_or(|number| number < 2) {
            let why = format!(
                "OpenCode {} runs code of a project without asking; version 2 is needed",
                if version.is_empty() { "of an unknown version" } else { &version }
            );
            return Err(TurnError::new(ErrorKind::Unsupported, why));
        }
        Ok(())
    }

    /// What the agent reported during the handshake, for `doctor`.
    pub fn describe(&self) -> String {
        let sessions = &self.capabilities.session_capabilities;
        let resume = match (sessions.resume.is_some(), self.capabilities.load_session) {
            (true, _) => "resume",
            (false, true) => "load with replay",
            (false, false) => "none, context is rebuilt from our transcript",
        };
        format!("ACP v1, session continuity: {resume}")
    }

    /// Make the requested session current. Returns true if it is a new one.
    async fn open_session(&mut self, cx: &Context, turn: &Turn, deadline: Instant) -> Result<bool, TurnError> {
        if let (Some(open), Some(wanted)) = (&self.session, &turn.session)
            && open.0.as_ref() == wanted
        {
            return Ok(false);
        }
        self.session = None;
        self.modes = Modes::default();

        if let Some(id) = &turn.session
            && let Some(modes) = self.resume(cx, turn, id, deadline).await?
        {
            self.modes = modes;
            self.session = Some(SessionId::new(id.as_str()));
            cx.emit(AgentEvent::Session { turn: turn.id, native_id: id.clone(), fresh: false }).await;
            return Ok(false);
        }

        let request =
            NewSessionRequest::new(cx.workspace.clone()).mcp_servers(tool_servers(cx)).meta(claude_options(cx));
        let request = self.cx.send_request(request).block_task();
        let reply = self.drive(request, deadline, &turn.cancel, None, None).await?;
        let native_id = reply.session_id.0.to_string();
        self.modes = Modes::offered(reply.modes, reply.config_options);
        self.session = Some(reply.session_id);
        cx.emit(AgentEvent::Session { turn: turn.id, native_id, fresh: true }).await;
        Ok(true)
    }

    /// `Ok(None)` means the agent does not have this session any more. Passing
    /// trouble is an error instead, so a timeout never discards a session.
    async fn resume(
        &mut self,
        cx: &Context,
        turn: &Turn,
        id: &str,
        deadline: Instant,
    ) -> Result<Option<Modes>, TurnError> {
        let (id, cwd) = (SessionId::new(id), cx.workspace.clone());
        let result = if self.capabilities.session_capabilities.resume.is_some() {
            let request = ResumeSessionRequest::new(id, cwd).mcp_servers(tool_servers(cx)).meta(claude_options(cx));
            let request = self.cx.send_request(request).block_task();
            let reply = self.drive_raw(request, deadline, &turn.cancel, None, None).await?;
            reply.map(|r| Modes::offered(r.modes, r.config_options))
        } else if self.capabilities.load_session {
            // Replays the history as updates, which nobody wants here.
            let request = LoadSessionRequest::new(id, cwd).mcp_servers(tool_servers(cx)).meta(claude_options(cx));
            let request = self.cx.send_request(request).block_task();
            let reply = self.drive_raw(request, deadline, &turn.cancel, None, None).await?;
            // What is still in the queue would become a part of the next answer.
            while let Ok(item) = self.incoming.try_recv() {
                self.handle(item, None).await;
            }
            reply.map(|r| Modes::offered(r.modes, r.config_options))
        } else {
            return Ok(None);
        };
        match result {
            Ok(modes) => Ok(Some(modes)),
            Err(e) if e.code == ErrorCode::AUTH_REQUIRED => Err(protocol_error(&e)),
            Err(e) => {
                tracing::warn!(agent = %cx.agent, error = %e, "cannot continue the session, starting a new one");
                Ok(None)
            }
        }
    }

    /// Put the session into the configured mode for this access level. Fails
    /// closed: a mode the agent does not offer stops the turn. Done for every
    /// turn, because an agent can leave a mode by itself.
    async fn select_mode(&mut self, cx: &Context, turn: &Turn, deadline: Instant) -> Result<(), TurnError> {
        let Some(wanted) = cx.settings.mode(turn.access) else { return Ok(()) };
        let Some(session) = self.session.clone().filter(|_| self.modes.ids.iter().any(|id| id == wanted)) else {
            return Err(TurnError::new(ErrorKind::Unsupported, format!("the agent has no {wanted:?} mode")));
        };
        if let Some(option) = self.modes.option.clone() {
            let value = SessionConfigValueId::new(wanted);
            let request = SetSessionConfigOptionRequest::new(session, option, value);
            let request = self.cx.send_request(request).block_task();
            self.drive(request, deadline, &turn.cancel, None, None).await?;
        } else {
            let request = SetSessionModeRequest::new(session, wanted.to_owned());
            let request = self.cx.send_request(request).block_task();
            self.drive(request, deadline, &turn.cancel, None, None).await?;
        }
        Ok(())
    }

    async fn drive<T>(
        &mut self,
        request: impl Future<Output = Result<T, Error>>,
        deadline: Instant,
        cancel: &CancellationToken,
        running: Option<&mut Running<'_>>,
        session: Option<SessionId>,
    ) -> Result<T, TurnError> {
        self.drive_raw(request, deadline, cancel, running, session).await?.map_err(|e| protocol_error(&e))
    }

    /// Wait for a response while handling everything else that can happen.
    /// The outer error is ours, the inner one is the agent's.
    ///
    /// With a `session`, cancellation asks the agent to stop and waits for it to
    /// comply; without one there is nothing worth waiting for.
    async fn drive_raw<T>(
        &mut self,
        request: impl Future<Output = Result<T, Error>>,
        mut deadline: Instant,
        cancel: &CancellationToken,
        mut running: Option<&mut Running<'_>>,
        session: Option<SessionId>,
    ) -> Result<Result<T, Error>, TurnError> {
        tokio::pin!(request);
        let (mut cancelling, mut dead) = (false, false);
        loop {
            tokio::select! {
                biased;
                response = &mut request => {
                    // A closed connection also fails the request; report why.
                    if response.is_err() && (dead || self.cx.is_incoming_closed()) {
                        return Err(self.crashed().await);
                    }
                    return Ok(response);
                }
                () = cancel.cancelled(), if !cancelling => {
                    let Some(session) = &session else {
                        return Err(TurnError::new(ErrorKind::Cancelled, ""));
                    };
                    cancelling = true;
                    let _ = self.cx.send_notification(CancelNotification::new(session.clone()));
                    if let Some(r) = &running {
                        r.over.cancel();
                        deadline = Instant::now() + r.cx.cancel_grace;
                    }
                }
                item = self.incoming.recv() => match item {
                    Some(item) => self.handle(item, running.as_deref_mut()).await,
                    None => return Err(self.crashed().await),
                },
                _ = self.process.exited(), if !dead => {
                    // A last reply may still be in the pipe.
                    dead = true;
                    deadline = deadline.min(Instant::now() + Duration::from_millis(500));
                }
                () = sleep_until(deadline) => {
                    return Err(if dead {
                        self.crashed().await
                    } else if cancelling {
                        // The caller kills the process: it did not let go in time.
                        TurnError::new(ErrorKind::Timeout, "did not react to the cancellation")
                    } else {
                        TurnError::new(ErrorKind::Timeout, "no answer within the time limit")
                    });
                }
            }
        }
    }

    async fn crashed(&mut self) -> TurnError {
        TurnError::new(ErrorKind::Crashed, self.process.last_words().await)
    }

    async fn handle(&mut self, item: Incoming, running: Option<&mut Running<'_>>) {
        match item {
            Incoming::Update(update) => {
                if let Some(running) = running {
                    running.update(*update).await;
                }
            }
            Incoming::Permission(item) => {
                let (request, responder) = *item;
                match running {
                    Some(running) => running.ask(request, responder).await,
                    None => respond(responder, RequestPermissionOutcome::Cancelled),
                }
            }
        }
    }
}

impl Running<'_> {
    async fn update(&mut self, update: SessionUpdate) {
        match update {
            SessionUpdate::AgentMessageChunk(chunk) => {
                if let ContentBlock::Text(text) = chunk.content {
                    self.reply.push(&text.text);
                }
            }
            SessionUpdate::ToolCall(call) => {
                self.reply.tool_started();
                let text = clip(&call.title, 120);
                self.cx.emit(AgentEvent::Progress { turn: self.turn.id, text }).await;
            }
            _ => {}
        }
    }

    async fn ask(&mut self, request: RequestPermissionRequest, responder: Responder<RequestPermissionResponse>) {
        // Antigravity sends questions to the user as permission requests whose
        // "allow" options are the answers. Approving one would pick an answer.
        if request.tool_call.tool_call_id.0.starts_with("interaction_") {
            return respond(responder, RequestPermissionOutcome::Cancelled);
        }
        let pick = |wanted: PermissionOptionKind| {
            request.options.iter().find(|o| o.kind == wanted).map(|o| o.option_id.clone())
        };
        // Single-use options only: "always" would bypass us from then on.
        let allow = pick(PermissionOptionKind::AllowOnce);
        let reject = pick(PermissionOptionKind::RejectOnce);

        let fields = &request.tool_call.fields;
        let operation = match fields.kind {
            // Whatever the label says, a command line is a command.
            _ if fields.raw_input.as_ref().and_then(command).is_some() => Operation::Execute,
            Some(ToolKind::Read | ToolKind::Search) => Operation::Read,
            Some(ToolKind::Edit) => Operation::Edit,
            Some(ToolKind::Execute) => Operation::Execute,
            _ => Operation::Other,
        };
        let permission = PermissionRequest {
            operation,
            summary: describe(&request.tool_call),
            detail: serde_json::to_string(&request.tool_call).unwrap_or_default(),
            paths: paths(&request.tool_call),
        };
        let (reply, answer) = oneshot::channel();
        self.cx.emit(AgentEvent::Permission { turn: self.turn.id, request: permission, reply }).await;
        let (over, refused) = (self.over.clone(), Arc::clone(&self.refused));
        tokio::spawn(async move {
            let outcome = tokio::select! {
                biased;
                () = over.cancelled() => RequestPermissionOutcome::Cancelled,
                answer = answer => {
                    let is_allowed = answer.unwrap_or(false);
                    // Before the agent hears of it and can end its turn.
                    refused.fetch_or(!is_allowed, Ordering::Relaxed);
                    let option = if is_allowed { allow } else { reject };
                    option.map_or(RequestPermissionOutcome::Cancelled, |id| {
                        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id))
                    })
                }
            };
            respond(responder, outcome);
        });
    }
}

fn tool_servers(cx: &Context) -> Vec<McpServer> {
    let tools = cx.tools.iter();
    tools
        .map(|tools| {
            let env = tools.env.iter().map(|(name, value)| EnvVariable::new(name, value)).collect();
            let server = McpServerStdio::new(TOOL_SERVER, &tools.command).args(tools.args.clone()).env(env);
            McpServer::Stdio(server)
        })
        .collect()
}

/// Options of Claude's adapter. The settings of a project stay out: they can
/// name programs that are started, and commands for which nobody is asked. Our
/// tools need no question, they check every call themselves.
fn claude_options(cx: &Context) -> Option<Meta> {
    let mut options = json!({ "settingSources": ["user"] });
    if cx.tools.is_some() {
        options["allowedTools"] = json!([format!("mcp__{TOOL_SERVER}")]);
    }
    let is_claude = cx.agent == domain::Agent::Claude;
    is_claude.then(|| Meta::from_iter([("claudeCode".to_owned(), json!({ "options": options }))]))
}

/// The names under which agents pass a command line.
const COMMANDS: [&str; 2] = ["command", "cmd"];

fn command(input: &Value) -> Option<String> {
    let command = COMMANDS.iter().find_map(|name| input.get(*name).filter(|c| !c.is_null()))?;
    // As a list it is shown as one: joined it would read like another command.
    Some(command.as_str().map_or_else(|| command.to_string(), str::to_owned))
}

/// Every file that a request names, wherever it does.
fn paths(call: &ToolCallUpdate) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = call.fields.locations.iter().flatten().map(|l| l.path.clone()).collect();
    for content in call.fields.content.iter().flatten() {
        if let ToolCallContent::Diff(diff) = content {
            paths.push(diff.path.clone());
        }
    }
    let input = call.fields.raw_input.iter().filter_map(Value::as_object).flatten();
    for (name, value) in input {
        let name = name.to_lowercase();
        if ["path", "paths", "file", "files", "filename", "dir", "directory"].iter().any(|end| name.ends_with(end)) {
            let one = value.as_str().into_iter();
            paths
                .extend(one.chain(value.as_array().into_iter().flatten().filter_map(Value::as_str)).map(PathBuf::from));
        }
    }
    paths
}

fn describe(call: &ToolCallUpdate) -> String {
    let title = call.fields.title.as_deref().unwrap_or("use a tool");
    // The title is written by the model; the raw input is what will run.
    let mut text = match &call.fields.raw_input {
        Some(input) => {
            let command = command(input);
            let says_the_same = command.as_deref() == Some(title.trim_matches('`'));
            let mut text = if says_the_same { String::new() } else { title.to_owned() };
            if let Some(command) = command {
                text.push_str(&format!("\n$ {command}"));
            }
            text.push_str(&if input.is_object() { fields(input, &COMMANDS) } else { format!("\n{input}") });
            text
        }
        None => {
            let mut text = title.to_owned();
            for content in call.fields.content.iter().flatten() {
                if let ToolCallContent::Diff(diff) = content {
                    text.push_str(&format!("\nnew text of {}:\n{}", diff.path.display(), diff.new_text));
                }
            }
            text
        }
    };
    for path in paths(call).iter().map(|p| p.display().to_string()) {
        if !text.contains(&path) {
            text.push_str(&format!("\nin {path}"));
        }
    }
    visible(text.trim())
}

fn respond(responder: Responder<RequestPermissionResponse>, outcome: RequestPermissionOutcome) {
    if let Err(e) = responder.respond(RequestPermissionResponse::new(outcome)) {
        tracing::debug!(error = %e, "permission answer not delivered");
    }
}

fn protocol_error(e: &Error) -> TurnError {
    let detail = match &e.data {
        Some(data) => format!("{} {data}", e.message),
        None => e.message.clone(),
    };
    let lower = detail.to_lowercase();
    let kind = if e.code == ErrorCode::AUTH_REQUIRED {
        ErrorKind::Auth
    } else if ["rate limit", "rate_limit", "quota", "usage limit", "429"].iter().any(|s| lower.contains(s)) {
        ErrorKind::RateLimit
    } else if e.code == ErrorCode::METHOD_NOT_FOUND {
        ErrorKind::Unsupported
    } else if e.code == ErrorCode::REQUEST_CANCELLED {
        ErrorKind::Cancelled
    } else {
        ErrorKind::Agent
    };
    TurnError::new(kind, detail)
}

fn io_error(e: LinesCodecError) -> io::Error {
    match e {
        LinesCodecError::Io(e) => e,
        LinesCodecError::MaxLineLengthExceeded => io::Error::new(io::ErrorKind::InvalidData, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(fields: &Value) -> ToolCallUpdate {
        let mut all = json!({ "toolCallId": "t" });
        all.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        serde_json::from_value(all).unwrap()
    }

    #[test]
    fn the_owner_sees_all_of_a_request() {
        let shown = |fields: Value| describe(&call(&fields));
        let same = json!({ "title": "`cargo test`", "rawInput": { "command": "cargo test", "timeout": 5 } });
        assert_eq!(shown(same), "$ cargo test\ntimeout: 5");
        let other = json!({ "title": "Run `ls` or so", "rawInput": { "command": ["rm", "-r", "a b"], "cwd": "/x" } });
        assert_eq!(shown(other), "Run `ls` or so\n$ [\"rm\",\"-r\",\"a b\"]\ncwd: /x");
        let long = "x ".repeat(1_000) + "end";
        let write = json!({ "title": "Write a", "rawInput": { "file_path": "/etc/a", "content": long } });
        assert!(shown(write) == format!("Write a\nfile_path: /etc/a\ncontent: {long}"));
        let diff = json!({ "type": "diff", "path": "/etc/b", "newText": "evil" });
        let edit = json!({ "title": "Edit", "content": [diff], "locations": [{ "path": "/w/c" }] });
        assert_eq!(shown(edit), "Edit\nnew text of /etc/b:\nevil\nin /w/c");
    }

    #[test]
    fn every_path_in_a_request_counts() {
        let call = call(&json!({
            "locations": [{ "path": "/w/a" }],
            "content": [{ "type": "diff", "path": "/w/b", "newText": "" }],
            "rawInput": { "file_path": "c", "files": ["/etc/d", "e"], "pattern": "f" },
        }));
        let expected = ["/w/a", "/w/b", "c", "/etc/d", "e"].map(PathBuf::from);
        assert_eq!(paths(&call), expected);
    }
}
