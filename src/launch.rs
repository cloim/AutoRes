//! Start an interactive Codex TUI behind a per-tab App Server socket that the watcher can reach.

use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::codex::{Connector, RealConnector, codex_executable, no_window};
use crate::util::{home_key, resolve, socket_dir, user_home, warn};
use crate::watch::needs_tab_server;

const SERVER_START: Duration = Duration::from_secs(5);
const SERVER_STOP: Duration = Duration::from_secs(3);
/// Unix socket paths are limited to 108 bytes including the terminator.
const SOCKET_PATH_LIMIT: usize = 108;

fn code(status: std::io::Result<ExitStatus>) -> i32 {
    match status {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!("autores: Codex를 실행할 수 없습니다: {error}");
            1
        }
    }
}

pub fn launch_codex(args: &[String]) -> Result<i32> {
    let executable = codex_executable()?;
    if !needs_tab_server(args) {
        return Ok(code(Command::new(&executable).args(args).status()));
    }
    let home = resolve(
        &std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| user_home().join(".codex")),
    );
    let sockets = socket_dir();
    let endpoint = sockets.join(format!(
        "{}-{}.sock",
        home_key(&home),
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    ));
    if !sockets.is_dir() || endpoint.to_string_lossy().len() >= SOCKET_PATH_LIMIT {
        eprintln!("autores: 접속 폴더를 사용할 수 없어 기본 Codex 세션을 엽니다.");
        return Ok(code(Command::new(&executable).args(args).status()));
    }
    let address = format!("unix://{}", endpoint.to_string_lossy().replace('\\', "/"));
    let mut server_command = Command::new(&executable);
    server_command
        .args(["app-server", "--listen", &address])
        .env("CODEX_HOME", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut server = no_window(&mut server_command).spawn()?;
    // The TUI receives Ctrl+C on the same console. Keep this host alive while the TUI handles the key
    // and finishes its own shutdown. The windowless server never sees the key.
    if let Err(error) = ctrlc::set_handler(|| {}) {
        warn(&format!("Ctrl+C 처리기를 설정하지 못했습니다: {error}"));
    }
    let deadline = Instant::now() + SERVER_START;
    while !endpoint.exists() && matches!(server.try_wait(), Ok(None)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    // Connecting first also makes this client the originator of sessions created through the socket.
    let ready = endpoint.exists()
        && matches!(server.try_wait(), Ok(None))
        && RealConnector.socket(&endpoint).is_ok();
    let status = ready.then(|| {
        code(
            Command::new(&executable)
                .arg("--remote")
                .arg(&address)
                .args(args)
                .env("CODEX_HOME", &home)
                .status(),
        )
    });

    if matches!(server.try_wait(), Ok(None)) {
        let _ = server.kill();
        let stop = Instant::now() + SERVER_STOP;
        while matches!(server.try_wait(), Ok(None)) && Instant::now() < stop {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    if let Err(error) = std::fs::remove_file(&endpoint)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        warn("닫힌 Codex 소켓을 지우지 못했습니다.");
    }
    if let Some(status) = status {
        return Ok(status);
    }
    eprintln!("autores: 로컬 접속을 열 수 없어 기본 Codex 세션을 엽니다.");
    Ok(code(Command::new(&executable).args(args).status()))
}
