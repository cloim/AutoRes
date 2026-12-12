//! Antigravity CLI `Stop` hook: wait for a reported quota reset inside the same turn, then continue it.

use std::io::Read;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

const MAX_COOLDOWN: f64 = 7.0 * 24.0 * 60.0 * 60.0;
const RESET_GRACE: f64 = 15.0;
const MIN_REPEAT_DELAY: f64 = 60.0;
const AGENT_PROCESS: &str = "agy.exe";
const EXIT_CHECK: Duration = Duration::from_secs(2);

// Fixed patterns covered by tests. A pattern that fails to build matches nothing, so the hook stops safely.
static QUOTA_STATUS: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:RESOURCE_?EXHAUSTED|HTTP\s+429)\b").ok());
static QUOTA_MESSAGE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:individual quota reached|(?:5-hour|weekly) (?:third-party )?usage limit reached|you have exhausted your capacity on this model)\b",
    )
    .ok()
});
// The duration must end at a delimiter or the end of the message (no look-ahead in this regex engine).
static RESET_DELAY: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:resets in|your quota will reset after)\s+((?:\d{1,6}(?:\.\d{1,3})?[hms])+)(?:[\s.,:;)]|$)")
        .ok()
});
static DURATION_PART: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(\d+(?:\.\d+)?)([hms])").ok());

fn matches(pattern: &Option<Regex>, text: &str) -> bool {
    pattern
        .as_ref()
        .is_some_and(|pattern| pattern.is_match(text))
}

pub fn continue_reply() -> Value {
    json!({
        "decision": "continue",
        "reason": "The quota reset time has passed. Continue the unfinished user task from this conversation.",
    })
}

pub fn stop_reply() -> Value {
    json!({"decision": ""})
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(fields)) => !fields.is_empty(),
    }
}

/// Seconds to wait before continuing, or `None` when this stop is not a recoverable quota error.
pub fn reset_delay(event: &Value) -> Option<f64> {
    // Only an integer counts; `as_i64` rejects floats.
    let execution = event.get("executionNum").and_then(Value::as_i64)?;
    let termination = match event.get("terminationReason") {
        Some(Value::String(reason)) => reason.to_uppercase(),
        _ => String::new(),
    };
    if event.get("hookEventName").and_then(Value::as_str) != Some("Stop")
        || termination != "ERROR"
        || event.get("fullyIdle") != Some(&Value::Bool(true))
        || execution < 0
    {
        return None;
    }
    let conversation = event
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;
    let transcript = event.get("transcriptPath").and_then(Value::as_str)?;
    let parts: Vec<String> = transcript
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .map(str::to_lowercase)
        .collect();
    let expected = [
        "antigravity-cli",
        "brain",
        &conversation.to_lowercase(),
        ".system_generated",
        "logs",
        "transcript.jsonl",
    ];
    if parts.len() < expected.len() || parts[parts.len() - expected.len()..] != expected {
        return None;
    }
    let error = event.get("error").and_then(Value::as_str)?;
    if !matches(&QUOTA_STATUS, error) || !matches(&QUOTA_MESSAGE, error) {
        return None;
    }
    let (Some(reset_delay), Some(duration_part)) = (RESET_DELAY.as_ref(), DURATION_PART.as_ref())
    else {
        return None;
    };
    let delay = reset_delay
        .captures_iter(error)
        .map(|found| {
            duration_part
                .captures_iter(&found[1].to_lowercase())
                .map(|part| {
                    let amount: f64 = part[1].parse().unwrap_or(0.0);
                    amount
                        * match &part[2] {
                            "h" => 3600.0,
                            "m" => 60.0,
                            _ => 1.0,
                        }
                })
                .sum::<f64>()
        })
        .fold(-1.0, f64::max);
    // A fresh quota window can stop an already resumed turn. Avoid rapid re-entry on the just-expired window.
    let minimum = if execution != 0 || truthy(event.get("continuationActive")) {
        MIN_REPEAT_DELAY
    } else {
        0.0
    };
    (minimum <= delay && delay <= MAX_COOLDOWN).then_some(delay + RESET_GRACE)
}

pub fn decide(event: &Value, orca_pane: bool, wait: impl FnOnce(f64) -> bool) -> Value {
    if orca_pane && event.is_object() && reset_delay(event).is_some_and(wait) {
        return continue_reply();
    }
    stop_reply()
}

/// The nearest `agy.exe` ancestor of this hook process, with its start time to detect PID reuse.
fn agent_ancestor(system: &System) -> Option<(Pid, u64)> {
    let mut pid = system.process(sysinfo::get_current_pid().ok()?)?.parent()?;
    for _ in 0..64 {
        let process = system.process(pid)?;
        if process.name().eq_ignore_ascii_case(AGENT_PROCESS) {
            return Some((pid, process.start_time()));
        }
        pid = process.parent()?;
    }
    None
}

/// Wait while the Antigravity process that ran this hook stays open. Returns false if it exits first.
pub fn wait_for_reset(seconds: f64) -> bool {
    let Ok(mut system) = System::new() else {
        return false;
    };
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    let Some((pid, started)) = agent_ancestor(&system) else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs_f64(seconds.max(0.0));
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return true;
        }
        std::thread::sleep(remaining.min(EXIT_CHECK));
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            true,
            ProcessRefreshKind::nothing(),
        );
        if system
            .process(pid)
            .is_none_or(|process| process.start_time() != started)
        {
            return false;
        }
    }
}

pub fn hook_main() {
    let mut input = String::new();
    let reply = match std::io::stdin()
        .read_to_string(&mut input)
        .ok()
        .and_then(|_| serde_json::from_str(&input).ok())
    {
        Some(event) => {
            let orca_pane = std::env::var_os("ORCA_PANE_KEY").is_some_and(|key| !key.is_empty());
            decide(&event, orca_pane, wait_for_reset)
        }
        None => stop_reply(),
    };
    println!("{reply}");
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUOTA_ERROR: &str =
        "RESOURCE_EXHAUSTED (code 429): Individual quota reached. Resets in 4h53m52s.";
    const CONVERSATION: &str = "ec33ebf9-0cba-4100-8142-c61503f6c587";

    fn stop_event(fields: Value) -> Value {
        let mut event = json!({
            "hookEventName": "Stop",
            "terminationReason": "ERROR",
            "error": QUOTA_ERROR,
            "fullyIdle": true,
            "executionNum": 0,
            "continuationActive": false,
            "conversationId": CONVERSATION,
            "transcriptPath": format!("C:/Users/test/.gemini/antigravity-cli/brain/{CONVERSATION}/.system_generated/logs/transcript.jsonl"),
        });
        if let (Some(event), Value::Object(fields)) = (event.as_object_mut(), fields) {
            event.extend(fields);
        }
        event
    }

    #[test]
    fn resumes_same_hook_after_reported_reset() {
        let mut waited = None;
        let reply = decide(&stop_event(json!({})), true, |seconds| {
            waited = Some(seconds);
            true
        });
        assert_eq!(reply, continue_reply());
        assert_eq!(waited, Some(17_647.0));
    }

    #[test]
    fn repeated_limits_and_weekly_duration() {
        let event = stop_event(json!({
            "executionNum": 1,
            "continuationActive": true,
            "error": "HTTP 429: weekly third-party usage limit reached. Resets in 167h59m59s.",
        }));
        assert_eq!(reset_delay(&event), Some(604_814.0));
        let short = stop_event(json!({
            "executionNum": 1, "continuationActive": true, "error": QUOTA_ERROR.replace("4h53m52s", "5s"),
        }));
        assert_eq!(reset_delay(&short), None);
    }

    #[test]
    fn accepts_model_quota_only_with_reset() {
        let error = "ResourceExhausted: You have exhausted your capacity on this model. Your quota will reset after 2m3.5s.";
        assert_eq!(
            reset_delay(&stop_event(json!({"error": error}))),
            Some(138.5)
        );
    }

    #[test]
    fn skips_other_errors_and_unsafe_states() {
        let ide = stop_event(json!({}))["transcriptPath"]
            .as_str()
            .unwrap_or_default()
            .replace("-cli/", "-ide/");
        for fields in [
            json!({"error": "HTTP 429: Server overloaded. Resets in 2m."}),
            json!({"error": "HTTP 429: Individual quota reached."}),
            json!({"error": "HTTP 429: Individual quota reached. Resets in 169h."}),
            json!({"error": "AGY_ERROR: Individual quota reached. Resets in 5s."}),
            json!({"terminationReason": "USER_CANCELED"}),
            json!({"fullyIdle": false}),
            json!({"executionNum": 1.0}),
            json!({"transcriptPath": ide}),
            json!({"conversationId": "different-conversation"}),
        ] {
            let case = fields.to_string();
            assert_eq!(reset_delay(&stop_event(fields)), None, "{case}");
        }
    }

    #[test]
    fn only_acts_in_orca_and_stops_when_process_exits() {
        let mut called = false;
        assert_eq!(
            decide(&stop_event(json!({})), false, |_| {
                called = true;
                true
            }),
            stop_reply()
        );
        assert!(!called);
        assert_eq!(
            decide(&stop_event(json!({})), true, |_| false),
            stop_reply()
        );
    }

    #[test]
    fn without_an_agent_ancestor_the_hook_does_not_wait() {
        // The test runner is not started by agy.exe, so the hook returns at once instead of blocking.
        assert!(!wait_for_reset(30.0));
    }
}
