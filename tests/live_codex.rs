//! Checks against an installed Codex CLI. Run with `cargo test --test live_codex -- --ignored`.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use autores::codex::{Connector, RealConnector, codex_executable};
use autores::util::{resolve, user_home};
use serde_json::{Value, json};

#[test]
#[ignore = "needs a signed-in Codex CLI"]
fn tab_socket_round_trip() {
    let executable = codex_executable().unwrap();
    let home = resolve(
        &std::env::var_os("CODEX_HOME")
            .map(Into::into)
            .unwrap_or_else(|| user_home().join(".codex")),
    );
    let folder = tempfile::tempdir().unwrap();
    // Codex only listens in a socket folder private to the current user, as `autores install` prepares.
    if cfg!(windows) {
        let user = std::env::var("USERNAME").unwrap();
        let status = Command::new("icacls")
            .arg(folder.path())
            .args(["/inheritance:r", "/grant:r", &format!("{user}:(OI)(CI)F")])
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
    }
    let endpoint = folder.path().join("live.sock");
    let address = format!("unix://{}", endpoint.to_string_lossy().replace('\\', "/"));
    let mut server = Command::new(&executable)
        .args(["app-server", "--listen", &address])
        .env("CODEX_HOME", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !endpoint.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let result = RealConnector.socket(&endpoint).and_then(|mut api| {
        let home_reported = api
            .server_info()
            .get("codexHome")
            .and_then(Value::as_str)
            .map(str::to_string);
        let loaded = api.request("thread/loaded/list", json!({}))?;
        Ok((home_reported, loaded))
    });
    let _ = server.kill();
    let _ = server.wait();
    let (home_reported, loaded) = result.unwrap();
    assert_eq!(
        home_reported.map(|path| resolve(std::path::Path::new(&path))),
        Some(home)
    );
    assert!(loaded.get("data").is_some_and(Value::is_array));
}

/// Read-only look at a running TUI tab: `AUTORES_LIVE_SOCKET=<tab socket>`.
#[test]
#[ignore = "needs an open Codex TUI tab socket"]
fn existing_tab_lists_its_threads() {
    let Some(endpoint) = std::env::var_os("AUTORES_LIVE_SOCKET") else {
        return;
    };
    let mut api = RealConnector
        .socket(std::path::Path::new(&endpoint))
        .unwrap();
    assert!(
        api.server_info()
            .get("codexHome")
            .and_then(Value::as_str)
            .is_some()
    );
    let loaded = api.request("thread/loaded/list", json!({})).unwrap();
    let threads = loaded["data"].as_array().unwrap();
    for thread in threads {
        let turn =
            autores::watch::latest_turn(api.as_mut(), thread.as_str().unwrap(), true).unwrap();
        println!(
            "{thread}: {}",
            turn.and_then(|turn| turn.get("status").cloned())
                .unwrap_or_default()
        );
    }
    assert!(!threads.is_empty());
}

#[test]
#[ignore = "needs a signed-in Codex CLI"]
fn stdio_reads_account_and_limits() {
    let executable = codex_executable().unwrap();
    let home = resolve(
        &std::env::var_os("CODEX_HOME")
            .map(Into::into)
            .unwrap_or_else(|| user_home().join(".codex")),
    );
    let mut api = RealConnector.stdio(&executable, &home).unwrap();
    assert!(autores::watch::account_fingerprint(api.as_mut()).is_ok());
    let limits = api.request("account/rateLimits/read", json!({})).unwrap();
    assert!(limits.get("rateLimitResetCredits").is_some());
}
