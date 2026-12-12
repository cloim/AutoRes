//! Paths, hashing, time and logging shared by the watcher, the scheduler and the installer.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use chrono::{Duration, Local, LocalResult, NaiveDateTime, NaiveTime, TimeZone};
use sha2::{Digest, Sha256};

pub const APP_NAME: &str = "AutoRes";
const LOG_LIMIT: u64 = 131_072;

static LOG_FILE: OnceLock<PathBuf> = OnceLock::new();

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

pub fn user_home() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// `%LOCALAPPDATA%\AutoRes` on Windows, `~/.local/state/autores` elsewhere.
pub fn state_dir() -> PathBuf {
    if let Some(folder) = std::env::var_os("AUTORES_STATE_DIR") {
        return PathBuf::from(folder);
    }
    match std::env::var_os("LOCALAPPDATA") {
        Some(local) if cfg!(windows) => PathBuf::from(local).join(APP_NAME),
        _ => user_home().join(".local").join("state").join("autores"),
    }
}

pub fn socket_dir() -> PathBuf {
    state_dir().join("sockets")
}

/// Resolve links and junctions without the `\\?\` prefix that `canonicalize` adds on Windows.
pub fn resolve(path: &Path) -> PathBuf {
    match std::fs::canonicalize(path) {
        Ok(real) => strip_verbatim(real),
        Err(_) => std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()),
    }
}

fn strip_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => path,
    }
}

pub fn normcase(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.to_lowercase().replace('/', "\\")
    } else {
        text.into_owned()
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Short stable key for a Codex home, used to name its tab sockets.
pub fn home_key(home: &Path) -> String {
    sha256_hex(normcase(&resolve(home)).as_bytes())[..16].to_string()
}

pub fn local_time(timestamp: i64) -> String {
    match Local.timestamp_opt(timestamp, 0) {
        LocalResult::Single(time) | LocalResult::Ambiguous(time, _) => {
            time.format("%Y-%m-%d %H:%M").to_string()
        }
        LocalResult::None => timestamp.to_string(),
    }
}

fn local_timestamp(naive: NaiveDateTime) -> Option<i64> {
    match Local.from_local_datetime(&naive) {
        LocalResult::Single(time) | LocalResult::Ambiguous(time, _) => Some(time.timestamp()),
        LocalResult::None => None,
    }
}

/// Unix time for local `HH:MM` (its next occurrence) or `YYYY-MM-DD HH:MM`.
pub fn parse_reset_time(text: &str, now: i64) -> Result<i64> {
    let text = text
        .replace('T', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let format_error = "예약 시각은 HH:MM 또는 YYYY-MM-DD HH:MM 형식으로 입력하세요.";
    if let Ok(clock) = NaiveTime::parse_from_str(&text, "%H:%M") {
        let Some(today) = Local.timestamp_opt(now, 0).single() else {
            bail!(format_error)
        };
        let mut due = today.date_naive().and_time(clock);
        if local_timestamp(due).is_none_or(|time| time <= now) {
            due += Duration::days(1);
        }
        return local_timestamp(due).ok_or_else(|| anyhow::anyhow!(format_error));
    }
    let Ok(naive) = NaiveDateTime::parse_from_str(&text, "%Y-%m-%d %H:%M") else {
        bail!(format_error)
    };
    let Some(due) = local_timestamp(naive) else {
        bail!(format_error)
    };
    if due <= now {
        bail!("이미 지난 시각은 예약할 수 없습니다.");
    }
    Ok(due)
}

/// Send warnings to the rotating watcher log instead of stderr (used by the background poller).
pub fn log_to_file(path: PathBuf) {
    let _ = LOG_FILE.set(path);
}

pub fn warn(message: &str) {
    let Some(path) = LOG_FILE.get() else {
        eprintln!("autores: {message}");
        return;
    };
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() >= LOG_LIMIT) {
        let _ = std::fs::rename(path, path.with_extension("log.1"));
    }
    let stamp = Local::now().format("%Y-%m-%d %H:%M:%S");
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{stamp} WARNING {message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> i64 {
        local_timestamp(NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap()).unwrap()
    }

    #[test]
    fn parses_clock_times_to_the_next_occurrence() {
        let now = at("2026-01-01 18:00");
        assert_eq!(
            parse_reset_time("23:00", now).unwrap(),
            at("2026-01-01 23:00")
        );
        assert_eq!(
            parse_reset_time("07:30", now).unwrap(),
            at("2026-01-02 07:30")
        );
        assert_eq!(
            parse_reset_time("2026-01-03 09:15", now).unwrap(),
            at("2026-01-03 09:15")
        );
        assert_eq!(
            parse_reset_time("2026-01-03T09:15", now).unwrap(),
            at("2026-01-03 09:15")
        );
        for text in ["2025-12-31 09:00", "tomorrow", "25:99"] {
            assert!(parse_reset_time(text, now).is_err(), "{text}");
        }
    }

    #[test]
    fn home_key_is_stable_for_case_and_separators() {
        let folder = tempfile::tempdir().unwrap();
        let upper = PathBuf::from(folder.path().to_string_lossy().to_uppercase());
        if cfg!(windows) {
            assert_eq!(home_key(folder.path()), home_key(&upper));
        }
        assert_eq!(home_key(folder.path()).len(), 16);
    }
}
