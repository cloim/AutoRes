//! Watcher scenarios ported from the Python predecessor's regression tests.

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use autores::codex::{Api, CodexError, CodexResult, Connector};
use autores::store::{self, JOB_COLUMNS, Job};
use autores::util::home_key;
use autores::watch::{self, POLL_SECONDS, SOCKET_STARTUP_GRACE};
use rusqlite::Connection;
use serde_json::{Value, json};

#[derive(Default)]
struct Script {
    snapshots: VecDeque<Value>,
    limits: Value,
    send_error: bool,
    sends: Vec<(String, String)>,
    loaded: Vec<String>,
    codex_home: String,
    cursor: u32,
}

/// One scripted server; clones share the script so every connection sees the same turns and sends.
#[derive(Clone, Default)]
struct Fake(Rc<RefCell<Script>>);

impl Fake {
    fn new(snapshots: Vec<Value>, limits: Value) -> Self {
        Self(Rc::new(RefCell::new(Script {
            snapshots: snapshots.into(),
            limits,
            ..Script::default()
        })))
    }

    fn sends(&self) -> usize {
        self.0.borrow().sends.len()
    }
}

impl Api for Fake {
    fn request(&mut self, method: &str, params: Value) -> CodexResult<Value> {
        let mut script = self.0.borrow_mut();
        match method {
            "account/read" => {
                Ok(json!({"account": {"type": "chatgpt", "email": "user@example.com"}}))
            }
            "account/rateLimits/read" => {
                Ok(json!({"rateLimitsByLimitId": {"codex": script.limits}}))
            }
            "thread/read" => Ok(json!({"thread": {"status": {"type": "systemError"}}})),
            "thread/loaded/list" => Ok(json!({"data": script.loaded})),
            "thread/turns/list" => {
                let turn = script.snapshots.pop_front();
                script.cursor += 1;
                let cursor =
                    (!script.snapshots.is_empty()).then(|| format!("page-{}", script.cursor));
                Ok(json!({"data": turn.into_iter().collect::<Vec<_>>(), "nextCursor": cursor}))
            }
            "turn/start" => {
                let thread = params["threadId"].as_str().unwrap_or_default().to_string();
                let text = params
                    .pointer("/input/0/text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                script.sends.push((thread, text));
                if script.send_error {
                    Err(CodexError::Failed("timeout".into()))
                } else {
                    Ok(json!({}))
                }
            }
            other => panic!("unexpected request {other}"),
        }
    }

    fn server_info(&self) -> &Value {
        static EMPTY: Value = Value::Null;
        &EMPTY
    }
}

/// Serves the fake on stdio and on every socket; records which sockets were opened.
struct FakeConnector {
    fake: Fake,
    opened: RefCell<Vec<PathBuf>>,
}

impl FakeConnector {
    fn new(fake: &Fake) -> Self {
        // The connector hands out handles to the same shared script.
        Self {
            fake: fake.clone(),
            opened: RefCell::new(Vec::new()),
        }
    }
}

impl Connector for FakeConnector {
    fn stdio(&self, _executable: &Path, _home: &Path) -> CodexResult<Box<dyn Api>> {
        Ok(Box::new(self.fake.clone()))
    }

    fn socket(&self, path: &Path) -> CodexResult<Box<dyn Api>> {
        self.opened.borrow_mut().push(path.to_path_buf());
        Ok(Box::new(self.fake.clone()))
    }
}

struct Lab {
    _folder: tempfile::TempDir,
    home: PathBuf,
    sockets: PathBuf,
    rollout: PathBuf,
    db: Connection,
}

const AVAILABLE: &str = r#"{"primary": {"usedPercent": 5}}"#;

fn available() -> Value {
    serde_json::from_str(AVAILABLE).unwrap()
}

fn blocked() -> Value {
    json!({"id": "example-turn", "status": "failed", "completedAt": 101, "error": {"codexErrorInfo": "usageLimitExceeded"}})
}

impl Lab {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let home = folder.path().join("home");
        let sockets = folder.path().join("sockets");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&sockets).unwrap();
        let rollout = home.join("test.jsonl");
        File::create(&rollout).unwrap();
        let db = store::connect(folder.path()).unwrap();
        let fingerprint = autores::util::sha256_hex(b"user@example.com");
        db.execute(
            "INSERT INTO jobs (home, thread, executable, rollout, armed_at, phase, next_check, detail)
             VALUES (?1, 'example-thread', 'codex.exe', ?2, 100, 'armed', 0, ?3)",
            rusqlite::params![home.to_string_lossy(), rollout.to_string_lossy(), fingerprint],
        )
        .unwrap();
        Self {
            _folder: folder,
            home,
            sockets,
            rollout,
            db,
        }
    }

    fn job(&self) -> Job {
        self.db
            .query_row(
                &format!("SELECT {JOB_COLUMNS} FROM jobs WHERE thread='example-thread'"),
                [],
                Job::from_row,
            )
            .unwrap()
    }

    /// A shared tab socket for this account, so delivery has somewhere to go.
    fn open_tab(&self) -> PathBuf {
        let endpoint = self
            .sockets
            .join(format!("{}-0123456789ab.sock", home_key(&self.home)));
        File::create(&endpoint).unwrap();
        endpoint
    }

    fn step(&self, fake: &Fake, now: i64) {
        watch::process_job(
            &self.db,
            &self.job(),
            now,
            &FakeConnector::new(fake),
            &self.sockets,
            None,
        )
        .unwrap();
    }
}

#[test]
fn waits_for_weekly_window_then_queues_and_confirms_delivery() {
    let lab = Lab::new();
    lab.open_tab();
    let depleted = Fake::new(
        vec![blocked()],
        json!({"primary": {"usedPercent": 20}, "secondary": {"usedPercent": 100, "resetsAt": 500}}),
    );
    lab.step(&depleted, 110);
    assert_eq!(
        (lab.job().phase.as_str(), lab.job().next_check),
        ("waiting", 500)
    );
    assert_eq!(depleted.sends(), 0);

    let ready = Fake::new(vec![blocked(), blocked()], available());
    lab.step(&ready, 500);
    assert_eq!(lab.job().phase, "queued");
    let (thread, message) = ready.0.borrow().sends[0].clone();
    assert_eq!(thread, "example-thread");
    let receipt = json!({"id": "resumed-turn", "items": [{"type": "userMessage", "content": [{"type": "text", "text": message}]}]});
    lab.step(&Fake::new(vec![receipt], json!({})), 560);
    assert_eq!(lab.job().phase, "armed");

    let old = Fake::new(vec![blocked()], available());
    lab.step(&old, 620);
    assert_eq!(old.sends(), 0);
    std::fs::write(&lab.rollout, "second quota error").unwrap();
    let mut second = blocked();
    second["id"] = json!("second-failure");
    second["completedAt"] = json!(650);
    let continued = Fake::new(vec![second.clone(), second], available());
    lab.step(&continued, 680);
    assert_eq!(lab.job().phase, "queued");
    assert_eq!(continued.sends(), 1);
}

#[test]
fn another_turn_after_failure_cancels_pending_send() {
    let lab = Lab::new();
    lab.step(
        &Fake::new(vec![blocked()], json!({"primary": {"usedPercent": 100}})),
        110,
    );
    let newer = Fake::new(
        vec![json!({"id": "manual-turn", "status": "completed"})],
        available(),
    );
    lab.step(&newer, 170);
    assert_eq!(lab.job().phase, "armed");
    assert_eq!(newer.sends(), 0);
}

#[test]
fn detects_quota_failure_when_rollout_grows_without_mtime_change() {
    let lab = Lab::new();
    lab.open_tab();
    lab.step(
        &Fake::new(vec![json!({"status": "completed"})], available()),
        110,
    );
    let modified = std::fs::metadata(&lab.rollout).unwrap().modified().unwrap();
    std::fs::write(&lab.rollout, "quota error").unwrap();
    File::options()
        .write(true)
        .open(&lab.rollout)
        .unwrap()
        .set_modified(modified)
        .unwrap();

    let ready = Fake::new(vec![blocked(), blocked()], available());
    lab.step(&ready, 170);
    assert_eq!(lab.job().phase, "queued");
    assert_eq!(ready.sends(), 1);
}

#[test]
fn management_commands_do_not_replace_failed_work() {
    for command in [
        r#""C:\Program Files\PowerShell\7\pwsh.exe" -Command "auto-resume status""#,
        r#""C:\Program Files\PowerShell\7\pwsh.exe" -Command "autoresume""#,
        r#""C:\Program Files\PowerShell\7\pwsh.exe" -Command "autoreset 07:00""#,
    ] {
        let lab = Lab::new();
        lab.open_tab();
        let status_turn = json!({"status": "completed", "items": [{"type": "commandExecution", "source": "userShell", "command": command}]});
        lab.step(
            &Fake::new(vec![blocked()], json!({"primary": {"usedPercent": 100}})),
            110,
        );
        let ready = Fake::new(
            vec![status_turn.clone(), blocked(), status_turn, blocked()],
            available(),
        );
        lab.step(&ready, 170);
        assert_eq!(lab.job().phase, "queued", "{command}");
        assert_eq!(ready.sends(), 1);
    }
}

#[test]
fn cutoff_ignores_earlier_errors_and_unrelated_rate_limits() {
    let mut early = blocked();
    early["completedAt"] = json!(99);
    let mut other = blocked();
    other["error"] = json!({"codexErrorInfo": "rateLimitExceeded"});
    for turn in [early, other] {
        let lab = Lab::new();
        lab.open_tab();
        std::fs::write(&lab.rollout, turn.to_string()).unwrap();
        let unused = Fake::new(vec![turn], available());
        lab.step(&unused, 110);
        assert_eq!(lab.job().phase, "armed");
        assert_eq!(unused.sends(), 0);
    }
}

#[test]
fn cancelled_registration_rejects_stale_work() {
    let lab = Lab::new();
    let stale = lab.job();
    assert!(
        store::change(
            &lab.db,
            &stale,
            None,
            &[("phase", store::text("cancelled"))]
        )
        .unwrap()
    );
    assert!(!store::change(&lab.db, &stale, None, &[("phase", store::text("sending"))]).unwrap());
}

#[test]
fn uncertain_queue_result_does_not_send_twice() {
    let lab = Lab::new();
    lab.open_tab();
    let failing = Fake::new(vec![blocked(), blocked()], available());
    failing.0.borrow_mut().send_error = true;
    lab.step(&failing, 110);
    assert_eq!(lab.job().phase, "uncertain");
    let status = Fake::new(vec![blocked()], available());
    lab.step(&status, 170);
    assert_eq!(failing.sends(), 1);
    assert_eq!(status.sends(), 0);
}

#[test]
fn standalone_tui_waits_without_sending_to_a_disconnected_queue() {
    let lab = Lab::new();
    let standalone = Fake::new(vec![blocked()], available());
    lab.step(&standalone, 110);
    assert_eq!(lab.job().phase, "waiting_connection");
    assert_eq!(standalone.sends(), 0);
    lab.open_tab();
    let attached = Fake::new(vec![blocked(), blocked()], available());
    lab.step(&attached, 170);
    assert_eq!(lab.job().phase, "queued");
    assert_eq!(attached.sends(), 1);
}

#[test]
fn unknown_rate_limit_is_never_treated_as_available() {
    for result in [
        json!({}),
        json!({"rateLimits": {"limitId": "unknown"}}),
        json!({"rateLimits": {"primary": {"usedPercent": 100}}}),
    ] {
        assert!(watch::rate_limit_wait(&result, 110) > 0, "{result}");
    }
    assert_eq!(
        watch::rate_limit_wait(&json!({"rateLimitsByLimitId": {"codex": available()}}), 110),
        0
    );
    let exhausted = json!({"rateLimits": {"primary": {"usedPercent": 100, "resetsAt": 1000}}});
    assert_eq!(watch::rate_limit_wait(&exhausted, 110), 890);
    assert_eq!(watch::rate_limit_wait(&exhausted, 990), POLL_SECONDS);
}

#[test]
fn interactive_shortcut_options_and_other_subcommands() {
    let base = [
        "--approve-for-me",
        "-m",
        "gpt-6.2-sol",
        "-c",
        "model_reasoning_effort=high",
    ];
    let with = |extra: &[&str]| -> Vec<String> {
        base.iter()
            .chain(extra)
            .map(|arg| arg.to_string())
            .collect()
    };
    for extra in [
        &[][..],
        &["resume", "--last"],
        &["-C", "test folder", "fork"],
        &["Review this change"],
    ] {
        assert!(watch::needs_tab_server(&with(extra)), "{extra:?}");
    }
    for extra in [
        &["exec", "Run checks"][..],
        &["--version"],
        &["resume", "--help"],
        &["--remote=unix://configured.sock"],
        &["--no-daemon"],
        &["--cloud"],
    ] {
        assert!(!watch::needs_tab_server(&with(extra)), "{extra:?}");
    }
}

#[test]
fn delivery_ignores_other_accounts_private_sockets() {
    let lab = Lab::new();
    let own = lab.open_tab();
    let other = lab.sockets.join(format!(
        "{}-0123456789ac.sock",
        home_key(&lab.home.join("other-account"))
    ));
    File::create(&other).unwrap();
    let connector = FakeConnector::new(&Fake::new(Vec::new(), json!({})));
    let connection =
        autores::codex::available_connection(&connector, &lab.sockets, &lab.home, "example-thread");
    assert!(connection.is_ok());
    assert_eq!(*connector.opened.borrow(), vec![own]);
}

fn write_rollout(home: &Path, thread: &str, source: &str, originator: &str) -> PathBuf {
    let folder = home.join("sessions").join("2026").join("01").join("01");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join(format!("rollout-2026-01-01T00-00-00-{thread}.jsonl"));
    let header = json!({"type": "session_meta", "payload": {"id": thread, "source": source, "originator": originator}});
    std::fs::write(&path, format!("{header}\n")).unwrap();
    path
}

/// A tab server: answers like the fake and reports its Codex home.
#[derive(Clone)]
struct Tab(Fake, Value);

impl Api for Tab {
    fn request(&mut self, method: &str, params: Value) -> CodexResult<Value> {
        self.0.request(method, params)
    }

    fn server_info(&self) -> &Value {
        &self.1
    }
}

struct TabConnector(Tab);

impl Connector for TabConnector {
    fn stdio(&self, _executable: &Path, _home: &Path) -> CodexResult<Box<dyn Api>> {
        Ok(Box::new(self.0.clone()))
    }

    fn socket(&self, _path: &Path) -> CodexResult<Box<dyn Api>> {
        Ok(Box::new(self.0.clone()))
    }
}

#[test]
fn poll_discovers_open_tui_and_respects_cancellation() {
    let lab = Lab::new();
    let thread = "0b6d6c26-4d0e-4f5e-9a76-0f6f2d1c2b3a";
    write_rollout(&lab.home, thread, "cli", "codex_cli_rs");
    let endpoint = lab.open_tab();
    let fake = Fake::new(
        vec![json!({"id": "new", "status": "completed"})],
        available(),
    );
    fake.0.borrow_mut().loaded = vec![thread.to_uppercase()];
    let home = autores::util::resolve(&lab.home);
    fake.0.borrow_mut().codex_home = home.to_string_lossy().into_owned();
    let connector = TabConnector(Tab(fake, json!({"codexHome": home.to_string_lossy()})));
    let now = autores::util::now() + 1;

    let mut seen = HashSet::new();
    watch::poll_tab(&lab.db, &endpoint, now, &mut seen, &connector, &lab.sockets).unwrap();
    let home_text = home.to_string_lossy().into_owned();
    assert!(seen.contains(&(home_text.clone(), thread.to_string())));
    let auto = store::find_job(&lab.db, &home_text, thread)
        .unwrap()
        .unwrap();
    assert_eq!(auto.phase, "armed");
    assert_eq!(auto.executable, "");
    assert!(store::change(&lab.db, &auto, None, &[("phase", store::text("cancelled"))]).unwrap());
    watch::poll_tab(
        &lab.db,
        &endpoint,
        auto.next_check + 1,
        &mut HashSet::new(),
        &connector,
        &lab.sockets,
    )
    .unwrap();
    assert_eq!(
        store::find_job(&lab.db, &home_text, thread)
            .unwrap()
            .unwrap()
            .phase,
        "cancelled"
    );
}

struct RefusingConnector(PathBuf);

impl Connector for RefusingConnector {
    fn stdio(&self, _executable: &Path, _home: &Path) -> CodexResult<Box<dyn Api>> {
        Err(CodexError::Failed("no stdio in this test".into()))
    }

    fn socket(&self, path: &Path) -> CodexResult<Box<dyn Api>> {
        if path == self.0 {
            return Err(CodexError::Io(std::io::Error::from(
                std::io::ErrorKind::PermissionDenied,
            )));
        }
        Err(CodexError::SocketRefused)
    }
}

#[test]
fn poll_cleans_up_only_old_refused_managed_sockets() {
    let lab = Lab::new();
    lab.db
        .execute("UPDATE jobs SET phase='cancelled'", [])
        .unwrap();
    let refused = lab.sockets.join("1234567890abcdef-1234567890ab.sock");
    let inaccessible = lab.sockets.join("1234567890abcdef-1234567890ac.sock");
    let unrelated = lab.sockets.join("unrelated.sock");
    for endpoint in [&refused, &inaccessible, &unrelated] {
        File::create(endpoint).unwrap();
    }
    let opened = std::fs::metadata(&refused).unwrap().created().unwrap();
    let opened = opened
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let connector = RefusingConnector(inaccessible.clone());
    watch::poll(&lab.db, opened + 1, &connector, &lab.sockets).unwrap();
    assert!(refused.exists());
    watch::poll(
        &lab.db,
        opened + SOCKET_STARTUP_GRACE + 1,
        &connector,
        &lab.sockets,
    )
    .unwrap();
    assert!(!refused.exists());
    assert!(inaccessible.exists());
    assert!(unrelated.exists());
}

#[test]
fn recognizes_the_windows_proxy_tui_rollout() {
    let lab = Lab::new();
    let thread = "11111111-2222-4333-8444-555555555555";
    for originator in ["autores", "orca_auto_resume"] {
        let path = write_rollout(&lab.home, thread, "vscode", originator);
        assert_eq!(watch::locate_rollout(&lab.home, thread).unwrap(), path);
    }
    write_rollout(&lab.home, thread, "vscode", "unrelated_client");
    assert!(watch::locate_rollout(&lab.home, thread).is_err());
}

#[test]
fn turning_a_watch_off_and_on_keeps_the_waiting_failure() {
    let lab = Lab::new();
    lab.db
        .execute(
            "UPDATE jobs SET phase='waiting', target='turn-1', next_check=999, armed_at=50",
            [],
        )
        .unwrap();
    let rowid = lab.job().rowid;
    assert!(watch::set_enabled(&lab.db, rowid, false).unwrap());
    assert_eq!(lab.job().phase, "cancelled");
    assert!(watch::set_enabled(&lab.db, rowid, true).unwrap());
    assert!(!watch::set_enabled(&lab.db, rowid, true).unwrap());
    let job = lab.job();
    assert_eq!(
        (job.phase.as_str(), job.target, job.armed_at),
        ("armed", None, 50)
    );
}
