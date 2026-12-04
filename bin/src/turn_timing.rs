use std::fs;

use chrono::{DateTime, Utc};
use serde_json::Value;

/// Timing belongs to the user turn, not to the recorder's own MCP request.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TurnDuration {
    pub(crate) seconds: Option<f64>,
    pub(crate) source: &'static str,
    pub(crate) is_estimate: bool,
}

impl Default for TurnDuration {
    fn default() -> Self {
        Self {
            seconds: None,
            source: "unavailable",
            is_estimate: false,
        }
    }
}

impl TurnDuration {
    pub(crate) fn between(
        start: Option<DateTime<Utc>>,
        end: Option<DateTime<Utc>>,
        source: &'static str,
        is_estimate: bool,
    ) -> Self {
        let seconds = start.zip(end).and_then(|(start, end)| {
            (end - start).to_std().ok().map(|elapsed| {
                // Match the millisecond precision of Codex turn durations.
                elapsed.as_millis() as f64 / 1_000.0
            })
        });
        if seconds.is_none() {
            return Self::default();
        }
        Self {
            seconds,
            source,
            is_estimate,
        }
    }
}

pub(crate) fn parse_timestamp(value: Option<&Value>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value?.as_str()?)
        .ok()
        .map(|value| value.with_timezone(&Utc))
}

pub(crate) fn extract_codex_duration(
    transcript_path: Option<&str>,
    turn_id: Option<&str>,
    stop_received_at: DateTime<Utc>,
    has_response: bool,
) -> TurnDuration {
    let Some(content) = transcript_path.and_then(|path| fs::read_to_string(path).ok()) else {
        return TurnDuration::default();
    };
    codex_duration(&content, turn_id, stop_received_at, has_response)
}

fn codex_duration(
    content: &str,
    turn_id: Option<&str>,
    stop_received_at: DateTime<Utc>,
    has_response: bool,
) -> TurnDuration {
    let target = turn_id.map(str::trim).filter(|id| !id.is_empty());
    let mut current_turn = None;
    let mut active = false;
    let mut started_at = None;
    let mut response_completed_at = None;
    let mut completed_duration = TurnDuration::default();

    for line in content.lines() {
        let Ok(item) = serde_json::from_str::<Value>(line) else {
            // Stop can race with an append to the transcript.
            continue;
        };
        let payload = &item["payload"];
        if item["type"] == "event_msg" {
            let event_turn = payload["turn_id"].as_str();
            if payload["type"] == "task_started" {
                if target.is_some() && target != event_turn {
                    // Never use a later turn's Stop timestamp for the target turn.
                    if current_turn.is_some() {
                        active = false;
                        break;
                    }
                    continue;
                }
                current_turn = event_turn.map(str::to_string);
                active = true;
                started_at = parse_timestamp(item.get("timestamp"))
                    .or_else(|| DateTime::from_timestamp(payload["started_at"].as_i64()?, 0));
                response_completed_at = None;
                completed_duration = TurnDuration::default();
                continue;
            }
            if !active || event_turn != current_turn.as_deref() {
                continue;
            }
            if payload["type"] == "turn_aborted" {
                active = false;
                continue;
            }
            if payload["type"] == "task_complete" {
                active = false;
                // Available on completed transcripts; Stop normally runs before
                // this event is appended. Prefer the final response timestamp
                // below so recorder/upload latency is excluded when possible.
                if let Some(ms) = payload["duration_ms"]
                    .as_f64()
                    .filter(|ms| ms.is_finite() && *ms >= 0.0)
                {
                    completed_duration = TurnDuration {
                        seconds: Some(ms / 1_000.0),
                        source: "codex_task_complete_duration",
                        is_estimate: false,
                    };
                }
                continue;
            }
        }

        if active
            && item["type"] == "response_item"
            && payload["type"] == "message"
            && payload["role"] == "assistant"
            && payload["phase"] == "final_answer"
            && payload["status"] != "in_progress"
        {
            response_completed_at = parse_timestamp(item.get("timestamp"));
        }
    }

    if response_completed_at.is_some() {
        return TurnDuration::between(
            started_at,
            response_completed_at,
            "codex_task_started_to_final_answer",
            false,
        );
    }
    if completed_duration.seconds.is_some() {
        return completed_duration;
    }
    if active && has_response {
        return TurnDuration::between(
            started_at,
            Some(stop_received_at),
            "codex_task_started_to_stop_hook",
            true,
        );
    }
    TurnDuration::default()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn at(seconds: i64, millis: u32) -> DateTime<Utc> {
        DateTime::from_timestamp(seconds, millis * 1_000_000).unwrap()
    }

    fn start(id: &str, seconds: i64) -> Value {
        json!({"timestamp": at(seconds, 0).to_rfc3339(), "type": "event_msg",
            "payload": {"type": "task_started", "turn_id": id}})
    }

    fn response(seconds: i64, millis: u32, phase: &str) -> Value {
        json!({"timestamp": at(seconds, millis).to_rfc3339(), "type": "response_item",
            "payload": {"type": "message", "role": "assistant", "phase": phase}})
    }

    fn complete(id: &str, millis: i64) -> Value {
        json!({"type": "event_msg",
            "payload": {"type": "task_complete", "turn_id": id, "duration_ms": millis}})
    }

    fn capture(items: &[Value], target: Option<&str>, has_response: bool) -> TurnDuration {
        let content = items
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        // A truncated last line must not prevent capture of earlier records.
        codex_duration(
            &(content + "\n{\"type\":"),
            target,
            at(100, 0),
            has_response,
        )
    }

    #[test]
    fn captures_target_turn_including_waits_but_excluding_hook_upload() {
        let items = [
            start("old", 1),
            response(2, 0, "final_answer"),
            complete("old", 2000),
            start("current", 10),
            response(12, 0, "commentary"),
            response(22, 345, "final_answer"),
            complete("current", 15000),
            start("next", 50),
            response(60, 0, "final_answer"),
        ];
        let timing = capture(&items, Some("current"), true);
        assert_eq!(timing.seconds, Some(12.345));
        assert!(!timing.is_estimate);
        assert_eq!(capture(&items, None, true).seconds, Some(10.0));
    }

    #[test]
    fn stop_before_task_complete_uses_final_answer_timestamp() {
        let timing = capture(
            &[start("turn", 10), response(20, 125, "final_answer")],
            Some("turn"),
            true,
        );
        assert_eq!(timing.seconds, Some(10.125));
        assert!(!timing.is_estimate);
    }

    #[test]
    fn missing_final_timestamp_uses_stop_receipt_as_marked_estimate() {
        let items = [start("turn", 10), response(20, 0, "commentary")];
        let timing = capture(&items, Some("turn"), true);
        assert_eq!(timing.seconds, Some(90.0));
        assert!(timing.is_estimate);
        assert_eq!(capture(&items, Some("turn"), false).seconds, None);
    }

    #[test]
    fn completed_transcript_can_supply_native_duration() {
        let timing = capture(
            &[start("turn", 10), complete("turn", 12345)],
            Some("turn"),
            true,
        );
        assert_eq!(timing.seconds, Some(12.345));
        assert_eq!(timing.source, "codex_task_complete_duration");
    }

    #[test]
    fn unmatched_or_unfinished_old_turn_does_not_borrow_later_timing() {
        let items = [
            start("old", 10),
            start("new", 30),
            response(40, 0, "final_answer"),
        ];
        assert_eq!(capture(&items, Some("old"), true).seconds, None);
        assert_eq!(capture(&items, Some("missing"), true).seconds, None);
        assert_eq!(capture(&[], None, true).seconds, None);
        assert_eq!(
            extract_codex_duration(None, None, at(100, 0), true).seconds,
            None
        );
    }

    #[test]
    fn latest_turn_does_not_reuse_previous_final_answer() {
        let items = [
            start("old", 10),
            response(20, 0, "final_answer"),
            complete("old", 10000),
            start("new", 30),
        ];
        assert_eq!(capture(&items, None, false).seconds, None);
        assert_eq!(capture(&items, None, true).seconds, Some(70.0));
    }

    #[test]
    fn invalid_or_reversed_timestamps_are_unknown_and_zero_is_valid() {
        let mut bad_start = start("turn", 10);
        bad_start["timestamp"] = json!("invalid");
        assert_eq!(
            capture(
                &[bad_start, response(20, 0, "final_answer")],
                Some("turn"),
                true
            )
            .seconds,
            None
        );
        assert_eq!(
            capture(
                &[start("turn", 20), response(10, 0, "final_answer")],
                None,
                true
            )
            .seconds,
            None
        );
        assert_eq!(
            TurnDuration::between(Some(at(10, 0)), Some(at(10, 0)), "test", false).seconds,
            Some(0.0)
        );
    }
}
