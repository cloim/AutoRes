//! Watch Codex threads for usage-limit failures and resume them once the limit recovers.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;

use anyhow::Result;
use regex::Regex;
use rusqlite::Connection;
use rusqlite::types::Value as SqlValue;
use serde_json::{Value, json};

use crate::codex::{self, Api, CodexError, CodexResult, Connector};
use crate::store::{self, JOB_COLUMNS, Job, change, text};
use crate::util::{home_key, now, resolve, sha256_hex, warn};

pub const POLL_SECONDS: i64 = 60;
pub const SOCKET_STARTUP_GRACE: i64 = 120;
pub const CONTINUATION: &str = "사용 한도가 복원되었습니다. 중단된 작업을 이어서 진행해 주세요.";
/// `orca_auto_resume` is the client name of the Python predecessor; its sessions stay resumable.
const PROXY_ORIGINATORS: [&str; 2] = [codex::CLIENT_NAME, "orca_auto_resume"];

// Fixed patterns covered by tests. A pattern that fails to build matches nothing.
static TAB_SOCKET_NAME: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{16}-[0-9a-f]{12}\.sock$").ok());
/// Management commands run with `!` inside the TUI. Their shell turns must not hide the failed turn.
static STATUS_COMMAND: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:^|\s(?:-Command|/c|-[lc]+)\s+)['"]?(?:auto-resume\s+status|autoresume(?:\s+[^'"]*)?|autoreset(?:\s+[^'"]*)?)['"]?$"#,
    )
    .ok()
});

fn matches(pattern: &Option<Regex>, text: &str) -> bool {
    pattern
        .as_ref()
        .is_some_and(|pattern| pattern.is_match(text))
}

pub fn is_usage_failure(turn: &Value) -> bool {
    turn.get("status").and_then(Value::as_str) == Some("failed")
        && turn
            .pointer("/error/codexErrorInfo")
            .and_then(Value::as_str)
            == Some("usageLimitExceeded")
}

pub fn is_status_turn(turn: Option<&Value>) -> bool {
    let Some(turn) = turn else { return false };
    let Some([item]) = turn
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
    else {
        return false;
    };
    turn.get("status").and_then(Value::as_str) == Some("completed")
        && item.get("type").and_then(Value::as_str) == Some("commandExecution")
        && item.get("source").and_then(Value::as_str) == Some("userShell")
        && matches(
            &STATUS_COMMAND,
            item.get("command")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
}

fn user_turn_has_marker(turn: &Value, marker: &str) -> bool {
    turn.get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|item| {
            item.get("type").and_then(Value::as_str) == Some("userMessage")
                && item
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .any(|part| {
                        part.get("type").and_then(Value::as_str) == Some("text")
                            && part
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .contains(marker)
                    })
        })
}

/// The newest turn, skipping management shell turns when `ignore_status` is set.
pub fn latest_turn(
    api: &mut dyn Api,
    thread_id: &str,
    ignore_status: bool,
) -> CodexResult<Option<Value>> {
    let items_view = if ignore_status { "full" } else { "notLoaded" };
    let mut params = json!({"threadId": thread_id, "limit": 1, "itemsView": items_view});
    loop {
        // The request consumes its parameters; keep ours to add the paging cursor.
        let mut result = api.request("thread/turns/list", params.clone())?;
        let turn = result
            .get_mut("data")
            .and_then(Value::as_array_mut)
            .filter(|turns| !turns.is_empty())
            .map(|turns| turns.swap_remove(0));
        if !ignore_status || !is_status_turn(turn.as_ref()) {
            return Ok(turn);
        }
        match result.get("nextCursor") {
            Some(cursor @ Value::String(_)) if params.get("cursor") != Some(cursor) => {
                params["cursor"] = cursor.clone()
            }
            _ => return Ok(None),
        }
    }
}

/// Seconds to wait, or zero when the subscribed Codex bucket has capacity.
pub fn rate_limit_wait(result: &Value, now: i64) -> i64 {
    let limits = match result
        .pointer("/rateLimitsByLimitId/codex")
        .filter(|limits| !limits.is_null())
    {
        Some(limits) => limits,
        None => {
            let limits = result.get("rateLimits").unwrap_or(&Value::Null);
            if !matches!(limits.get("limitId"), None | Some(Value::Null))
                && limits["limitId"] != "codex"
            {
                return POLL_SECONDS;
            }
            limits
        }
    };
    let windows: Vec<&Value> = ["primary", "secondary"]
        .iter()
        .filter_map(|key| limits.get(*key))
        .filter(|window| !window.is_null())
        .collect();
    let used = |window: &Value| window.get("usedPercent").and_then(Value::as_f64);
    if windows.is_empty()
        || windows
            .iter()
            .any(|window| used(window).is_none_or(|percent| percent < 0.0))
    {
        return POLL_SECONDS;
    }
    let exhausted: Vec<&Value> = windows
        .into_iter()
        .filter(|window| used(window).is_some_and(|p| p >= 100.0))
        .collect();
    if !exhausted.is_empty() {
        return exhausted
            .iter()
            .filter_map(|window| window.get("resetsAt").and_then(Value::as_i64))
            .map(|reset| reset - now)
            .fold(POLL_SECONDS, i64::max);
    }
    if limits
        .get("rateLimitReachedType")
        .is_some_and(|reached| !reached.is_null() && reached != "")
    {
        return POLL_SECONDS;
    }
    0
}

/// Changes whenever Codex appends to the log. Windows can defer the modified time while the file is open.
pub fn rollout_version(rollout: &Path) -> std::io::Result<i64> {
    let meta = std::fs::metadata(rollout)?;
    let modified = meta
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in format!("{modified}:{}", meta.len()).bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    Ok(hash as i64)
}

pub fn account_fingerprint(api: &mut dyn Api) -> CodexResult<String> {
    let reply = api.request("account/read", json!({"refreshToken": false}))?;
    let account = reply.get("account").unwrap_or(&Value::Null);
    match (
        account.get("type").and_then(Value::as_str),
        account.get("email").and_then(Value::as_str),
    ) {
        (Some("chatgpt"), Some(email)) if !email.is_empty() => {
            Ok(sha256_hex(email.trim().to_lowercase().as_bytes()))
        }
        _ => Err(CodexError::Failed(
            "현재 계정의 ChatGPT 로그인을 확인할 수 없습니다.".into(),
        )),
    }
}

/// The interactive rollout log of a thread in this Codex home.
pub fn locate_rollout(home: &Path, thread_id: &str) -> CodexResult<PathBuf> {
    let suffix = format!("-{thread_id}.jsonl");
    let level = |folder: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(folder)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .collect()
            })
            .unwrap_or_default()
    };
    let candidates = level(&home.join("sessions"))
        .into_iter()
        .flat_map(|year| level(&year))
        .flat_map(|month| level(&month))
        .flat_map(|day| level(&day))
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with(&suffix))
        });
    for candidate in candidates {
        let Ok(file) = std::fs::File::open(&candidate) else {
            continue;
        };
        let mut first = String::new();
        if std::io::BufRead::read_line(&mut std::io::BufReader::new(file), &mut first).is_err() {
            continue;
        }
        let Ok(header) = serde_json::from_str::<Value>(&first) else {
            continue;
        };
        let meta = header.get("payload").unwrap_or(&Value::Null);
        if header.get("type").and_then(Value::as_str) != Some("session_meta")
            || meta.get("id").and_then(Value::as_str) != Some(thread_id)
        {
            continue;
        }
        let source = meta.get("source").and_then(Value::as_str);
        let originator = meta
            .get("originator")
            .and_then(Value::as_str)
            .unwrap_or_default();
        // App Server labels the proxy-launched Windows TUI as vscode.
        if source == Some("cli")
            || (source == Some("vscode") && PROXY_ORIGINATORS.contains(&originator))
        {
            return Ok(candidate);
        }
    }
    Err(CodexError::Failed(
        "현재 계정에서 이 TUI의 활성 세션 기록을 찾을 수 없습니다.".into(),
    ))
}

fn reload(db: &Connection, job: &Job) -> Result<Option<Job>> {
    store::find_job(db, &job.home, &job.thread)
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

pub fn process_job(
    db: &Connection,
    job: &Job,
    now: i64,
    connector: &dyn Connector,
    sockets: &Path,
    live: Option<&mut dyn Api>,
) -> Result<()> {
    let rollout = PathBuf::from(&job.rollout);
    if !rollout.is_file() {
        change(
            db,
            job,
            None,
            &[
                ("phase", text("skipped")),
                ("detail", text("이 세션의 활성 기록이 사라졌습니다.")),
            ],
        )?;
        return Ok(());
    }
    let version = rollout_version(&rollout)?;
    if job.phase == "armed" && Some(version) == job.observed_version {
        return Ok(());
    }
    let is_live = live.is_some();
    let mut owned;
    let api: &mut dyn Api = match live {
        Some(api) => api,
        None => {
            owned = connector.stdio(Path::new(&job.executable), Path::new(&job.home))?;
            owned.as_mut()
        }
    };
    let thread_id = job.thread.as_str();
    let turn = latest_turn(api, thread_id, true)?.unwrap_or(Value::Null);
    let turn_id = str_field(&turn, "id");
    if store::DELIVERING.contains(&job.phase.as_str()) {
        let delivered = turn_id.is_some_and(|id| {
            user_turn_has_marker(&turn, job.marker.as_deref().unwrap_or("\u{0}"))
                || Some(id) != job.target.as_deref()
        });
        if delivered {
            change(
                db,
                job,
                None,
                &[
                    ("phase", text("armed")),
                    ("target", SqlValue::Null),
                    ("marker", SqlValue::Null),
                    ("observed_version", SqlValue::Null),
                    ("next_check", SqlValue::Integer(now)),
                ],
            )?;
        } else {
            change(
                db,
                job,
                None,
                &[("next_check", SqlValue::Integer(now + POLL_SECONDS))],
            )?;
        }
        return Ok(());
    }

    let completed_at = turn.get("completedAt").and_then(Value::as_i64);
    let eligible = match turn_id {
        Some(id)
            if is_usage_failure(&turn) && completed_at.is_some_and(|at| at >= job.armed_at) =>
        {
            !store::attempted(db, &job.home, thread_id, id)?
        }
        _ => false,
    };
    let Some(turn_id) = turn_id.filter(|_| eligible) else {
        change(
            db,
            job,
            None,
            &[
                ("phase", text("armed")),
                ("target", SqlValue::Null),
                ("observed_version", SqlValue::Integer(version)),
                ("next_check", SqlValue::Integer(now + POLL_SECONDS)),
            ],
        )?;
        return Ok(());
    };
    if Some(account_fingerprint(api)?) != job.detail {
        change(db, job, None, &[("phase", text("account_changed"))])?;
        return Ok(());
    }
    let wait = rate_limit_wait(&api.request("account/rateLimits/read", json!({}))?, now);
    if wait > 0 {
        change(
            db,
            job,
            None,
            &[
                ("phase", text("waiting")),
                ("target", text(turn_id)),
                ("next_check", SqlValue::Integer(now + wait)),
            ],
        )?;
        return Ok(());
    }
    let waiting_connection = [
        ("phase", text("waiting_connection")),
        ("target", text(turn_id)),
        ("next_check", SqlValue::Integer(now + POLL_SECONDS)),
    ];
    if is_live && !codex::can_resume(api, thread_id)? {
        change(db, job, None, &waiting_connection)?;
        return Ok(());
    }
    let mut delivery_owned;
    let shared: &mut dyn Api = if is_live {
        api
    } else {
        match codex::available_connection(connector, sockets, Path::new(&job.home), thread_id) {
            Ok(connection) => {
                delivery_owned = connection;
                delivery_owned.as_mut()
            }
            Err(_) => {
                change(db, job, None, &waiting_connection)?;
                return Ok(());
            }
        }
    };
    match deliver(db, job, now, shared, &rollout, version, turn_id) {
        Err(error)
            if error.downcast_ref::<CodexError>().is_some()
                || error.downcast_ref::<std::io::Error>().is_some() =>
        {
            change(db, job, None, &waiting_connection)?;
            Ok(())
        }
        other => other,
    }
}

fn deliver(
    db: &Connection,
    job: &Job,
    now: i64,
    shared: &mut dyn Api,
    rollout: &Path,
    version: i64,
    turn_id: &str,
) -> Result<()> {
    // Recheck the live thread and local log after the network calls.
    let latest = latest_turn(shared, &job.thread, true)?;
    let still_failed = latest
        .as_ref()
        .is_some_and(|latest| str_field(latest, "id") == Some(turn_id) && is_usage_failure(latest));
    if !still_failed || rollout_version(rollout)? != version {
        return Ok(());
    }
    let marker = format!("[autores:{}]", uuid::Uuid::new_v4().simple());
    let claimed = change(
        db,
        job,
        Some(turn_id),
        &[
            ("phase", text("sending")),
            ("target", text(turn_id)),
            ("marker", text(&marker)),
            ("next_check", SqlValue::Integer(now + POLL_SECONDS)),
        ],
    )?;
    if !claimed {
        return Ok(());
    }
    let Some(claimed) = reload(db, job)? else {
        return Ok(());
    };
    if claimed.phase != "sending" || claimed.marker.as_deref() != Some(marker.as_str()) {
        return Ok(());
    }
    let phase = match codex::send(shared, &job.thread, &format!("{CONTINUATION}\n\n{marker}")) {
        Ok(()) => "queued",
        Err(_) => "uncertain",
    };
    change(db, &claimed, None, &[("phase", text(phase))])?;
    Ok(())
}

pub fn poll_job(
    db: &Connection,
    job: &Job,
    now: i64,
    connector: &dyn Connector,
    sockets: &Path,
    live: Option<&mut dyn Api>,
) {
    if let Err(error) = process_job(db, job, now, connector, sockets, live)
        && change(
            db,
            job,
            None,
            &[("next_check", SqlValue::Integer(now + POLL_SECONDS))],
        )
        .unwrap_or(false)
    {
        warn(&format!(
            "{}: {error}",
            &job.thread[..job.thread.len().min(8)]
        ));
    }
}

fn created_at(path: &Path) -> std::io::Result<i64> {
    let meta = std::fs::metadata(path)?;
    let time = meta.created().or_else(|_| meta.modified())?;
    Ok(time
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0))
}

/// Register every thread loaded in an open tab and check the due ones through the tab's own server.
pub fn poll_tab(
    db: &Connection,
    endpoint: &Path,
    now: i64,
    seen: &mut HashSet<(String, String)>,
    connector: &dyn Connector,
    sockets: &Path,
) -> Result<()> {
    let mut api = connector.socket(endpoint)?;
    let Some(directory) = api
        .server_info()
        .get("codexHome")
        .and_then(Value::as_str)
        .filter(|home| !home.is_empty())
    else {
        return Ok(());
    };
    let home = resolve(Path::new(directory));
    if !home.exists() {
        return Ok(());
    }
    let name = endpoint
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !name.starts_with(&format!("{}-", home_key(&home))) {
        return Ok(());
    }
    let home_text = home.to_string_lossy().into_owned();
    let loaded = api.request("thread/loaded/list", json!({}))?;
    let mut fingerprint = None;
    for raw in loaded
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(thread_id) = raw
            .as_str()
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .map(|id| id.to_string())
        else {
            continue;
        };
        // The seen set owns one key per thread; the home text is shared by every thread of this tab.
        let key = (home_text.clone(), thread_id);
        if seen.contains(&key) {
            continue;
        }
        let (_, thread_id) = &key;
        let mut job = store::find_job(db, &home_text, thread_id)?;
        if job
            .as_ref()
            .is_none_or(|job| matches!(job.phase.as_str(), "resumed" | "skipped"))
        {
            let Ok(rollout) = locate_rollout(&home, thread_id) else {
                continue;
            };
            if fingerprint.is_none() {
                match account_fingerprint(api.as_mut()) {
                    Ok(value) => fingerprint = Some(value),
                    Err(_) => continue,
                }
            }
            // For newly discovered tabs, include failures since the tab was opened.
            let armed_at = if job.is_some() {
                now
            } else {
                created_at(endpoint)?
            };
            store::register(
                db,
                &home_text,
                thread_id,
                &rollout.to_string_lossy(),
                fingerprint.as_deref().unwrap_or_default(),
                armed_at,
                None,
            )?;
            job = store::find_job(db, &home_text, thread_id)?;
        }
        let Some(job) = job else { continue };
        seen.insert(key);
        if job.is_live() && job.next_check <= now {
            poll_job(db, &job, now, connector, sockets, Some(api.as_mut()));
        }
    }
    Ok(())
}

pub fn poll(db: &Connection, now: i64, connector: &dyn Connector, sockets: &Path) -> Result<()> {
    crate::reset::poll_resets(db, now, connector);
    let mut seen = HashSet::new();
    let endpoints: Vec<PathBuf> = std::fs::read_dir(sockets)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .collect()
        })
        .unwrap_or_default();
    for endpoint in endpoints
        .iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "sock"))
    {
        let Err(error) = poll_tab(db, endpoint, now, &mut seen, connector, sockets) else {
            continue;
        };
        if !matches!(
            error.downcast_ref::<CodexError>(),
            Some(CodexError::SocketRefused)
        ) {
            continue;
        }
        // A forced tab close can leave the Windows socket file after both processes exit.
        let name = endpoint
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if matches(&TAB_SOCKET_NAME, &name)
            && created_at(endpoint).is_ok_and(|opened| now - opened >= SOCKET_STARTUP_GRACE)
        {
            let _ = std::fs::remove_file(endpoint);
        }
    }
    let mut statement = db.prepare(&format!(
        "SELECT {JOB_COLUMNS} FROM jobs WHERE phase IN ('armed','waiting','waiting_connection','sending','queued','uncertain')
         AND executable <> '' AND next_check <= ?1 ORDER BY next_check, armed_at"
    ))?;
    let jobs: Vec<Job> = statement
        .query_map([now], Job::from_row)?
        .collect::<rusqlite::Result<_>>()?;
    for job in jobs.iter().filter(|job| {
        !seen
            .iter()
            .any(|(home, thread)| *home == job.home && *thread == job.thread)
    }) {
        poll_job(db, job, now, connector, sockets, None);
    }
    Ok(())
}

/// `auto-resume` inside a Codex TUI: watch the current thread from now on.
pub fn arm(db: &Connection, home: &Path, thread_id: &str) -> Result<bool> {
    let rollout = locate_rollout(home, thread_id)?;
    let executable = codex::codex_executable()?;
    let mut api = codex::RealConnector.stdio(&executable, home)?;
    let fingerprint = account_fingerprint(api.as_mut())?;
    store::register(
        db,
        &home.to_string_lossy(),
        thread_id,
        &rollout.to_string_lossy(),
        &fingerprint,
        now(),
        Some(&executable.to_string_lossy()),
    )
}

pub fn cancel(db: &Connection, home: &str, thread_id: &str) -> Result<()> {
    db.execute(
        "INSERT INTO jobs (home, thread, executable, rollout, armed_at, phase, next_check)
         VALUES (?1, ?2, '', '', ?3, 'cancelled', 0)
         ON CONFLICT (home, thread) DO UPDATE SET phase='cancelled', next_check=0",
        rusqlite::params![home, thread_id, now()],
    )?;
    Ok(())
}

/// `autoresume on|off <번호>`. Re-enabling keeps `armed_at` so a failure still waiting for recovery resumes.
pub fn set_enabled(db: &Connection, rowid: i64, enabled: bool) -> Result<bool> {
    let changed = if enabled {
        db.execute(
            "UPDATE jobs SET phase='armed', target=NULL, marker=NULL, observed_version=NULL, next_check=0
             WHERE rowid=?1 AND phase='cancelled'",
            [rowid],
        )?
    } else {
        db.execute(
            "UPDATE jobs SET phase='cancelled', next_check=0 WHERE rowid=?1",
            [rowid],
        )?
    };
    Ok(changed == 1)
}

/// Codex launch arguments that open an interactive TUI and so need a tab App Server.
pub fn needs_tab_server(args: &[String]) -> bool {
    const CLI_COMMANDS: [&str; 27] = [
        "agents",
        "app",
        "app-server",
        "archive",
        "cloud",
        "completion",
        "debug",
        "delete",
        "doctor",
        "exec",
        "exec-server",
        "features",
        "fork",
        "help",
        "login",
        "logout",
        "mcp",
        "migrate-nfs-db",
        "migrate-rollouts",
        "plugin",
        "queue",
        "remote-control",
        "resume",
        "review",
        "sandbox",
        "unarchive",
        "update",
    ];
    const VALUE_OPTIONS: [&str; 22] = [
        "-a",
        "--ask-for-approval",
        "-c",
        "--config",
        "-C",
        "--cd",
        "-i",
        "--image",
        "-m",
        "--model",
        "-p",
        "--profile",
        "-P",
        "--permission-profile",
        "-s",
        "--sandbox",
        "--add-dir",
        "--disable",
        "--enable",
        "--env",
        "--local-provider",
        "--service-tier",
    ];
    const DIRECT_OPTIONS: [&str; 7] = [
        "-h",
        "--help",
        "-V",
        "--version",
        "--no-daemon",
        "--remote",
        "--cloud",
    ];
    let mut subcommand: Option<&str> = None;
    let mut tokens = args.iter();
    while let Some(token) = tokens.next() {
        if token == "--" {
            break;
        }
        if DIRECT_OPTIONS.contains(&token.split('=').next().unwrap_or_default()) {
            return false;
        }
        if VALUE_OPTIONS.contains(&token.as_str()) {
            tokens.next();
        } else if subcommand.is_none() && !token.starts_with('-') {
            subcommand = Some(token);
        }
    }
    subcommand.is_none_or(|command| {
        !CLI_COMMANDS.contains(&command) || matches!(command, "resume" | "fork")
    })
}
