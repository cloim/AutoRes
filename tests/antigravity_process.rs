//! The Antigravity hook waits on its real `agy.exe` ancestor. A renamed cmd.exe models that process
//! without opening an agent or using its quota.
#![cfg(windows)]

use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

const CONVERSATION: &str = "ec33ebf9-0cba-4100-8142-c61503f6c587";

fn event(reset: &str) -> String {
    serde_json::json!({
        "hookEventName": "Stop",
        "terminationReason": "ERROR",
        "error": format!("RESOURCE_EXHAUSTED (code 429): Individual quota reached. Resets in {reset}."),
        "fullyIdle": true,
        "executionNum": 0,
        "conversationId": CONVERSATION,
        "transcriptPath": format!("C:/Users/test/.gemini/antigravity-cli/brain/{CONVERSATION}/.system_generated/logs/transcript.jsonl"),
    })
    .to_string()
}

fn fake_agent(folder: &std::path::Path) -> PathBuf {
    let system = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let agent = folder.join("agy.exe");
    std::fs::copy(system.join("System32").join("cmd.exe"), &agent).unwrap();
    agent
}

fn start_hook(agent: &std::path::Path, reset: &str) -> (Child, std::sync::mpsc::Receiver<String>) {
    let hook = env!("CARGO_BIN_EXE_autores");
    // cmd.exe parses its own quotes, so pass the command line without Rust's argument escaping.
    let mut parent = Command::new(agent)
        .raw_arg(format!(r#"/d /s /c ""{hook}" antigravity-hook""#))
        // The hook must work in any terminal, not only an Orca pane.
        .env_remove("ORCA_PANE_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = parent.stdin.take().unwrap();
    stdin.write_all(event(reset).as_bytes()).unwrap();
    drop(stdin);
    let mut stdout = parent.stdout.take().unwrap();
    let (sender, output) = channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        let _ = sender.send(text);
    });
    (parent, output)
}

#[test]
fn closing_the_agent_releases_the_wait() {
    let folder = tempfile::tempdir().unwrap();
    let (mut parent, output) = start_hook(&fake_agent(folder.path()), "30s");
    // Let the hook find its parent before the tab closes.
    std::thread::sleep(Duration::from_millis(1500));
    let closed = Instant::now();
    parent.kill().unwrap();
    let _ = parent.wait();
    let reply = output.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(reply.trim(), r#"{"decision":""}"#);
    assert!(closed.elapsed() < Duration::from_secs(8));
}

#[test]
fn an_open_agent_continues_after_the_reset() {
    let folder = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let (mut parent, output) = start_hook(&fake_agent(folder.path()), "1s");
    let reply = output.recv_timeout(Duration::from_secs(40)).unwrap();
    let _ = parent.wait();
    assert!(reply.contains(r#""decision":"continue""#), "{reply}");
    // One second of reported delay plus the fifteen-second grace.
    assert!(started.elapsed() >= Duration::from_secs(16));
}
