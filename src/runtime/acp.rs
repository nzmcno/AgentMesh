//! Agent Client Protocol (v1) client on the official SDK, used for Claude,
//! Antigravity and OpenCode.
//!
//! We own the child process and hand the SDK only its pipes: every wait below
//! is raced against process exit, a deadline and cancellation.

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ContentBlock, Implementation, InitializeRequest, LoadSessionRequest,
    NewSessionRequest, PermissionOptionKind, PromptRequest, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, ResumeSessionRequest, SelectedPermissionOutcome, SessionConfigId, SessionConfigKind,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOptions, SessionConfigValueId, SessionId,
    SessionModeState, SessionNotification, SessionUpdate, SetSessionConfigOptionRequest, SetSessionModeRequest,
    StopReason, TextContent, ToolKind,
};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{Agent, Client, Error, ErrorCode, Lines};
use futures_util::{SinkExt, StreamExt};
use std::io;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until};
use tokio_util::codec::{FramedRead, FramedWrite, LinesCodec, LinesCodecError};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::process::{self, MAX_FRAME, Process};
use super::{Connection, Context, ErrorKind, Operation, PermissionRequest, ReplyText, RuntimeEvent, Turn, TurnError};
use crate::model::{Access, clip};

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

/// State of the turn being run, as seen by [`Acp::drive`].
struct Running<'a> {
    cx: &'a Context,
    turn: &'a Turn,
    reply: ReplyText,
    /// Cancelled at the end of the turn, which settles open permission requests.
    over: CancellationToken,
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

        let text = if fresh { format!("{}\n\n{}", turn.preamble, turn.prompt) } else { turn.prompt.clone() };
        let prompt = PromptRequest::new(session.clone(), vec![ContentBlock::Text(TextContent::new(text))]);
        let mut running = Running { cx, turn, reply: ReplyText::default(), over: CancellationToken::new() };
        let _settle = running.over.clone().drop_guard();
        let request = self.cx.send_request(prompt).block_task();
        let deadline = Instant::now() + cx.turn_timeout(turn.access);
        let response = self
            .drive(request, deadline, &turn.cancel, Some(&mut running), Some(session))
            .await
            .map_err(TurnError::sent)?;

        // The SDK delivers updates in order, so all of this turn's are queued.
        while let Ok(item) = self.incoming.try_recv() {
            self.handle(item, Some(&mut running)).await;
        }
        match response.stop_reason {
            StopReason::EndTurn => Ok(running.reply.finish()),
            StopReason::Cancelled if turn.cancel.is_cancelled() => Err(TurnError::new(ErrorKind::Cancelled, "").sent()),
            // OpenCode gives up the whole turn when one request is refused.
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
            .client_info(Implementation::new("agent-team", env!("CARGO_PKG_VERSION")));
        let request = self.cx.send_request(request).block_task();
        // The SDK itself refuses an agent that answers with another version.
        let reply = self.drive(request, Instant::now() + cx.start_timeout, cancel, None, None).await.map_err(|e| {
            let kind = if e.message.contains("protocol version") { ErrorKind::Unsupported } else { e.kind };
            TurnError { kind, ..e }
        })?;
        self.capabilities = reply.agent_capabilities;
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
            cx.emit(RuntimeEvent::Session { turn: turn.id, native_id: id.clone(), fresh: false }).await;
            return Ok(false);
        }

        let request = self.cx.send_request(NewSessionRequest::new(cx.workspace.clone())).block_task();
        let reply = self.drive(request, deadline, &turn.cancel, None, None).await?;
        let native_id = reply.session_id.0.to_string();
        self.modes = Modes::offered(reply.modes, reply.config_options);
        self.session = Some(reply.session_id);
        cx.emit(RuntimeEvent::Session { turn: turn.id, native_id, fresh: true }).await;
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
            let request = self.cx.send_request(ResumeSessionRequest::new(id, cwd)).block_task();
            let reply = self.drive_raw(request, deadline, &turn.cancel, None, None).await?;
            reply.map(|r| Modes::offered(r.modes, r.config_options))
        } else if self.capabilities.load_session {
            // Replays the history as updates, which `drive` discards here.
            let request = self.cx.send_request(LoadSessionRequest::new(id, cwd)).block_task();
            let reply = self.drive_raw(request, deadline, &turn.cancel, None, None).await?;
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
        let wanted = match turn.access {
            Access::ReadOnly => &cx.settings.read_only_mode,
            Access::Write => &cx.settings.write_mode,
        };
        let Some(wanted) = wanted else { return Ok(()) };
        let Some(session) = self.session.clone().filter(|_| self.modes.ids.contains(wanted)) else {
            return Err(TurnError::new(ErrorKind::Unsupported, format!("the agent has no {wanted:?} mode")));
        };
        if let Some(option) = self.modes.option.clone() {
            let value = SessionConfigValueId::new(wanted.as_str());
            let request = SetSessionConfigOptionRequest::new(session, option, value);
            let request = self.cx.send_request(request).block_task();
            self.drive(request, deadline, &turn.cancel, None, None).await?;
        } else {
            let request = SetSessionModeRequest::new(session, wanted.clone());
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
                self.cx.emit(RuntimeEvent::Progress { turn: self.turn.id, text }).await;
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
        let has_command = fields.raw_input.as_ref().is_some_and(|i| i.get("command").is_some());
        let operation = match fields.kind {
            // Whatever the label says, a command line is a command.
            _ if has_command => Operation::Execute,
            Some(ToolKind::Read | ToolKind::Search) => Operation::Read,
            Some(ToolKind::Edit) => Operation::Edit,
            Some(ToolKind::Execute) => Operation::Execute,
            _ => Operation::Other,
        };
        let permission = PermissionRequest {
            operation,
            summary: describe(&request),
            detail: serde_json::to_string(&request.tool_call).unwrap_or_default(),
            paths: fields.locations.iter().flatten().map(|l| l.path.clone()).collect(),
        };
        let (reply, answer) = oneshot::channel();
        self.cx.emit(RuntimeEvent::Permission { turn: self.turn.id, request: permission, reply }).await;
        let over = self.over.clone();
        tokio::spawn(async move {
            let outcome = tokio::select! {
                biased;
                () = over.cancelled() => RequestPermissionOutcome::Cancelled,
                answer = answer => {
                    let option = if answer.unwrap_or(false) { allow } else { reject };
                    option.map_or(RequestPermissionOutcome::Cancelled, |id| {
                        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id))
                    })
                }
            };
            respond(responder, outcome);
        });
    }
}

fn describe(request: &RequestPermissionRequest) -> String {
    let fields = &request.tool_call.fields;
    let mut text = fields.title.clone().unwrap_or_else(|| "use a tool".into());
    // The title is written by the model; the raw input is what will run.
    if let Some(input) = &fields.raw_input {
        match input.get("command").and_then(|c| c.as_str()) {
            Some(command) if !text.contains(command) => text = format!("{text}\n$ {command}"),
            Some(_) => {}
            None => text = format!("{text}\n{}", clip(&input.to_string(), 700)),
        }
    }
    text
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
