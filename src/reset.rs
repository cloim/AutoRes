//! Redeem Codex rate-limit reset credits at a reserved time, nearest expiry first.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Value, json};

use crate::codex::{CodexError, Connector};
use crate::store::text;
use crate::util::{normcase, resolve, user_home, warn};
use crate::watch::account_fingerprint;

/// A reservation missed while the PC slept this long is not redeemed.
pub const RESET_MISSED_AFTER: i64 = 2 * 3600;
pub const RESET_RETRY_WINDOW: i64 = 30 * 60;

pub fn reset_label(phase: &str) -> &str {
    match phase {
        "pending" => "예약됨",
        "redeeming" => "사용 요청 중",
        "reset" => "리셋 완료",
        "nothing_to_reset" => "리셋할 한도 없음(리셋권 유지)",
        "no_credit" => "사용할 리셋권 없음",
        "account_changed" => "계정 변경으로 중지",
        "missed" => "예약 시각을 놓쳐 건너뜀",
        "failed" => "실패",
        "cancelled" => "취소됨",
        other => other,
    }
}

pub struct Reservation {
    pub id: i64,
    pub home: String,
    pub executable: String,
    pub due_at: i64,
    pub phase: String,
    pub idempotency_key: String,
    pub credit_id: Option<String>,
    pub account: String,
    pub detail: Option<String>,
}

const RESERVATION_COLUMNS: &str =
    "id, home, executable, due_at, phase, idempotency_key, credit_id, account, detail";

impl Reservation {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            home: row.get(1)?,
            executable: row.get(2)?,
            due_at: row.get(3)?,
            phase: row.get(4)?,
            idempotency_key: row.get(5)?,
            credit_id: row.get(6)?,
            account: row.get(7)?,
            detail: row.get(8)?,
        })
    }
}

pub fn recent_reservations(db: &Connection, limit: i64) -> Result<Vec<Reservation>> {
    let mut statement = db.prepare(&format!(
        "SELECT {RESERVATION_COLUMNS} FROM resets ORDER BY id DESC LIMIT ?1"
    ))?;
    Ok(statement
        .query_map([limit], Reservation::from_row)?
        .collect::<rusqlite::Result<_>>()?)
}

fn reload(db: &Connection, id: i64) -> Result<Option<Reservation>> {
    Ok(db
        .query_row(
            &format!("SELECT {RESERVATION_COLUMNS} FROM resets WHERE id=?1"),
            [id],
            Reservation::from_row,
        )
        .optional()?)
}

/// Available credits, nearest expiry first, or `None` when the server reports only a count.
pub fn usable_reset_credits(result: &Value, now: i64) -> Option<Vec<Value>> {
    let summary = result.get("rateLimitResetCredits").unwrap_or(&Value::Null);
    let Some(credits) = summary.get("credits").and_then(Value::as_array) else {
        let count = summary
            .get("availableCount")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        return if count > 0 { None } else { Some(Vec::new()) };
    };
    let expires = |credit: &Value| credit.get("expiresAt").and_then(Value::as_i64);
    let mut usable: Vec<Value> = credits
        .iter()
        .filter(|credit| {
            credit.get("status").and_then(Value::as_str) == Some("available")
                && credit
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty())
                && expires(credit).is_none_or(|at| at > now)
        })
        // The caller owns the sorted list; the server reply is dropped afterwards.
        .cloned()
        .collect();
    usable.sort_by_key(|credit| {
        (
            expires(credit).is_none(),
            expires(credit).unwrap_or(0),
            credit.get("grantedAt").and_then(Value::as_i64).unwrap_or(0),
        )
    });
    Some(usable)
}

pub fn read_reset_credits(
    connector: &dyn Connector,
    executable: &Path,
    home: &Path,
    now: i64,
) -> Result<Option<Vec<Value>>> {
    let mut api = connector.stdio(executable, home)?;
    Ok(usable_reset_credits(
        &api.request("account/rateLimits/read", json!({}))?,
        now,
    ))
}

pub fn schedule_reset(
    db: &Connection,
    connector: &dyn Connector,
    executable: &Path,
    home: &Path,
    due_at: i64,
    now: i64,
) -> Result<(i64, Option<Vec<Value>>)> {
    let mut api = connector.stdio(executable, home)?;
    let fingerprint = account_fingerprint(api.as_mut())?;
    let credits = usable_reset_credits(&api.request("account/rateLimits/read", json!({}))?, now);
    db.execute(
        "INSERT INTO resets (home, executable, due_at, created_at, phase, idempotency_key, account)
         VALUES (?1, ?2, ?3, ?4, 'pending', ?5, ?6)",
        params![
            home.to_string_lossy(),
            executable.to_string_lossy(),
            due_at,
            now,
            uuid::Uuid::new_v4().to_string(),
            fingerprint
        ],
    )?;
    Ok((db.last_insert_rowid(), credits))
}

/// Matching the read phase keeps an overlapping tick or a cancellation from being overwritten.
fn change_reset(
    db: &Connection,
    reservation: &Reservation,
    values: &[(&str, SqlValue)],
) -> Result<bool> {
    let updates: Vec<String> = values
        .iter()
        .map(|(column, _)| format!("{column}=?"))
        .collect();
    let guard = [SqlValue::Integer(reservation.id), text(&reservation.phase)];
    let bound = values.iter().map(|(_, value)| value).chain(guard.iter());
    Ok(db.execute(
        &format!(
            "UPDATE resets SET {} WHERE id=? AND phase=?",
            updates.join(", ")
        ),
        rusqlite::params_from_iter(bound),
    )? == 1)
}

fn finish(
    db: &Connection,
    reservation: &Reservation,
    phase: &str,
    now: i64,
    detail: Option<&str>,
) -> Result<bool> {
    let mut values = vec![
        ("phase", text(phase)),
        ("finished_at", SqlValue::Integer(now)),
    ];
    if let Some(detail) = detail {
        values.push(("detail", text(detail)));
    }
    change_reset(db, reservation, &values)
}

fn outcome_phase(outcome: &str) -> Option<&'static str> {
    match outcome {
        "reset" | "alreadyRedeemed" => Some("reset"),
        "nothingToReset" => Some("nothing_to_reset"),
        "noCredit" => Some("no_credit"),
        _ => None,
    }
}

pub fn process_reset(
    db: &Connection,
    reservation: Reservation,
    now: i64,
    connector: &dyn Connector,
) -> Result<()> {
    let mut reservation = reservation;
    if reservation.phase == "pending" {
        if now - reservation.due_at > RESET_MISSED_AFTER {
            finish(db, &reservation, "missed", now, None)?;
            return Ok(());
        }
        if !change_reset(db, &reservation, &[("phase", text("redeeming"))])? {
            return Ok(());
        }
        let Some(claimed) = reload(db, reservation.id)? else {
            return Ok(());
        };
        reservation = claimed;
    }
    let result = (|| -> Result<Option<Value>> {
        let mut api = connector.stdio(
            Path::new(&reservation.executable),
            Path::new(&reservation.home),
        )?;
        if account_fingerprint(api.as_mut())? != reservation.account {
            finish(db, &reservation, "account_changed", now, None)?;
            return Ok(None);
        }
        if reservation.credit_id.is_none() {
            let credits =
                usable_reset_credits(&api.request("account/rateLimits/read", json!({}))?, now)
                    .ok_or_else(|| {
                        CodexError::Failed(
                            "리셋권 만료 정보를 받지 못해 사용 순서를 정할 수 없습니다.".into(),
                        )
                    })?;
            let Some(nearest) = credits
                .first()
                .and_then(|credit| credit.get("id"))
                .and_then(Value::as_str)
            else {
                finish(db, &reservation, "no_credit", now, None)?;
                return Ok(None);
            };
            // Keep the chosen credit with the idempotency key so a retry repeats the same request.
            if !change_reset(db, &reservation, &[("credit_id", text(nearest))])? {
                return Ok(None);
            }
            match reload(db, reservation.id)? {
                Some(chosen) => reservation = chosen,
                None => return Ok(None),
            }
        }
        Ok(Some(api.request(
            "account/rateLimitResetCredit/consume",
            json!({"idempotencyKey": reservation.idempotency_key, "creditId": reservation.credit_id}),
        )?))
    })();
    let reply = match result {
        Ok(Some(reply)) => reply,
        Ok(None) => return Ok(()),
        Err(error)
            if error.downcast_ref::<CodexError>().is_some()
                || error.downcast_ref::<std::io::Error>().is_some() =>
        {
            if now - reservation.due_at > RESET_RETRY_WINDOW {
                finish(db, &reservation, "failed", now, Some(&error.to_string()))?;
            } else {
                warn(&format!("reset #{}: {error}", reservation.id));
            }
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let outcome = reply
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(phase) = outcome_phase(outcome) else {
        finish(
            db,
            &reservation,
            "failed",
            now,
            Some(&format!("알 수 없는 응답: {outcome}")),
        )?;
        return Ok(());
    };
    if finish(db, &reservation, phase, now, None)? && phase == "reset" {
        // Let threads waiting on this account resume in the same tick.
        db.execute(
            "UPDATE jobs SET next_check=?1 WHERE home=?2 AND phase IN ('waiting', 'waiting_connection')",
            params![now, reservation.home],
        )?;
    }
    Ok(())
}

pub fn poll_resets(db: &Connection, now: i64, connector: &dyn Connector) {
    let due = (|| -> Result<Vec<Reservation>> {
        let mut statement = db.prepare(&format!(
            "SELECT {RESERVATION_COLUMNS} FROM resets WHERE phase IN ('pending', 'redeeming') AND due_at <= ?1
             ORDER BY due_at, id"
        ))?;
        Ok(statement
            .query_map([now], Reservation::from_row)?
            .collect::<rusqlite::Result<_>>()?)
    })();
    match due {
        Ok(reservations) => {
            for reservation in reservations {
                let id = reservation.id;
                if let Err(error) = process_reset(db, reservation, now, connector) {
                    warn(&format!("reset #{id}: {error}"));
                }
            }
        }
        Err(error) => warn(&format!("reset schedule: {error}")),
    }
}

pub fn cancel_reservation(db: &Connection, id: i64, now: i64) -> Result<bool> {
    Ok(db.execute(
        "UPDATE resets SET phase='cancelled', finished_at=?1 WHERE id=?2 AND phase='pending'",
        params![now, id],
    )? == 1)
}

/// `(label, home)` for the default Codex login and each Orca-managed Codex account.
pub fn codex_accounts() -> Vec<(String, PathBuf)> {
    let mut accounts = Vec::new();
    let default = user_home().join(".codex");
    if default.join("auth.json").is_file() {
        accounts.push(("codex".to_string(), resolve(&default)));
    }
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(user_home);
    let mut orca: Vec<PathBuf> = std::fs::read_dir(base.join("orca").join("codex-accounts"))
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path().join("home"))
                .collect()
        })
        .unwrap_or_default();
    orca.sort();
    for home in orca
        .into_iter()
        .filter(|home| home.join("auth.json").is_file())
    {
        let id = home
            .parent()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        accounts.push((format!("orca:{}", &id[..id.len().min(8)]), resolve(&home)));
    }
    accounts
}

pub fn account_label(home: &str, accounts: &[(String, PathBuf)]) -> String {
    let wanted = normcase(Path::new(home));
    accounts
        .iter()
        .find(|(_, path)| normcase(path) == wanted)
        .map(|(label, _)| label.clone())
        .unwrap_or_else(|| home.to_string())
}

/// Pick the account by name, ID prefix or folder; otherwise `CODEX_HOME`, otherwise the only credit holder.
pub fn pick_account(
    selector: Option<&str>,
    accounts: &[(String, PathBuf)],
    credit_counts: &[(String, usize)],
    codex_home: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(selector) = selector {
        if Path::new(selector).is_dir() {
            return Ok(resolve(Path::new(selector)));
        }
        let wanted = selector.strip_prefix("orca:").unwrap_or(selector);
        let matches: Vec<&PathBuf> = accounts
            .iter()
            .filter(|(label, _)| {
                label == selector
                    || label
                        .rsplit(':')
                        .next()
                        .is_some_and(|id| id.starts_with(wanted))
            })
            .map(|(_, home)| home)
            .collect();
        if let [home] = matches.as_slice() {
            return Ok((*home).to_path_buf());
        }
        let names: Vec<&str> = accounts.iter().map(|(label, _)| label.as_str()).collect();
        bail!(
            "계정 '{selector}'을 하나로 정할 수 없습니다. 사용 가능: {}",
            names.join(", ")
        );
    }
    if let Some(home) = codex_home {
        return Ok(resolve(home));
    }
    let holders: Vec<&str> = credit_counts
        .iter()
        .filter(|(_, count)| *count > 0)
        .map(|(label, _)| label.as_str())
        .collect();
    match holders.as_slice() {
        [label] => accounts
            .iter()
            .find(|(name, _)| name == label)
            .map(|(_, home)| home.to_path_buf())
            .ok_or_else(|| anyhow::anyhow!("계정 '{label}'을 찾을 수 없습니다.")),
        [] => bail!("리셋권이 있는 계정이 없습니다. --account로 계정을 지정할 수 있습니다."),
        many => bail!(
            "리셋권이 있는 계정이 여럿입니다. --account로 지정하세요: {}",
            many.join(", ")
        ),
    }
}
