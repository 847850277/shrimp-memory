use chrono::Utc;
use serde_json::json;

use crate::{
    antigravity_transcript::{
        clean_user_input, extract_antigravity_turn_detailed, resolve_antigravity_transcript_path,
        DetailedAntigravityTurn,
    },
    config::{
        max_request_chars, max_response_chars, max_summary_chars, mcp_url, record_subagents,
    },
    context::{resolve_prompt_memory_id_with_selector, PromptRunContextSelector},
    mcp::initialize_and_call_tool,
    models::AntigravityHookPayload,
    runtime::{
        append_antigravity_log, current_hostname, infer_antigravity_worktree_lineage,
        normalize_workspace_path, now_epoch_ms, parse_antigravity_payload, read_stdin,
        resolve_project_from_cwd, safe_print_antigravity_allow,
    },
    state::{
        antigravity_session_key, deterministic_prompt_run_id, is_recorded, load_antigravity_state,
        mark_antigravity_recorded, pair_hash,
    },
    transcript::{
        count_truncated_tool_call_previews, summarize_response_with_note, trim_text_with_stats,
        truncate_for_log,
    },
    turn_timing::TurnDuration,
};

pub(crate) async fn run() -> anyhow::Result<()> {
    let raw_input = read_stdin().unwrap_or_default();
    let stop_received_at = Utc::now();
    let payload = match parse_antigravity_payload(&raw_input) {
        Ok(payload) => payload,
        Err(error) => {
            append_antigravity_log(&format!("invalid_stop_payload error={error}"));
            return safe_print_antigravity_allow();
        }
    };

    let session_id = payload.conversation_id().unwrap_or_default().to_string();
    if session_id.is_empty() {
        append_antigravity_log("skip_record missing_session_id");
        return safe_print_antigravity_allow();
    }

    if let Some(parent_id) = payload.parent_conversation_id() {
        if !record_subagents() {
            append_antigravity_log(&format!(
                "skip_record subagent_conversation session_id={session_id} parent_conversation_id={parent_id}"
            ));
            return safe_print_antigravity_allow();
        }
    }

    // Antigravity fires intermediate Stop events with fullyIdle=false when the
    // foreground loop pauses to wait for a background command/task. Defer
    // recording until the conversation turn is actually idle (unless it
    // terminated explicitly due to error or user cancellation).
    if is_waiting_on_background_work(&payload) {
        append_antigravity_log(&format!(
            "skip_record not_fully_idle session_id={session_id} termination_reason={}",
            payload.termination_reason().unwrap_or_default()
        ));
        return safe_print_antigravity_allow();
    }

    let normalized_workspaces = payload
        .workspace_paths()
        .iter()
        .filter_map(|path| normalize_workspace_path(path))
        .collect::<Vec<_>>();
    let primary_cwd = normalized_workspaces.first().cloned();

    let transcript_path = resolve_antigravity_transcript_path(
        payload.transcript_path(),
        payload.artifact_directory_path(),
        Some(&session_id),
    );
    let turn_detail = extract_antigravity_turn_detailed(transcript_path.as_deref());
    let (raw_request_text, base_request_capture_status) =
        resolve_raw_request(&payload, &turn_detail);
    let turn_snapshot = turn_detail.snapshot;

    let Some(raw_request_text) = raw_request_text else {
        append_antigravity_log(&format!(
            "skip_record missing_request session_id={session_id} cwd={} transcript_path={} request_capture_status={base_request_capture_status} tool_call_capture_status={}",
            primary_cwd.as_deref().unwrap_or_default(),
            transcript_path.as_deref().unwrap_or_default(),
            turn_snapshot.tool_call_snapshot.tool_call_capture_status,
        ));
        return safe_print_antigravity_allow();
    };

    let request_trimmed = trim_text_with_stats(
        Some(&raw_request_text),
        max_request_chars(),
        "\n\n[truncated by antigravity stop hook]",
    );
    let request_original_chars = request_trimmed
        .as_ref()
        .map(|item| item.original_chars)
        .unwrap_or(0);
    let request_stored_chars = request_trimmed
        .as_ref()
        .map(|item| item.stored_chars)
        .unwrap_or(0);
    let request_truncated = request_trimmed
        .as_ref()
        .map(|item| item.truncated)
        .unwrap_or(false);
    let request_capture_status =
        resolve_request_capture_status(base_request_capture_status, request_truncated);
    let request_text = request_trimmed.map(|item| item.text);

    let raw_response_text = payload
        .final_model_output()
        .map(str::to_string)
        .or(turn_snapshot.latest_response_text);
    let response_trimmed = trim_text_with_stats(
        raw_response_text.as_deref(),
        max_response_chars(),
        "\n\n[truncated by antigravity stop hook]",
    );
    let response_original_chars = response_trimmed
        .as_ref()
        .map(|item| item.original_chars)
        .unwrap_or(0);
    let response_stored_chars = response_trimmed
        .as_ref()
        .map(|item| item.stored_chars)
        .unwrap_or(0);
    let response_truncated = response_trimmed
        .as_ref()
        .map(|item| item.truncated)
        .unwrap_or(false);
    let response_text = response_trimmed.map(|item| item.text);

    let response_summary = summarize_response_with_note(
        response_text.as_deref(),
        &turn_snapshot.tool_call_snapshot.tool_calls,
        max_summary_chars(),
        "\n\n[truncated summary by antigravity stop hook]",
    );

    let session_key = antigravity_session_key(&payload);
    let current_pair_hash = pair_hash(
        request_text.as_deref(),
        response_text.as_deref(),
        &turn_snapshot.tool_call_snapshot.tool_calls,
    );

    let mut state = load_antigravity_state();
    if is_recorded(&state, &session_key, current_pair_hash.as_deref()) {
        append_antigravity_log(&format!(
            "skip_duplicate session_id={session_id} cwd={} request_capture_status={request_capture_status} tool_call_capture_status={} tool_call_count={}",
            primary_cwd.as_deref().unwrap_or_default(),
            turn_snapshot.tool_call_snapshot.tool_call_capture_status,
            turn_snapshot.tool_call_snapshot.tool_call_count,
        ));
        return safe_print_antigravity_allow();
    }

    let prompt_memory_resolution = resolve_prompt_memory_id_with_selector(
        payload.prompt_memory_id(),
        &PromptRunContextSelector {
            session_id: Some(session_id.clone()),
            transcript_path: transcript_path.clone(),
            cwd: primary_cwd.clone(),
        },
    );
    let outcome = resolve_outcome(&payload, response_text.is_some());
    // Antigravity's created_at is the start of a step, not the end of
    // response streaming. Stop receipt is the closest available end signal.
    let duration = if response_text.is_some() && outcome == "success" {
        TurnDuration::between(
            turn_snapshot.request_started_at,
            Some(stop_received_at),
            "antigravity_user_input_to_stop_hook",
            true,
        )
    } else {
        TurnDuration::default()
    };

    let project_resolution = resolve_project_from_cwd(primary_cwd.as_deref());
    let inferred_lineage = primary_cwd
        .as_deref()
        .and_then(infer_antigravity_worktree_lineage);
    let resolved_agent_name = payload
        .agent_name()
        .map(str::to_string)
        .or_else(|| inferred_lineage.as_ref().map(|item| item.agent_name.clone()));
    let resolved_root_conversation_id = payload
        .root_conversation_id()
        .map(str::to_string)
        .or_else(|| {
            inferred_lineage
                .as_ref()
                .map(|item| item.root_conversation_id.clone())
        });
    let resolved_caller_context = payload
        .caller_context()
        .map(str::to_string)
        .or_else(|| {
            inferred_lineage
                .as_ref()
                .map(|item| item.caller_context.to_string())
        });
    let lineage_source = if payload.parent_conversation_id().is_some()
        || payload.root_conversation_id().is_some()
        || payload.agent_name().is_some()
        || payload.caller_context().is_some()
    {
        "payload"
    } else if inferred_lineage.is_some() {
        "worktree_path_inferred"
    } else {
        "none"
    };

    let turn_key = antigravity_turn_key(&payload);
    let prompt_run_id = deterministic_prompt_run_id(
        "antigravity",
        &session_id,
        turn_key.as_deref(),
        current_pair_hash.as_deref(),
    );
    let tool_call_saved_count = turn_snapshot.tool_call_snapshot.tool_calls.len();
    let tool_call_preview_truncated_count =
        count_truncated_tool_call_previews(&turn_snapshot.tool_call_snapshot.tool_calls);

    let mut metadata = serde_json::Map::new();
    metadata.insert("tool".to_string(), json!("antigravity"));
    metadata.insert("hook_event".to_string(), json!("Stop"));
    metadata.insert("duration_source".to_string(), json!(duration.source));
    metadata.insert(
        "duration_is_estimate".to_string(),
        json!(duration.is_estimate),
    );
    metadata.insert("cwd".to_string(), json!(primary_cwd));
    metadata.insert("workspace_paths".to_string(), json!(normalized_workspaces));
    metadata.insert(
        "project_resolution_source".to_string(),
        json!(project_resolution.source),
    );
    metadata.insert(
        "worktree_dir".to_string(),
        json!(project_resolution.worktree_dir),
    );
    metadata.insert(
        "git_repo_root".to_string(),
        json!(project_resolution.git_repo_root),
    );
    metadata.insert("transcript_path".to_string(), json!(transcript_path));
    metadata.insert(
        "artifact_directory_path".to_string(),
        json!(payload.artifact_directory_path()),
    );
    metadata.insert("model".to_string(), json!(payload.model_name()));
    metadata.insert("execution_id".to_string(), json!(payload.execution_id()));
    metadata.insert("execution_num".to_string(), json!(payload.execution_num()));
    metadata.insert(
        "termination_reason".to_string(),
        json!(payload.termination_reason()),
    );
    metadata.insert("error".to_string(), json!(payload.error()));
    metadata.insert("fully_idle".to_string(), json!(payload.fully_idle()));
    metadata.insert("agent_name".to_string(), json!(resolved_agent_name));
    metadata.insert(
        "parent_conversation_id".to_string(),
        json!(payload.parent_conversation_id()),
    );
    metadata.insert(
        "root_conversation_id".to_string(),
        json!(resolved_root_conversation_id),
    );
    metadata.insert("caller_context".to_string(), json!(resolved_caller_context));
    metadata.insert("lineage_source".to_string(), json!(lineage_source));
    metadata.insert(
        "is_battle_mode".to_string(),
        json!(payload.is_battle_mode()),
    );
    metadata.insert("hostname".to_string(), json!(current_hostname()));
    metadata.insert("captured_at_epoch_ms".to_string(), json!(now_epoch_ms()));
    metadata.insert(
        "capture_mode".to_string(),
        json!("antigravity_stop_hook_single"),
    );
    metadata.insert(
        "collector_version".to_string(),
        json!(env!("CARGO_PKG_VERSION")),
    );
    metadata.insert(
        "prompt_memory_id_source".to_string(),
        json!(prompt_memory_resolution.source),
    );
    metadata.insert(
        "request_capture_status".to_string(),
        json!(request_capture_status),
    );
    metadata.insert(
        "request_original_chars".to_string(),
        json!(request_original_chars),
    );
    metadata.insert(
        "request_stored_chars".to_string(),
        json!(request_stored_chars),
    );
    metadata.insert("request_truncated".to_string(), json!(request_truncated));
    metadata.insert(
        "response_original_chars".to_string(),
        json!(response_original_chars),
    );
    metadata.insert(
        "response_stored_chars".to_string(),
        json!(response_stored_chars),
    );
    metadata.insert("response_truncated".to_string(), json!(response_truncated));
    metadata.insert(
        "tool_call_capture_status".to_string(),
        json!(turn_snapshot.tool_call_snapshot.tool_call_capture_status),
    );
    metadata.insert(
        "tool_call_count".to_string(),
        json!(turn_snapshot.tool_call_snapshot.tool_call_count),
    );
    metadata.insert(
        "tool_call_saved_count".to_string(),
        json!(tool_call_saved_count),
    );
    metadata.insert(
        "tool_call_preview_truncated_count".to_string(),
        json!(tool_call_preview_truncated_count),
    );
    metadata.insert(
        "tool_calls".to_string(),
        json!(turn_snapshot.tool_call_snapshot.tool_calls),
    );

    let prompt_run_arguments = json!({
        "id": prompt_run_id,
        "prompt_memory_id": prompt_memory_resolution.prompt_memory_id,
        "source": "antigravity",
        "session_id": session_id,
        "project": project_resolution.project,
        "request_text": request_text,
        "response_text": response_text,
        "response_summary": response_summary,
        "feedback": "auto_recorded_by_antigravity_stop_hook",
        "outcome": outcome,
        "duration_seconds": duration.seconds,
        "metadata": serde_json::Value::Object(metadata),
    });

    match record_prompt_run(&prompt_run_arguments).await {
        Ok(response) => {
            mark_antigravity_recorded(
                &mut state,
                &session_key,
                current_pair_hash.as_deref(),
                json!({
                    "recorded_by": "AntigravityStop",
                    "session_id": session_id,
                    "transcript_path": transcript_path,
                }),
            );
            let preview = truncate_for_log(&response.to_string(), 500);
            append_antigravity_log(&format!(
                "recorded_prompt_run session_id={} cwd={} request_capture_status={} tool_call_capture_status={} tool_call_count={} response={}",
                session_id,
                primary_cwd.as_deref().unwrap_or_default(),
                request_capture_status,
                turn_snapshot.tool_call_snapshot.tool_call_capture_status,
                turn_snapshot.tool_call_snapshot.tool_call_count,
                preview.replace('\n', " ")
            ));
        }
        Err(error) => {
            append_antigravity_log(&format!(
                "request_error session_id={session_id} error={error:#}"
            ));
        }
    }

    safe_print_antigravity_allow()
}

fn resolve_raw_request(
    payload: &AntigravityHookPayload,
    turn_detail: &DetailedAntigravityTurn,
) -> (Option<String>, &'static str) {
    if let Some(from_payload) = clean_user_input(payload.last_user_input()) {
        (Some(from_payload), "captured_from_payload")
    } else if let Some(from_transcript) = turn_detail.snapshot.latest_user_message.clone() {
        if turn_detail.request_from_delegation {
            (Some(from_transcript), "captured_from_delegation")
        } else {
            (Some(from_transcript), "captured_from_transcript")
        }
    } else {
        (None, "missing")
    }
}

fn resolve_request_capture_status(base_status: &'static str, truncated: bool) -> &'static str {
    if !truncated {
        return base_status;
    }
    match base_status {
        "captured_from_payload" => "captured_from_payload_truncated",
        "captured_from_transcript" => "captured_from_transcript_truncated",
        "captured_from_delegation" => "captured_from_delegation_truncated",
        other => other,
    }
}

fn antigravity_turn_key(payload: &AntigravityHookPayload) -> Option<String> {
    payload
        .execution_id()
        .map(str::to_string)
        .or_else(|| payload.execution_num().map(|num| format!("exec-{num}")))
}

fn is_waiting_on_background_work(payload: &AntigravityHookPayload) -> bool {
    payload.fully_idle() == Some(false)
        && !matches!(
            payload.termination_reason(),
            Some("ERROR" | "USER_CANCELED")
        )
}

fn resolve_outcome(payload: &AntigravityHookPayload, has_response: bool) -> &'static str {
    if payload.error().is_some() || payload.termination_reason() == Some("ERROR") {
        return "failed";
    }
    if matches!(
        payload.termination_reason(),
        Some("USER_CANCELED" | "MAX_INVOCATIONS" | "MAX_FORCED_INVOCATIONS" | "MAX_TOKEN_BUDGET_EXCEEDED")
    ) {
        return "partial";
    }
    if has_response {
        "success"
    } else {
        "partial"
    }
}

async fn record_prompt_run(arguments: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
    initialize_and_call_tool(&mcp_url(), "memory_record_prompt_run", arguments).await
}

#[cfg(test)]
mod tests {
    use crate::{
        antigravity_transcript::DetailedAntigravityTurn,
        models::{AntigravityTurnSnapshot, ToolCallSnapshot},
        runtime::parse_antigravity_payload,
        state::deterministic_prompt_run_id,
        transcript::trim_text_with_stats,
    };

    use super::{
        antigravity_turn_key, is_waiting_on_background_work, resolve_outcome, resolve_raw_request,
        resolve_request_capture_status,
    };

    #[test]
    fn parses_flat_camel_case_payload_and_resolves_outcome() {
        let payload = parse_antigravity_payload(
            r#"{
                "conversationId": "22222222-2222-4222-8222-222222222222",
                "workspacePaths": ["/home/demo/projects/demo-http-client"],
                "transcriptPath": "/tmp/transcript.jsonl",
                "modelName": "auto",
                "lastUserInput": "检查 hook",
                "executionNum": 1,
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true
            }"#,
        )
        .unwrap();

        assert_eq!(
            payload.conversation_id(),
            Some("22222222-2222-4222-8222-222222222222")
        );
        assert_eq!(payload.termination_reason(), Some("NO_TOOL_CALL"));
        assert!(!is_waiting_on_background_work(&payload));
        assert_eq!(resolve_outcome(&payload, true), "success");
        assert_eq!(resolve_outcome(&payload, false), "partial");
    }

    #[test]
    fn skips_mid_turn_stop_when_not_fully_idle() {
        let mid_turn = parse_antigravity_payload(
            r#"{
                "conversationId": "conv-bg",
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": false
            }"#,
        )
        .unwrap();
        assert!(is_waiting_on_background_work(&mid_turn));

        let canceled = parse_antigravity_payload(
            r#"{
                "conversationId": "conv-bg",
                "terminationReason": "USER_CANCELED",
                "fullyIdle": false
            }"#,
        )
        .unwrap();
        assert!(!is_waiting_on_background_work(&canceled));
    }

    #[test]
    fn parses_nested_protojson_payload_and_detects_failed_outcome() {
        let payload = parse_antigravity_payload(
            r#"{
                "common": {
                    "conversationId": "conv-2",
                    "workspacePaths": ["file:///tmp/demo"]
                },
                "stopHookArgs": {
                    "executionNum": 2,
                    "terminationReason": "ERROR",
                    "error": "model stream failed"
                }
            }"#,
        )
        .unwrap();

        assert_eq!(payload.conversation_id(), Some("conv-2"));
        assert_eq!(payload.execution_num(), Some(2));
        assert_eq!(resolve_outcome(&payload, true), "failed");
    }

    #[test]
    fn trim_text_with_stats_tracks_counts_and_unlimited_zero() {
        let note = "\n\n[truncated by antigravity stop hook]";
        let full = trim_text_with_stats(Some("  你好世界  "), 10, note).unwrap();
        assert_eq!(full.text, "你好世界");
        assert_eq!(full.original_chars, 4);
        assert_eq!(full.stored_chars, 4);
        assert!(!full.truncated);

        let truncated = trim_text_with_stats(Some("你好世界测试"), 4, note).unwrap();
        assert_eq!(truncated.text, format!("你好世界{note}"));
        assert_eq!(truncated.original_chars, 6);
        assert_eq!(truncated.stored_chars, 4 + note.chars().count());
        assert!(truncated.truncated);

        let unlimited = trim_text_with_stats(Some("你好世界测试"), 0, note).unwrap();
        assert_eq!(unlimited.text, "你好世界测试");
        assert_eq!(unlimited.original_chars, 6);
        assert_eq!(unlimited.stored_chars, 6);
        assert!(!unlimited.truncated);

        assert!(trim_text_with_stats(Some("   "), 10, note).is_none());
        assert!(trim_text_with_stats(None, 10, note).is_none());
    }

    #[test]
    fn resolves_request_capture_status_including_delegation_and_truncation_suffixes() {
        let empty_tool_snapshot = ToolCallSnapshot {
            tool_calls: Vec::new(),
            tool_call_count: 0,
            tool_call_capture_status: "no_tool_calls",
        };
        let delegation_turn = DetailedAntigravityTurn {
            snapshot: AntigravityTurnSnapshot {
                request_started_at: None,
                latest_user_message: Some("委派任务内容".to_string()),
                latest_response_text: None,
                tool_call_snapshot: empty_tool_snapshot.clone(),
            },
            request_from_delegation: true,
        };
        let transcript_turn = DetailedAntigravityTurn {
            snapshot: AntigravityTurnSnapshot {
                request_started_at: None,
                latest_user_message: Some("普通 transcript 请求".to_string()),
                latest_response_text: None,
                tool_call_snapshot: empty_tool_snapshot.clone(),
            },
            request_from_delegation: false,
        };
        let missing_turn = DetailedAntigravityTurn {
            snapshot: AntigravityTurnSnapshot {
                request_started_at: None,
                latest_user_message: None,
                latest_response_text: None,
                tool_call_snapshot: empty_tool_snapshot,
            },
            request_from_delegation: false,
        };

        let payload_with_input = parse_antigravity_payload(
            r#"{ "conversationId": "c1", "lastUserInput": "来自 payload" }"#,
        )
        .unwrap();
        let payload_without_input =
            parse_antigravity_payload(r#"{ "conversationId": "c1" }"#).unwrap();

        let (req, status) = resolve_raw_request(&payload_with_input, &delegation_turn);
        assert_eq!(req.as_deref(), Some("来自 payload"));
        assert_eq!(status, "captured_from_payload");
        assert_eq!(
            resolve_request_capture_status(status, false),
            "captured_from_payload"
        );
        assert_eq!(
            resolve_request_capture_status(status, true),
            "captured_from_payload_truncated"
        );

        let (req, status) = resolve_raw_request(&payload_without_input, &transcript_turn);
        assert_eq!(req.as_deref(), Some("普通 transcript 请求"));
        assert_eq!(status, "captured_from_transcript");
        assert_eq!(
            resolve_request_capture_status(status, false),
            "captured_from_transcript"
        );
        assert_eq!(
            resolve_request_capture_status(status, true),
            "captured_from_transcript_truncated"
        );

        let (req, status) = resolve_raw_request(&payload_without_input, &delegation_turn);
        assert_eq!(req.as_deref(), Some("委派任务内容"));
        assert_eq!(status, "captured_from_delegation");
        assert_eq!(
            resolve_request_capture_status(status, false),
            "captured_from_delegation"
        );
        assert_eq!(
            resolve_request_capture_status(status, true),
            "captured_from_delegation_truncated"
        );

        let (req, status) = resolve_raw_request(&payload_without_input, &missing_turn);
        assert!(req.is_none());
        assert_eq!(status, "missing");
    }

    #[test]
    fn deterministic_prompt_run_id_is_stable_and_valid_rfc4122_uuid_v5() {
        let id1 = deterministic_prompt_run_id(
            "antigravity",
            "conv-123",
            Some("exec-1"),
            Some("pair-hash-abc"),
        );
        let id2 = deterministic_prompt_run_id(
            "antigravity",
            "conv-123",
            Some("exec-1"),
            Some("pair-hash-abc"),
        );
        assert_eq!(id1, id2);
        assert_eq!(id1.len(), 36);

        let bytes = id1.as_bytes();
        for pos in [8, 13, 18, 23] {
            assert_eq!(bytes[pos], b'-', "expected hyphen at index {pos} in {id1}");
        }
        for (idx, ch) in id1.chars().enumerate() {
            if matches!(idx, 8 | 13 | 18 | 23) {
                continue;
            }
            assert!(
                ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase(),
                "expected lowercase hex at index {idx} in {id1}"
            );
        }
        assert_eq!(bytes[14], b'5', "expected RFC 4122 version 5 in {id1}");
        assert!(
            matches!(bytes[19], b'8' | b'9' | b'a' | b'b'),
            "expected RFC 4122 variant in {id1}"
        );

        let different_session = deterministic_prompt_run_id(
            "antigravity",
            "conv-456",
            Some("exec-1"),
            Some("pair-hash-abc"),
        );
        let different_turn = deterministic_prompt_run_id(
            "antigravity",
            "conv-123",
            Some("exec-2"),
            Some("pair-hash-abc"),
        );
        let different_pair = deterministic_prompt_run_id(
            "antigravity",
            "conv-123",
            Some("exec-1"),
            Some("pair-hash-def"),
        );
        assert_ne!(id1, different_session);
        assert_ne!(id1, different_turn);
        assert_ne!(id1, different_pair);

        let with_exec_id = parse_antigravity_payload(
            r#"{ "conversationId": "c1", "executionId": "ex-99", "executionNum": 3 }"#,
        )
        .unwrap();
        assert_eq!(antigravity_turn_key(&with_exec_id).as_deref(), Some("ex-99"));

        let with_exec_num =
            parse_antigravity_payload(r#"{ "conversationId": "c1", "executionNum": 3 }"#).unwrap();
        assert_eq!(
            antigravity_turn_key(&with_exec_num).as_deref(),
            Some("exec-3")
        );

        let without_exec = parse_antigravity_payload(r#"{ "conversationId": "c1" }"#).unwrap();
        assert_eq!(antigravity_turn_key(&without_exec), None);
    }
}
