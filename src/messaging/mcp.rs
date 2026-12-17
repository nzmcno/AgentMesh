//! The tools as an MCP server. An agent starts `clawmesh mcp`, which only
//! connects its standard streams to a socket of the running service. Who is
//! calling follows from the secret of that agent process, and nothing the agent
//! says about itself changes it.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::tools;
use crate::sessions::{SOCKET_ENV, TOKEN_ENV, ToolKeys, WorkerKey};

/// Versions of the protocol this server can speak, newest first.
const VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_LINE: u64 = 1024 * 1024;
const MAX_CONNECTIONS: usize = 64;
/// A program that connects has its token at hand.
const TOKEN_LIMIT: Duration = Duration::from_secs(5);

/// One call of an agent, for the coordinator to carry out.
#[derive(Debug)]
pub struct ToolCall {
    pub worker: WorkerKey,
    pub tool: String,
    pub arguments: Value,
    /// The answer, or why there is none, both for the agent.
    pub reply: oneshot::Sender<Result<String, String>>,
}

/// Listen for agents until shutdown. Only this user can connect.
pub async fn serve(
    socket: &Path,
    keys: ToolKeys,
    calls: mpsc::Sender<ToolCall>,
    shutdown: CancellationToken,
) -> Result<()> {
    let listener = listen(socket)?;
    let mut connections = JoinSet::new();
    loop {
        let stream = tokio::select! {
            () = shutdown.cancelled() => break,
            Some(_) = connections.join_next() => continue,
            stream = listener.accept(), if connections.len() < MAX_CONNECTIONS => stream,
        };
        match stream {
            Ok((stream, _)) => {
                let (keys, calls) = (keys.clone(), calls.clone());
                connections.spawn(async move {
                    if let Err(e) = connection(stream, &keys, &calls).await {
                        tracing::debug!(error = format!("{e:#}"), "a tool connection ended");
                    }
                });
            }
            Err(e) => {
                tracing::warn!(error = %e, "cannot accept a tool connection");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
    }
    let _ = std::fs::remove_file(socket);
    Ok(())
}

fn listen(socket: &Path) -> Result<UnixListener> {
    // The limit of the operating system, 104 bytes on macOS.
    ensure!(
        socket.as_os_str().len() < 100,
        "the path {} is too long for a socket; choose a shorter storage.path",
        socket.display()
    );
    // Left by a service that was killed. The instance lock makes sure there is
    // no other one.
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket).with_context(|| format!("cannot create {}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

async fn connection(stream: UnixStream, keys: &ToolKeys, calls: &mpsc::Sender<ToolCall>) -> Result<()> {
    let (input, mut output) = stream.into_split();
    let mut input = BufReader::new(input);
    let token = timeout(TOKEN_LIMIT, read_line(&mut input)).await.context("no token in time")??.context("no token")?;
    let visit = keys.enter(token.trim()).context("unknown token, or too many connections with it")?;
    let talk = async {
        while let Some(line) = read_line(&mut input).await? {
            if !line.trim().is_empty()
                && let Some(answer) = answer(&line, &visit.worker, calls).await
            {
                output.write_all(format!("{answer}\n").as_bytes()).await?;
            }
        }
        Ok(())
    };
    tokio::select! {
        biased;
        // A key is only good as long as its agent process is wanted.
        () = visit.withdrawn.cancelled() => bail!("the token was withdrawn"),
        result = talk => result,
    }
}

async fn read_line(input: &mut (impl AsyncBufReadExt + Unpin)) -> Result<Option<String>> {
    let mut line = String::new();
    let n = input.take(MAX_LINE).read_line(&mut line).await?;
    ensure!((n as u64) < MAX_LINE, "a line is too long");
    Ok((n > 0).then_some(line))
}

/// `None` for notifications, which get no answer.
async fn answer(line: &str, worker: &WorkerKey, calls: &mpsc::Sender<ToolCall>) -> Option<Value> {
    let error = |id: Value, code: i32, message: &str| {
        Some(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }))
    };
    let Ok(mut message) = serde_json::from_str::<Value>(line) else { return error(Value::Null, -32700, "not JSON") };
    let id = message.get("id").filter(|id| id.is_string() || id.is_number()).cloned()?;
    let Some(method) = message["method"].as_str().map(str::to_owned) else {
        return error(id, -32600, "a request needs a method");
    };
    let mut params = message.get_mut("params").map(Value::take).unwrap_or_default();
    let result = match method.as_str() {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = VERSIONS.iter().find(|v| **v == asked).unwrap_or(&VERSIONS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": crate::agents::TOOL_SERVER, "version": env!("CARGO_PKG_VERSION") },
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools::definitions() }),
        "tools/call" => {
            let Some(tool) = params["name"].as_str().map(str::to_owned) else {
                return error(id, -32602, "which tool?");
            };
            let arguments = params.get_mut("arguments").map(Value::take).unwrap_or_default();
            let (reply, result) = oneshot::channel();
            let call = ToolCall { worker: worker.clone(), tool, arguments, reply };
            let sent = calls.send(call).await.is_ok();
            let result = match result.await {
                Ok(result) if sent => result,
                _ => Err("the service is stopping".into()),
            };
            let is_error = result.is_err();
            let text = result.unwrap_or_else(|e| e);
            json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
        }
        _ => return error(id, -32601, "no such method"),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

/// `clawmesh mcp`: connect our standard streams to the service.
pub async fn bridge() -> Result<()> {
    let variable = |name: &str| std::env::var(name).with_context(|| format!("{name} is not set; agents start this"));
    let (socket, token) = (variable(SOCKET_ENV)?, variable(TOKEN_ENV)?);
    let stream = UnixStream::connect(&socket).await.context("cannot reach the service")?;
    copy_both(tokio::io::stdin(), tokio::io::stdout(), stream, &token).await
}

async fn copy_both(
    mut input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    stream: UnixStream,
    token: &str,
) -> Result<()> {
    let (mut from, mut to) = stream.into_split();
    to.write_all(format!("{token}\n").as_bytes()).await?;
    // Either side may end it: the agent closes its tools, or the service stops.
    let there = async {
        tokio::io::copy(&mut input, &mut to).await?;
        // Answers to the last requests may still be on their way.
        to.shutdown().await
    };
    let back = async {
        let mut chunk = vec![0; 16 * 1024];
        loop {
            let n = from.read(&mut chunk).await?;
            if n == 0 {
                return Ok::<(), std::io::Error>(());
            }
            output.write_all(&chunk[..n]).await?;
            output.flush().await?;
        }
    };
    tokio::pin!(back);
    let sent: std::io::Result<()> = tokio::select! {
        ended = &mut back => return Ok(ended?),
        sent = there => sent,
    };
    sent?;
    Ok(back.await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Agent, JobId, Lane};

    struct Server {
        dir: tempfile::TempDir,
        keys: ToolKeys,
        calls: mpsc::Receiver<ToolCall>,
        shutdown: CancellationToken,
    }

    async fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let (keys, shutdown) = (ToolKeys::default(), CancellationToken::new());
        let (send, calls) = mpsc::channel(4);
        let socket = dir.path().join("s");
        let (k, s) = (keys.clone(), shutdown.clone());
        tokio::spawn({
            let socket = socket.clone();
            async move { serve(&socket, k, send, s).await.unwrap() }
        });
        while !socket.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        Server { dir, keys, calls, shutdown }
    }

    fn worker(job: i64) -> WorkerKey {
        WorkerKey { job: JobId(job), agent: Agent::Codex, lane: Lane::Review, workspace: "/w".into() }
    }

    impl Server {
        async fn connect(&self, token: &str) -> BufReader<UnixStream> {
            let mut stream = UnixStream::connect(self.dir.path().join("s")).await.unwrap();
            stream.write_all(format!("{token}\n").as_bytes()).await.unwrap();
            BufReader::new(stream)
        }
    }

    async fn ask(stream: &mut BufReader<UnixStream>, request: Value) -> Value {
        stream.write_all(format!("{request}\n").as_bytes()).await.unwrap();
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        serde_json::from_str(&line).unwrap_or(Value::Null)
    }

    #[tokio::test]
    async fn the_handshake_and_the_list_follow_the_protocol() {
        let server = start().await;
        let mut stream = server.connect(&server.keys.issue(&worker(1))).await;
        let hello =
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-03-26" } });
        let answer = ask(&mut stream, hello).await;
        assert_eq!(answer["result"]["protocolVersion"], "2025-03-26");
        stream.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n\n").await.unwrap();
        let list = ask(&mut stream, json!({ "jsonrpc": "2.0", "id": "a", "method": "tools/list" })).await;
        assert_eq!((&list["id"], list["result"]["tools"].as_array().unwrap().len()), (&json!("a"), 10));
        let unknown = ask(&mut stream, json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/list" })).await;
        assert_eq!(unknown["error"]["code"], -32601);
        stream.write_all(b"nonsense\n").await.unwrap();
        let pong = ask(&mut stream, json!({ "jsonrpc": "2.0", "id": 4, "method": "ping" })).await;
        assert_eq!(pong["error"]["code"], -32700, "the answer to the nonsense comes first");
        server.shutdown.cancel();
    }

    #[tokio::test]
    async fn the_secret_decides_who_is_calling() {
        let mut server = start().await;
        let mode = std::fs::metadata(server.dir.path().join("s")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let mut stream = server.connect(&server.keys.issue(&worker(2))).await;
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "read_inbox", "arguments": { "job": "J-00001" } },
        });
        let (answer, ()) = tokio::join!(ask(&mut stream, request), async {
            let call = server.calls.recv().await.unwrap();
            assert_eq!((call.worker.job, call.tool.as_str()), (JobId(2), "read_inbox"));
            call.reply.send(Err("no".into())).unwrap();
        });
        assert_eq!(answer["result"], json!({ "content": [{ "type": "text", "text": "no" }], "isError": true }));

        let mut stranger = server.connect("guess").await;
        let nothing = ask(&mut stranger, json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
        assert_eq!(nothing, Value::Null, "the connection is closed");
    }

    #[tokio::test]
    async fn one_process_cannot_take_all_connections() {
        let server = start().await;
        let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
        let token = server.keys.issue(&worker(1));
        let mut open = vec![];
        for _ in 0..4 {
            let mut stream = server.connect(&token).await;
            assert_eq!(ask(&mut stream, ping.clone()).await["id"], 1);
            open.push(stream);
        }
        assert_eq!(ask(&mut server.connect(&token).await, ping.clone()).await, Value::Null, "one too many");
        let mut other = server.connect(&server.keys.issue(&worker(2))).await;
        assert_eq!(ask(&mut other, ping.clone()).await["id"], 1, "others are not affected");

        server.keys.revoke(&token);
        for stream in &mut open {
            let mut rest = String::new();
            assert_eq!(stream.read_line(&mut rest).await.unwrap(), 0, "closed without being asked anything");
        }
        assert_eq!(ask(&mut server.connect(&token).await, ping.clone()).await, Value::Null);
        assert_eq!(ask(&mut other, ping).await["id"], 1);
    }

    #[tokio::test]
    async fn the_bridge_passes_everything_on_and_ends_with_its_agent() {
        let server = start().await;
        let token = server.keys.issue(&worker(1));
        let stream = UnixStream::connect(server.dir.path().join("s")).await.unwrap();
        let input = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n".as_slice();
        let mut output = std::io::Cursor::new(vec![]);
        copy_both(input, &mut output, stream, &token).await.unwrap();
        let answer: Value = serde_json::from_slice(output.get_ref()).unwrap();
        assert_eq!(answer, json!({ "jsonrpc": "2.0", "id": 1, "result": {} }));
    }
}
