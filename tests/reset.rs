//! Reset-credit reservations ported from the Python predecessor's regression tests.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use autores::codex::{Api, CodexError, CodexResult, Connector};
use autores::reset::{self, RESET_MISSED_AFTER, RESET_RETRY_WINDOW, pick_account};
use autores::store;
use rusqlite::Connection;
use serde_json::{Value, json};

enum Outcome {
    Reply(&'static str),
    Fail,
}

struct Script {
    credits: Option<Vec<Value>>,
    outcomes: Vec<Outcome>,
    email: &'static str,
    consumed: Vec<Value>,
}

#[derive(Clone)]
struct Fake(Rc<RefCell<Script>>);

impl Fake {
    fn new(credits: Option<Vec<Value>>, outcomes: Vec<Outcome>) -> Self {
        Self(Rc::new(RefCell::new(Script {
            credits,
            outcomes,
            email: "user@example.com",
            consumed: Vec::new(),
        })))
    }

    fn consumed(&self) -> Vec<Value> {
        self.0.borrow().consumed.clone()
    }
}

impl Api for Fake {
    fn request(&mut self, method: &str, params: Value) -> CodexResult<Value> {
        let mut script = self.0.borrow_mut();
        match method {
            "account/read" => Ok(json!({"account": {"type": "chatgpt", "email": script.email}})),
            "account/rateLimits/read" => Ok(match &script.credits {
                None => json!({"rateLimitResetCredits": {"availableCount": 1, "credits": null}}),
                Some(credits) => {
                    json!({"rateLimitResetCredits": {"availableCount": credits.len(), "credits": credits}})
                }
            }),
            "account/rateLimitResetCredit/consume" => {
                script.consumed.push(params);
                match script.outcomes.remove(0) {
                    Outcome::Reply(outcome) => Ok(json!({"outcome": outcome})),
                    Outcome::Fail => Err(CodexError::Failed("timeout".into())),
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

impl Connector for Fake {
    fn stdio(&self, _executable: &Path, _home: &Path) -> CodexResult<Box<dyn Api>> {
        // Every connection shares this script.
        Ok(Box::new(self.clone()))
    }

    fn socket(&self, _path: &Path) -> CodexResult<Box<dyn Api>> {
        Ok(Box::new(self.clone()))
    }
}

fn credit(id: &str, expires: Option<i64>, status: &str) -> Value {
    json!({"id": id, "status": status, "expiresAt": expires, "grantedAt": 1, "resetType": "codexRateLimits"})
}

fn available(id: &str, expires: i64) -> Value {
    credit(id, Some(expires), "available")
}

const DUE: i64 = 1_000;

struct Lab {
    _folder: tempfile::TempDir,
    home: PathBuf,
    db: Connection,
}

impl Lab {
    fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let home = folder.path().to_path_buf();
        let db = store::connect(folder.path()).unwrap();
        Self {
            _folder: folder,
            home,
            db,
        }
    }

    fn schedule(&self, fake: &Fake) -> i64 {
        reset::schedule_reset(&self.db, fake, Path::new("codex.exe"), &self.home, DUE, 900)
            .unwrap()
            .0
    }

    fn row(&self) -> (String, String, Option<String>) {
        self.db
            .query_row(
                "SELECT phase, idempotency_key, credit_id FROM resets",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
    }

    fn phase(&self) -> String {
        self.row().0
    }
}

#[test]
fn uses_the_credit_that_expires_first() {
    let lab = Lab::new();
    let fake = Fake::new(
        Some(vec![
            available("later", 5_000),
            credit("never", None, "available"),
            available("soon", 2_000),
            available("expired", 1_000),
            credit("used", Some(1_500), "redeemed"),
        ]),
        vec![Outcome::Reply("reset")],
    );
    lab.schedule(&fake);
    reset::poll_resets(&lab.db, DUE, &fake);
    let consumed = fake.consumed();
    assert_eq!(consumed[0]["creditId"], "soon");
    assert_eq!(consumed[0]["idempotencyKey"], lab.row().1);
    assert_eq!(lab.phase(), "reset");
}

#[test]
fn waits_until_the_reserved_time() {
    let lab = Lab::new();
    let fake = Fake::new(
        Some(vec![available("soon", 2_000)]),
        vec![Outcome::Reply("reset")],
    );
    lab.schedule(&fake);
    reset::poll_resets(&lab.db, DUE - 1, &fake);
    assert!(fake.consumed().is_empty());
    assert_eq!(lab.phase(), "pending");
}

#[test]
fn retries_a_failed_request_with_the_same_key_and_credit() {
    let lab = Lab::new();
    let fake = Fake::new(
        Some(vec![available("soon", 2_000), available("later", 5_000)]),
        vec![Outcome::Fail, Outcome::Reply("alreadyRedeemed")],
    );
    lab.schedule(&fake);
    reset::poll_resets(&lab.db, DUE, &fake);
    assert_eq!(lab.phase(), "redeeming");
    fake.0.borrow_mut().credits = Some(vec![available("later", 5_000)]);
    reset::poll_resets(&lab.db, DUE + 60, &fake);
    let consumed = fake.consumed();
    assert_eq!(consumed[0], consumed[1]);
    assert_eq!(lab.phase(), "reset");
}

#[test]
fn marks_failure_after_the_retry_window() {
    let lab = Lab::new();
    let fake = Fake::new(
        Some(vec![available("soon", 2_000)]),
        vec![Outcome::Fail, Outcome::Fail],
    );
    lab.schedule(&fake);
    reset::poll_resets(&lab.db, DUE, &fake);
    reset::poll_resets(&lab.db, DUE + RESET_RETRY_WINDOW + 1, &fake);
    assert_eq!(lab.phase(), "failed");
}

#[test]
fn records_backend_outcomes_without_a_credit() {
    for (outcome, phase) in [
        ("nothingToReset", "nothing_to_reset"),
        ("noCredit", "no_credit"),
    ] {
        let lab = Lab::new();
        let fake = Fake::new(
            Some(vec![available("soon", 2_000)]),
            vec![Outcome::Reply(outcome)],
        );
        lab.schedule(&fake);
        reset::poll_resets(&lab.db, DUE, &fake);
        assert_eq!(lab.phase(), phase);
    }
}

#[test]
fn does_not_consume_without_credit_details_or_credits() {
    for (credits, phase) in [(None, "redeeming"), (Some(Vec::new()), "no_credit")] {
        let lab = Lab::new();
        let fake = Fake::new(credits, Vec::new());
        lab.schedule(&fake);
        reset::poll_resets(&lab.db, DUE, &fake);
        assert!(fake.consumed().is_empty());
        assert_eq!(lab.phase(), phase);
    }
}

#[test]
fn stops_when_the_account_changed() {
    let lab = Lab::new();
    lab.schedule(&Fake::new(Some(vec![available("soon", 2_000)]), Vec::new()));
    let other = Fake::new(Some(vec![available("soon", 2_000)]), Vec::new());
    other.0.borrow_mut().email = "other@example.com";
    reset::poll_resets(&lab.db, DUE, &other);
    assert!(other.consumed().is_empty());
    assert_eq!(lab.phase(), "account_changed");
}

#[test]
fn skips_a_reservation_missed_while_the_pc_was_off() {
    let lab = Lab::new();
    let fake = Fake::new(Some(vec![available("soon", 9_000)]), Vec::new());
    lab.schedule(&fake);
    reset::poll_resets(&lab.db, DUE + RESET_MISSED_AFTER + 1, &fake);
    assert!(fake.consumed().is_empty());
    assert_eq!(lab.phase(), "missed");
}

#[test]
fn cancelled_reservation_is_not_redeemed() {
    let lab = Lab::new();
    let fake = Fake::new(Some(vec![available("soon", 2_000)]), Vec::new());
    let id = lab.schedule(&fake);
    assert!(reset::cancel_reservation(&lab.db, id, 950).unwrap());
    assert!(!reset::cancel_reservation(&lab.db, id, 951).unwrap());
    reset::poll_resets(&lab.db, DUE, &fake);
    assert!(fake.consumed().is_empty());
    assert_eq!(lab.phase(), "cancelled");
}

#[test]
fn successful_reset_wakes_waiting_threads_of_the_same_account() {
    let lab = Lab::new();
    for (thread, home) in [
        ("same", lab.home.to_string_lossy().into_owned()),
        ("other", "elsewhere".to_string()),
    ] {
        lab.db
            .execute(
                "INSERT INTO jobs (home, thread, executable, rollout, armed_at, phase, next_check)
                 VALUES (?1, ?2, '', '', 0, 'waiting', 99999)",
                rusqlite::params![home, thread],
            )
            .unwrap();
    }
    let fake = Fake::new(
        Some(vec![available("soon", 2_000)]),
        vec![Outcome::Reply("reset")],
    );
    lab.schedule(&fake);
    reset::poll_resets(&lab.db, DUE, &fake);
    let mut statement = lab
        .db
        .prepare("SELECT thread, next_check FROM jobs ORDER BY thread")
        .unwrap();
    let checks: Vec<(String, i64)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        checks,
        vec![("other".to_string(), 99999), ("same".to_string(), DUE)]
    );
}

#[test]
fn picks_the_only_account_that_holds_credits() {
    let accounts = vec![
        ("codex".to_string(), PathBuf::from("a")),
        ("orca:1a2b3c4d".to_string(), PathBuf::from("b")),
        ("orca:12345678".to_string(), PathBuf::from("c")),
    ];
    let counts = |pairs: &[(&str, usize)]| -> Vec<(String, usize)> {
        pairs
            .iter()
            .map(|(label, count)| (label.to_string(), *count))
            .collect()
    };
    let only_orca = counts(&[("codex", 0), ("orca:1a2b3c4d", 2)]);
    assert_eq!(
        pick_account(None, &accounts, &only_orca, None).unwrap(),
        PathBuf::from("b")
    );
    assert_eq!(
        pick_account(Some("1a2b"), &accounts, &[], None).unwrap(),
        PathBuf::from("b")
    );
    assert_eq!(
        pick_account(Some("orca:1234"), &accounts, &[], None).unwrap(),
        PathBuf::from("c")
    );
    assert!(
        pick_account(
            None,
            &accounts,
            &counts(&[("codex", 1), ("orca:1a2b3c4d", 2)]),
            None
        )
        .is_err()
    );
    assert!(pick_account(None, &accounts, &counts(&[("codex", 0)]), None).is_err());
    assert!(pick_account(Some("zz"), &accounts, &[], None).is_err());
    let folder = tempfile::tempdir().unwrap();
    let inside_tui = pick_account(None, &accounts, &[], Some(folder.path())).unwrap();
    assert_eq!(inside_tui, autores::util::resolve(folder.path()));
}
