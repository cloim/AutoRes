//! SQLite state shared by the watcher, the reset scheduler and the terminal commands.

use std::path::Path;

use anyhow::Result;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, Row, params};

pub const ACTIVE: [&str; 3] = ["armed", "waiting", "waiting_connection"];
pub const DELIVERING: [&str; 3] = ["sending", "queued", "uncertain"];

pub fn connect(folder: &Path) -> Result<Connection> {
    std::fs::create_dir_all(folder)?;
    let db = Connection::open(folder.join("jobs.sqlite3"))?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS jobs (
            home TEXT NOT NULL, thread TEXT NOT NULL, executable TEXT NOT NULL,
            rollout TEXT NOT NULL, armed_at INTEGER NOT NULL, phase TEXT NOT NULL,
            target TEXT, next_check INTEGER NOT NULL, observed_version INTEGER,
            marker TEXT, detail TEXT, PRIMARY KEY (home, thread)
        );
        BEGIN;
        CREATE TABLE IF NOT EXISTS attempts (
            home TEXT NOT NULL, thread TEXT NOT NULL, turn TEXT NOT NULL,
            PRIMARY KEY (home, thread, turn)
        );
        CREATE TABLE IF NOT EXISTS resets (
            id INTEGER PRIMARY KEY AUTOINCREMENT, home TEXT NOT NULL, executable TEXT NOT NULL,
            due_at INTEGER NOT NULL, created_at INTEGER NOT NULL, phase TEXT NOT NULL,
            idempotency_key TEXT NOT NULL, credit_id TEXT, account TEXT NOT NULL,
            detail TEXT, finished_at INTEGER
        );
        INSERT OR IGNORE INTO attempts (home, thread, turn)
            SELECT home, thread, target FROM jobs WHERE marker IS NOT NULL AND target IS NOT NULL;
        COMMIT;",
    )?;
    Ok(db)
}

#[derive(Debug)]
pub struct Job {
    pub rowid: i64,
    pub home: String,
    pub thread: String,
    pub executable: String,
    pub rollout: String,
    pub armed_at: i64,
    pub phase: String,
    pub target: Option<String>,
    pub next_check: i64,
    pub observed_version: Option<i64>,
    pub marker: Option<String>,
    pub detail: Option<String>,
}

pub const JOB_COLUMNS: &str = "rowid, home, thread, executable, rollout, armed_at, phase, target, next_check, observed_version, marker, detail";

impl Job {
    pub fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            rowid: row.get(0)?,
            home: row.get(1)?,
            thread: row.get(2)?,
            executable: row.get(3)?,
            rollout: row.get(4)?,
            armed_at: row.get(5)?,
            phase: row.get(6)?,
            target: row.get(7)?,
            next_check: row.get(8)?,
            observed_version: row.get(9)?,
            marker: row.get(10)?,
            detail: row.get(11)?,
        })
    }

    pub fn is_live(&self) -> bool {
        ACTIVE.contains(&self.phase.as_str()) || DELIVERING.contains(&self.phase.as_str())
    }
}

pub fn find_job(db: &Connection, home: &str, thread: &str) -> Result<Option<Job>> {
    Ok(db
        .query_row(
            &format!("SELECT {JOB_COLUMNS} FROM jobs WHERE home=?1 AND thread=?2"),
            params![home, thread],
            Job::from_row,
        )
        .optional()?)
}

pub fn attempted(db: &Connection, home: &str, thread: &str, turn: &str) -> Result<bool> {
    Ok(db
        .query_row(
            "SELECT 1 FROM attempts WHERE home=?1 AND thread=?2 AND turn=?3",
            params![home, thread, turn],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

pub fn text(value: &str) -> SqlValue {
    SqlValue::Text(value.to_string())
}

pub fn maybe_text(value: Option<&str>) -> SqlValue {
    value.map_or(SqlValue::Null, text)
}

/// Update a job only if nobody changed it since it was read, so a stale tick cannot overwrite
/// a user cancellation or a competing dispatch. With `attempted_turn`, also record the single
/// resume attempt for that failed turn in the same transaction.
pub fn change(
    db: &Connection,
    job: &Job,
    attempted_turn: Option<&str>,
    values: &[(&str, SqlValue)],
) -> Result<bool> {
    const ALLOWED: [&str; 6] = [
        "phase",
        "target",
        "next_check",
        "observed_version",
        "marker",
        "detail",
    ];
    let updates: Vec<String> = values
        .iter()
        .map(|(column, _)| {
            assert!(ALLOWED.contains(column), "unexpected job column {column}");
            format!("{column}=?")
        })
        .collect();
    let guard = [
        text(&job.home),
        text(&job.thread),
        text(&job.phase),
        SqlValue::Integer(job.armed_at),
        SqlValue::Integer(job.next_check),
        maybe_text(attempted_turn),
        maybe_text(attempted_turn),
    ];
    let bound = values.iter().map(|(_, value)| value).chain(guard.iter());
    let transaction = db.unchecked_transaction()?;
    let changed = transaction.execute(
        &format!(
            "UPDATE jobs SET {} WHERE home=? AND thread=? AND phase=? AND armed_at=? AND next_check=?
             AND (? IS NULL OR NOT EXISTS (
                 SELECT 1 FROM attempts WHERE home=jobs.home AND thread=jobs.thread AND turn=?
             ))",
            updates.join(", ")
        ),
        rusqlite::params_from_iter(bound),
    )? == 1;
    if changed && let Some(turn) = attempted_turn {
        transaction.execute(
            "INSERT INTO attempts VALUES (?1, ?2, ?3)",
            params![job.home, job.thread, turn],
        )?;
    }
    transaction.commit()?;
    Ok(changed)
}

/// Insert a job, or re-arm one whose phase allows it. Returns whether the job is (re)armed.
pub fn register(
    db: &Connection,
    home: &str,
    thread: &str,
    rollout: &str,
    fingerprint: &str,
    armed_at: i64,
    executable: Option<&str>,
) -> Result<bool> {
    let eligible = if executable.is_some() {
        "'resumed', 'skipped', 'cancelled', 'account_changed'"
    } else {
        "'resumed', 'skipped'"
    };
    Ok(db.execute(
        &format!(
            "INSERT INTO jobs (home, thread, executable, rollout, armed_at, phase, next_check, detail)
             VALUES (?1, ?2, ?3, ?4, ?5, 'armed', 0, ?6)
             ON CONFLICT (home, thread) DO UPDATE SET
                executable=excluded.executable, rollout=excluded.rollout, armed_at=excluded.armed_at,
                phase='armed', target=NULL, next_check=0, observed_version=NULL,
                marker=NULL, detail=excluded.detail
             WHERE jobs.phase IN ({eligible})"
        ),
        params![home, thread, executable.unwrap_or(""), rollout, armed_at, fingerprint],
    )? == 1)
}
