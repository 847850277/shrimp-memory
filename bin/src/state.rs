use std::{fs, path::Path};

use anyhow::{Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    models::{AntigravityHookPayload, HookPayload, RecordState, SessionRecordState},
    runtime::{
        antigravity_state_path, append_antigravity_log, append_log, normalize_workspace_path,
        now_epoch_ms, state_path,
    },
};

pub(crate) fn session_key(payload: &HookPayload) -> String {
    payload
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            payload
                .transcript_path
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            payload
                .cwd
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "unknown".to_string())
}

pub(crate) fn antigravity_session_key(payload: &AntigravityHookPayload) -> String {
    payload
        .conversation_id()
        .map(str::to_string)
        .or_else(|| payload.transcript_path().map(str::to_string))
        .or_else(|| {
            payload
                .workspace_paths()
                .iter()
                .find_map(|path| normalize_workspace_path(path))
        })
        .unwrap_or_else(|| "unknown".to_string())
}

pub(crate) fn load_state() -> RecordState {
    load_state_at(&state_path())
}

pub(crate) fn load_antigravity_state() -> RecordState {
    load_state_at(&antigravity_state_path())
}

fn load_state_at(path: &Path) -> RecordState {
    fs::read_to_string(path)
        .ok()
        .and_then(|content| serde_json::from_str(&content).ok())
        .unwrap_or_default()
}

pub(crate) fn pair_hash(
    request_text: Option<&str>,
    response_text: Option<&str>,
    tool_calls: &[Value],
) -> Option<String> {
    let request = request_text.unwrap_or_default().trim();
    let response = response_text.unwrap_or_default().trim();
    let has_tool_calls = !tool_calls.is_empty();
    if request.is_empty() && response.is_empty() && !has_tool_calls {
        return None;
    }

    let mut hasher = Sha256::new();
    hasher.update(request.as_bytes());
    hasher.update(b"\n\0\n");
    hasher.update(response.as_bytes());
    hasher.update(b"\n\0\n");
    hasher.update(
        serde_json::to_string(tool_calls)
            .unwrap_or_else(|_| "[]".to_string())
            .as_bytes(),
    );
    Some(format!("{:x}", hasher.finalize()))
}

pub(crate) fn deterministic_prompt_run_id(
    source: &str,
    session_id: &str,
    turn_key: Option<&str>,
    pair_hash: Option<&str>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"shrimp-memory-prompt-run-v1\0");
    hasher.update(source.trim().as_bytes());
    hasher.update(b"\0");
    hasher.update(session_id.trim().as_bytes());
    hasher.update(b"\0");
    hasher.update(turn_key.unwrap_or_default().trim().as_bytes());
    hasher.update(b"\0");
    hasher.update(pair_hash.unwrap_or_default().trim().as_bytes());

    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

pub(crate) fn is_recorded(
    state: &RecordState,
    session: &str,
    current_pair_hash: Option<&str>,
) -> bool {
    let Some(current_pair_hash) = current_pair_hash else {
        return false;
    };
    state
        .sessions
        .get(session)
        .map(|item| item.last_pair_hash == current_pair_hash)
        .unwrap_or(false)
}

pub(crate) fn mark_recorded(
    state: &mut RecordState,
    session: &str,
    current_pair_hash: Option<&str>,
    metadata: Value,
) {
    mark_recorded_at(
        &state_path(),
        append_log,
        state,
        session,
        current_pair_hash,
        metadata,
    );
}

pub(crate) fn mark_antigravity_recorded(
    state: &mut RecordState,
    session: &str,
    current_pair_hash: Option<&str>,
    metadata: Value,
) {
    mark_recorded_at(
        &antigravity_state_path(),
        append_antigravity_log,
        state,
        session,
        current_pair_hash,
        metadata,
    );
}

fn mark_recorded_at(
    path: &Path,
    log_fn: fn(&str),
    state: &mut RecordState,
    session: &str,
    current_pair_hash: Option<&str>,
    metadata: Value,
) {
    let Some(current_pair_hash) = current_pair_hash else {
        return;
    };
    state.sessions.insert(
        session.to_string(),
        SessionRecordState {
            last_pair_hash: current_pair_hash.to_string(),
            updated_at_epoch_ms: now_epoch_ms(),
            metadata,
        },
    );
    if let Err(error) = save_state_at(path, state) {
        log_fn(&format!(
            "save_state_failed session={session} error={error}"
        ));
    }
}

fn save_state_at(path: &Path, state: &RecordState) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create hook state directory: {}",
                parent.display()
            )
        })?;
    }
    let content =
        serde_json::to_string_pretty(state).context("failed to serialize hook record state")?;
    fs::write(path, content)
        .with_context(|| format!("failed to write hook state file: {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::deterministic_prompt_run_id;

    fn assert_rfc4122_v5_uuid(id: &str) {
        assert_eq!(id.len(), 36, "uuid should be 36 chars: {id}");
        let bytes = id.as_bytes();
        for (idx, b) in bytes.iter().enumerate() {
            if matches!(idx, 8 | 13 | 18 | 23) {
                assert_eq!(*b, b'-', "expected hyphen at index {idx} in {id}");
            } else {
                assert!(
                    matches!(*b, b'0'..=b'9' | b'a'..=b'f'),
                    "expected lowercase hex at index {idx} in {id}"
                );
            }
        }
        assert_eq!(bytes[14], b'5', "expected RFC 4122 version 5 in {id}");
        assert!(
            matches!(bytes[19], b'8' | b'9' | b'a' | b'b'),
            "expected RFC 4122 variant in {id}"
        );
    }

    #[test]
    fn deterministic_prompt_run_id_is_stable_and_valid_v5_uuid() {
        let id1 = deterministic_prompt_run_id("codex", "sess-1", Some("turn-1"), Some("hash-a"));
        let id2 = deterministic_prompt_run_id("codex", "sess-1", Some("turn-1"), Some("hash-a"));
        let id_trimmed =
            deterministic_prompt_run_id(" codex ", " sess-1 ", Some(" turn-1 "), Some(" hash-a "));

        assert_rfc4122_v5_uuid(&id1);
        assert_eq!(id1, id2);
        assert_eq!(id1, id_trimmed);
    }

    #[test]
    fn deterministic_prompt_run_id_changes_when_any_component_changes() {
        let base = deterministic_prompt_run_id("codex", "sess-1", Some("turn-1"), Some("hash-a"));
        let diff_source =
            deterministic_prompt_run_id("antigravity", "sess-1", Some("turn-1"), Some("hash-a"));
        let diff_session =
            deterministic_prompt_run_id("codex", "sess-2", Some("turn-1"), Some("hash-a"));
        let diff_turn =
            deterministic_prompt_run_id("codex", "sess-1", Some("turn-2"), Some("hash-a"));
        let diff_hash =
            deterministic_prompt_run_id("codex", "sess-1", Some("turn-1"), Some("hash-b"));
        let none_turn = deterministic_prompt_run_id("codex", "sess-1", None, Some("hash-a"));

        for other in [
            &diff_source,
            &diff_session,
            &diff_turn,
            &diff_hash,
            &none_turn,
        ] {
            assert_rfc4122_v5_uuid(other);
            assert_ne!(&base, other);
        }
    }
}
