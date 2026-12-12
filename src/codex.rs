//! JSON-RPC client for the Codex App Server, over a child process's stdio or a tab's Unix socket.

use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use serde_json::{Value, json};

use crate::util::{home_key, resolve};

const REPLY_TIMEOUT: Duration = Duration::from_secs(15);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(4);
pub const CLIENT_NAME: &str = "autores";

#[derive(Debug)]
pub enum CodexError {
    Failed(String),
    /// The thread is not attached to a shared App Server that can take a new turn.
    DeliveryUnavailable(String),
    /// A tab socket file exists but nothing listens on it.
    SocketRefused,
    Io(std::io::Error),
}

impl fmt::Display for CodexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(message) | Self::DeliveryUnavailable(message) => f.write_str(message),
            Self::SocketRefused => f.write_str("The Codex tab socket has no listener."),
            Self::Io(error) => write!(f, "{}", io_kind(error)),
        }
    }
}

impl std::error::Error for CodexError {}

impl From<std::io::Error> for CodexError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

fn io_kind(error: &std::io::Error) -> String {
    format!("{:?}", error.kind())
}

pub type CodexResult<T> = Result<T, CodexError>;

/// One App Server connection after `initialize`.
pub trait Api {
    fn request(&mut self, method: &str, params: Value) -> CodexResult<Value>;
    fn server_info(&self) -> &Value;
}

/// Opens App Server connections. Tests replace it with scripted servers.
pub trait Connector {
    fn stdio(&self, executable: &Path, home: &Path) -> CodexResult<Box<dyn Api>>;
    fn socket(&self, path: &Path) -> CodexResult<Box<dyn Api>>;
}

pub struct RealConnector;

impl Connector for RealConnector {
    fn stdio(&self, executable: &Path, home: &Path) -> CodexResult<Box<dyn Api>> {
        Ok(Box::new(StdioServer::start(executable, home)?))
    }

    fn socket(&self, path: &Path) -> CodexResult<Box<dyn Api>> {
        Ok(Box::new(SocketServer::connect(path)?))
    }
}

fn failed(method: &str, reply: &Value) -> CodexError {
    let code = reply
        .pointer("/error/code")
        .map(|code| format!(" ({code})"))
        .unwrap_or_default();
    CodexError::Failed(format!("{method}: 조회 실패{code}"))
}

fn result_of(method: &str, reply: Value) -> CodexResult<Value> {
    match reply {
        Value::Object(mut fields) if fields.contains_key("result") => {
            Ok(fields.remove("result").unwrap_or(Value::Null))
        }
        other => Err(failed(method, &other)),
    }
}

fn initialize(api: &mut dyn Api) -> CodexResult<Value> {
    api.request(
        "initialize",
        json!({"clientInfo": {"name": CLIENT_NAME, "version": env!("CARGO_PKG_VERSION")}}),
    )
}

pub fn no_window(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

struct StdioServer {
    child: Child,
    stdin: ChildStdin,
    replies: Receiver<Value>,
    next_id: u64,
    info: Value,
}

impl StdioServer {
    fn start(executable: &Path, home: &Path) -> CodexResult<Self> {
        let mut command = Command::new(executable);
        command
            .args(["app-server", "--stdio"])
            .env("CODEX_HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = no_window(&mut command).spawn()?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            return Err(CodexError::Failed(
                "App Server 입출력을 열 수 없습니다.".into(),
            ));
        };
        let (sender, replies) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(reply @ Value::Object(_)) = serde_json::from_str::<Value>(&line)
                    && reply.get("id").is_some()
                    && sender.send(reply).is_err()
                {
                    break;
                }
            }
        });
        let mut server = Self {
            child,
            stdin,
            replies,
            next_id: 0,
            info: Value::Null,
        };
        server.info = initialize(&mut server)?;
        server.write(&json!({"method": "initialized"}))?;
        Ok(server)
    }

    fn write(&mut self, message: &Value) -> CodexResult<()> {
        writeln!(self.stdin, "{message}")?;
        self.stdin.flush()?;
        Ok(())
    }
}

impl Api for StdioServer {
    fn request(&mut self, method: &str, params: Value) -> CodexResult<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.write(&json!({"id": id, "method": method, "params": params}))?;
        loop {
            match self.replies.recv_timeout(REPLY_TIMEOUT) {
                Ok(reply) if reply.get("id") == Some(&json!(id)) => {
                    return result_of(method, reply);
                }
                Ok(_) => continue,
                Err(RecvTimeoutError::Timeout) => {
                    return Err(CodexError::Failed(format!("{method}: 응답 시간 초과")));
                }
                Err(RecvTimeoutError::Disconnected) => return Err(failed(method, &Value::Null)),
            }
        }
    }

    fn server_info(&self) -> &Value {
        &self.info
    }
}

impl Drop for StdioServer {
    fn drop(&mut self) {
        // Closing stdin asks the server to exit; kill it if it lingers.
        let _ = self.stdin.flush();
        for _ in 0..20 {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(windows)]
type UnixStream = uds_windows::UnixStream;
#[cfg(unix)]
type UnixStream = std::os::unix::net::UnixStream;

struct SocketServer {
    socket: tungstenite::WebSocket<UnixStream>,
    next_id: u64,
    info: Value,
}

impl SocketServer {
    fn connect(path: &Path) -> CodexResult<Self> {
        let stream = match UnixStream::connect(path) {
            Ok(stream) => stream,
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
                return Err(CodexError::SocketRefused);
            }
            Err(error) => return Err(error.into()),
        };
        stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
        let (socket, _) = tungstenite::client::client("ws://localhost/", stream)
            .map_err(|error| CodexError::Failed(format!("App Server 소켓 연결 실패: {error}")))?;
        socket.get_ref().set_read_timeout(Some(REPLY_TIMEOUT))?;
        socket.get_ref().set_write_timeout(Some(REPLY_TIMEOUT))?;
        let mut server = Self {
            socket,
            next_id: 0,
            info: Value::Null,
        };
        server.info = initialize(&mut server)?;
        server.send(&json!({"method": "initialized"}))?;
        Ok(server)
    }

    fn send(&mut self, message: &Value) -> CodexResult<()> {
        self.socket
            .send(tungstenite::Message::text(message.to_string()))
            .map_err(|error| CodexError::Failed(format!("App Server 전송 실패: {error}")))
    }
}

impl Api for SocketServer {
    fn request(&mut self, method: &str, params: Value) -> CodexResult<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"id": id, "method": method, "params": params}))?;
        loop {
            let message = self.socket.read().map_err(|error| {
                CodexError::Failed(format!("{method}: 응답 수신 실패: {error}"))
            })?;
            let text = match message {
                tungstenite::Message::Text(text) => text,
                tungstenite::Message::Close(_) => return Err(failed(method, &Value::Null)),
                _ => continue,
            };
            // Notifications share the socket; wait for the reply that carries our id.
            if let Ok(reply) = serde_json::from_str::<Value>(text.as_str())
                && reply.get("id") == Some(&json!(id))
            {
                return result_of(method, reply);
            }
        }
    }

    fn server_info(&self) -> &Value {
        &self.info
    }
}

impl Drop for SocketServer {
    fn drop(&mut self) {
        let _ = self.socket.close(None);
        let _ = self.socket.flush();
    }
}

/// The native Codex binary: `AUTORES_CODEX`, `codex.exe` on PATH, or the npm package behind `codex.cmd`.
pub fn codex_executable() -> CodexResult<PathBuf> {
    if let Some(configured) = std::env::var_os("AUTORES_CODEX") {
        return Ok(resolve(Path::new(&configured)));
    }
    let native = if cfg!(windows) { "codex.exe" } else { "codex" };
    if let Some(found) = which(native) {
        return Ok(resolve(&found));
    }
    if cfg!(windows)
        && let Some(shim) = which("codex.cmd")
        && let Some(root) = resolve(&shim)
            .parent()
            .map(|folder| folder.join("node_modules").join("@openai"))
    {
        for modules in [
            root.join("codex").join("node_modules").join("@openai"),
            root,
        ] {
            let installed = npm_binaries(&modules);
            if installed.len() == 1 {
                return Ok(resolve(&installed[0]));
            }
        }
    }
    Err(CodexError::Failed(
        "Codex 실행 파일을 찾을 수 없습니다. AUTORES_CODEX로 경로를 지정할 수 있습니다.".into(),
    ))
}

fn which(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|folder| folder.join(name))
        .find(|candidate| candidate.is_file())
}

fn npm_binaries(modules: &Path) -> Vec<PathBuf> {
    let children = |folder: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(folder)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .collect()
            })
            .unwrap_or_default()
    };
    children(modules)
        .into_iter()
        .filter(|package| {
            package
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("codex-win32-"))
        })
        .flat_map(|package| children(&package.join("vendor")))
        .map(|triple| triple.join("bin").join("codex.exe"))
        .filter(|binary| binary.is_file())
        .collect()
}

pub fn thread_status(api: &mut dyn Api, thread_id: &str) -> CodexResult<String> {
    let thread = api.request("thread/read", json!({"threadId": thread_id}))?;
    Ok(thread
        .pointer("/thread/status/type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string())
}

/// After usageLimitExceeded, an inactive live thread reports systemError.
pub fn can_resume(api: &mut dyn Api, thread_id: &str) -> CodexResult<bool> {
    Ok(matches!(
        thread_status(api, thread_id)?.as_str(),
        "idle" | "systemError"
    ))
}

pub fn send(api: &mut dyn Api, thread_id: &str, message: &str) -> CodexResult<()> {
    api.request(
        "turn/start",
        json!({"threadId": thread_id, "input": [{"type": "text", "text": message}]}),
    )
    .map(|_| ())
}

/// Find a shared App Server (a tab socket or Codex's own control socket) that can take a turn for the thread.
/// An embedded TUI does not drain a queue written by a different App Server.
pub fn available_connection(
    connector: &dyn Connector,
    sockets: &Path,
    home: &Path,
    thread_id: &str,
) -> CodexResult<Box<dyn Api>> {
    let prefix = format!("{}-", home_key(home));
    let mut endpoints: Vec<PathBuf> = std::fs::read_dir(sockets)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    name.starts_with(&prefix) && name.ends_with(".sock")
                })
                .collect()
        })
        .unwrap_or_default();
    endpoints.push(
        home.join("app-server-control")
            .join("app-server-control.sock"),
    );
    for endpoint in endpoints.iter().filter(|endpoint| endpoint.exists()) {
        let Ok(mut shared) = connector.socket(endpoint) else {
            continue;
        };
        if can_resume(shared.as_mut(), thread_id).unwrap_or(false) {
            return Ok(shared);
        }
    }
    Err(CodexError::DeliveryUnavailable(
        "공유 App Server에서 재개할 수 있는 대화 상태가 아닙니다.".into(),
    ))
}
