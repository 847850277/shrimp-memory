use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};

use crate::{
    config::{max_request_chars, max_response_chars, max_summary_chars, mcp_url},
    context::resolve_prompt_memory_id,
    mcp::initialize_and_call_tool,
    models::HookPayload,
    runtime::{
        append_log, current_hostname, now_epoch_ms, parse_payload, read_stdin,
        resolve_orchestration_lineage, resolve_project_from_cwd, safe_print_continue,
        OrchestrationLineage, ProjectResolution,
    },
    state::{
        deterministic_prompt_run_id, is_recorded, load_state, mark_recorded, pair_hash,
        session_key,
    },
    transcript::{
        count_truncated_tool_call_previews, extract_codex_model, extract_tool_calls,
        extract_turn_user_message, resolve_transcript_path, summarize_response,
        trim_text_with_stats, truncate_for_log, was_codex_turn_aborted,
    },
    turn_timing::extract_codex_duration,
};

struct PreparedCodexPromptRun {
    session_id: String,
    cwd: Option<String>,
    transcript_path: Option<String>,
    session_key: String,
    current_pair_hash: Option<String>,
    request_capture_status: &'static str,
    tool_call_capture_status: &'static str,
    tool_call_count: usize,
    arguments: Value,
}

enum PrepareOutcome {
    MissingSessionId,
    MissingRequest {
        session_id: String,
        cwd: Option<String>,
        transcript_path: Option<String>,
        tool_call_capture_status: &'static str,
    },
    Ready(PreparedCodexPromptRun),
}

pub(crate) async fn run() -> anyhow::Result<()> {
    let raw_input = read_stdin().unwrap_or_default();
    let stop_received_at = Utc::now();
    let payload = match parse_payload(&raw_input) {
        Ok(payload) => payload,
        Err(error) => {
            append_log(&format!("invalid_stop_payload error={error}"));
            return safe_print_continue();
        }
    };

    let prepared = match prepare_codex_prompt_run(
        &payload,
        stop_received_at,
        max_request_chars(),
        max_response_chars(),
        max_summary_chars(),
    ) {
        PrepareOutcome::MissingSessionId => {
            append_log("skip_record missing_session_id");
            return safe_print_continue();
        }
        PrepareOutcome::MissingRequest {
            session_id,
            cwd,
            transcript_path,
            tool_call_capture_status,
        } => {
            append_log(&format!(
                "skip_record missing_request session_id={session_id} cwd={} transcript_path={} request_capture_status=missing tool_call_capture_status={tool_call_capture_status}",
                cwd.as_deref().unwrap_or_default(),
                transcript_path.as_deref().unwrap_or_default(),
            ));
            return safe_print_continue();
        }
        PrepareOutcome::Ready(prepared) => prepared,
    };

    let mut state = load_state();
    if is_recorded(
        &state,
        &prepared.session_key,
        prepared.current_pair_hash.as_deref(),
    ) {
        append_log(&format!(
            "skip_duplicate session_id={} cwd={} request_capture_status={} tool_call_capture_status={} tool_call_count={}",
            prepared.session_id,
            prepared.cwd.as_deref().unwrap_or_default(),
            prepared.request_capture_status,
            prepared.tool_call_capture_status,
            prepared.tool_call_count,
        ));
        return safe_print_continue();
    }

    match record_prompt_run(&prepared.arguments).await {
        Ok(response) => {
            mark_recorded(
                &mut state,
                &prepared.session_key,
                prepared.current_pair_hash.as_deref(),
                json!({
                    "recorded_by": "Stop",
                    "session_id": prepared.session_id,
                    "transcript_path": prepared.transcript_path,
                }),
            );
            let preview = truncate_for_log(&response.to_string(), 500);
            append_log(&format!(
                "recorded_prompt_run session_id={} cwd={} request_capture_status={} tool_call_capture_status={} tool_call_count={} response={}",
                payload.session_id.unwrap_or_default(),
                payload.cwd.unwrap_or_default(),
                prepared.request_capture_status,
                prepared.tool_call_capture_status,
                prepared.tool_call_count,
                preview.replace('\n', " ")
            ));
        }
        Err(error) => {
            append_log(&format!(
                "request_error session_id={} error={error:#}",
                payload.session_id.unwrap_or_default()
            ));
        }
    }

    safe_print_continue()
}

fn prepare_codex_prompt_run(
    payload: &HookPayload,
    stop_received_at: DateTime<Utc>,
    request_char_limit: usize,
    response_char_limit: usize,
    summary_char_limit: usize,
) -> PrepareOutcome {
    let cwd = payload.cwd.as_deref();
    let project_resolution = resolve_project_from_cwd(cwd);
    let lineage = resolve_orchestration_lineage(payload, cwd);
    prepare_codex_prompt_run_with(
        payload,
        stop_received_at,
        request_char_limit,
        response_char_limit,
        summary_char_limit,
        project_resolution,
        lineage,
    )
}

fn prepare_codex_prompt_run_with(
    payload: &HookPayload,
    stop_received_at: DateTime<Utc>,
    request_char_limit: usize,
    response_char_limit: usize,
    summary_char_limit: usize,
    project_resolution: ProjectResolution,
    lineage: OrchestrationLineage,
) -> PrepareOutcome {
    let session_id = payload
        .session_id
        .clone()
        .unwrap_or_default()
        .trim()
        .to_string();
    let cwd = payload.cwd.clone();
    let turn_id = payload.turn_id.clone();
    let transcript_path =
        resolve_transcript_path(payload.transcript_path.as_deref(), Some(&session_id));

    let turn_user_message =
        extract_turn_user_message(transcript_path.as_deref(), turn_id.as_deref());
    let tool_call_snapshot = extract_tool_calls(transcript_path.as_deref(), turn_id.as_deref());
    let trimmed_response = trim_text_with_stats(
        payload.last_assistant_message.as_deref(),
        response_char_limit,
        "\n\n[truncated by codex stop hook]",
    );
    let response_text = trimmed_response.as_ref().map(|item| item.text.clone());
    let response_original_chars = trimmed_response
        .as_ref()
        .map(|item| item.original_chars)
        .unwrap_or(0);
    let response_stored_chars = trimmed_response
        .as_ref()
        .map(|item| item.stored_chars)
        .unwrap_or(0);
    let response_truncated = trimmed_response
        .as_ref()
        .map(|item| item.truncated)
        .unwrap_or(false);

    let duration = extract_codex_duration(
        transcript_path.as_deref(),
        turn_id.as_deref(),
        stop_received_at,
        response_text.is_some(),
    );

    if session_id.is_empty() {
        return PrepareOutcome::MissingSessionId;
    }

    // Codex also fires Stop for ephemeral app requests (for example, composer
    // suggestions). Without a captured user request, the response alone is not
    // evidence of a real user interaction and must not enter project memory.
    let Some(turn_user_message) = turn_user_message else {
        return PrepareOutcome::MissingRequest {
            session_id,
            cwd,
            transcript_path,
            tool_call_capture_status: tool_call_snapshot.tool_call_capture_status,
        };
    };

    let Some(trimmed_request) = trim_text_with_stats(
        Some(&turn_user_message.text),
        request_char_limit,
        "\n\n[truncated by codex stop hook]",
    ) else {
        return PrepareOutcome::MissingRequest {
            session_id,
            cwd,
            transcript_path,
            tool_call_capture_status: tool_call_snapshot.tool_call_capture_status,
        };
    };

    let request_capture_status = if trimmed_request.truncated {
        "captured_truncated"
    } else {
        "captured"
    };
    let response_summary = summarize_response(
        response_text.as_deref(),
        &tool_call_snapshot.tool_calls,
        summary_char_limit,
    );

    let session_key = session_key(payload);
    let current_pair_hash = pair_hash(
        Some(trimmed_request.text.as_str()),
        response_text.as_deref(),
        &tool_call_snapshot.tool_calls,
    );
    let prompt_run_id = deterministic_prompt_run_id(
        "codex",
        &session_id,
        turn_id.as_deref(),
        current_pair_hash.as_deref(),
    );

    let prompt_memory_resolution = resolve_prompt_memory_id(payload);
    let resolved_model = payload
        .model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| extract_codex_model(transcript_path.as_deref(), turn_id.as_deref()));
    let turn_aborted = was_codex_turn_aborted(transcript_path.as_deref(), turn_id.as_deref());
    let outcome = if turn_aborted || response_text.is_none() {
        "partial"
    } else {
        "success"
    };
    let tool_call_saved_count = tool_call_snapshot.tool_calls.len();
    let tool_call_preview_truncated_count =
        count_truncated_tool_call_previews(&tool_call_snapshot.tool_calls);

    let mut metadata = Map::new();
    metadata.insert("tool".to_string(), json!("codex"));
    metadata.insert(
        "hook_event".to_string(),
        json!(payload.hook_event_name.clone().or(payload.hook_event.clone())),
    );
    metadata.insert("cwd".to_string(), json!(cwd));
    metadata.insert("transcript_path".to_string(), json!(transcript_path));
    metadata.insert("model".to_string(), json!(resolved_model));
    metadata.insert("turn_id".to_string(), json!(turn_id));
    metadata.insert("turn_aborted".to_string(), json!(turn_aborted));
    metadata.insert("stop_hook_active".to_string(), json!(payload.stop_hook_active));
    metadata.insert("hostname".to_string(), json!(current_hostname()));
    metadata.insert("captured_at_epoch_ms".to_string(), json!(now_epoch_ms()));
    metadata.insert("capture_mode".to_string(), json!("codex_stop_hook_single"));
    metadata.insert("collector_version".to_string(), json!(env!("CARGO_PKG_VERSION")));
    metadata.insert("duration_source".to_string(), json!(duration.source));
    metadata.insert("duration_is_estimate".to_string(), json!(duration.is_estimate));
    metadata.insert(
        "prompt_memory_id_source".to_string(),
        json!(prompt_memory_resolution.source),
    );
    metadata.insert(
        "project_resolution_source".to_string(),
        json!(project_resolution.source),
    );
    metadata.insert("worktree_dir".to_string(), json!(project_resolution.worktree_dir));
    metadata.insert("git_repo_root".to_string(), json!(project_resolution.git_repo_root));
    metadata.insert(
        "root_conversation_id".to_string(),
        json!(lineage.root_conversation_id),
    );
    metadata.insert(
        "parent_conversation_id".to_string(),
        json!(lineage.parent_conversation_id),
    );
    metadata.insert("agent_name".to_string(), json!(lineage.agent_name));
    metadata.insert("caller_context".to_string(), json!(lineage.caller_context));
    metadata.insert("codex_mcp_job_id".to_string(), json!(lineage.codex_mcp_job_id));
    metadata.insert("lineage_source".to_string(), json!(lineage.source));
    metadata.insert("request_capture_status".to_string(), json!(request_capture_status));
    metadata.insert(
        "request_original_chars".to_string(),
        json!(trimmed_request.original_chars),
    );
    metadata.insert(
        "request_stored_chars".to_string(),
        json!(trimmed_request.stored_chars),
    );
    metadata.insert("request_truncated".to_string(), json!(trimmed_request.truncated));
    metadata.insert(
        "request_turn_user_message_count".to_string(),
        json!(turn_user_message.message_count),
    );
    metadata.insert(
        "request_turn_scoped".to_string(),
        json!(turn_user_message.turn_scoped),
    );
    metadata.insert(
        "response_original_chars".to_string(),
        json!(response_original_chars),
    );
    metadata.insert("response_stored_chars".to_string(), json!(response_stored_chars));
    metadata.insert("response_truncated".to_string(), json!(response_truncated));
    metadata.insert(
        "tool_call_capture_status".to_string(),
        json!(tool_call_snapshot.tool_call_capture_status),
    );
    metadata.insert("tool_call_count".to_string(), json!(tool_call_snapshot.tool_call_count));
    metadata.insert("tool_call_saved_count".to_string(), json!(tool_call_saved_count));
    metadata.insert(
        "tool_call_preview_truncated_count".to_string(),
        json!(tool_call_preview_truncated_count),
    );
    metadata.insert("tool_calls".to_string(), Value::Array(tool_call_snapshot.tool_calls));

    let arguments = json!({
        "id": prompt_run_id,
        "prompt_memory_id": prompt_memory_resolution.prompt_memory_id,
        "source": "codex",
        "session_id": session_id,
        "project": project_resolution.project,
        "request_text": trimmed_request.text,
        "response_text": response_text,
        "response_summary": response_summary,
        "feedback": "auto_recorded_by_codex_stop_hook",
        "outcome": outcome,
        "duration_seconds": duration.seconds,
        "metadata": Value::Object(metadata),
    });

    PrepareOutcome::Ready(PreparedCodexPromptRun {
        session_id,
        cwd,
        transcript_path,
        session_key,
        current_pair_hash,
        request_capture_status,
        tool_call_capture_status: tool_call_snapshot.tool_call_capture_status,
        tool_call_count: tool_call_snapshot.tool_call_count,
        arguments,
    })
}

async fn record_prompt_run(arguments: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
    initialize_and_call_tool(&mcp_url(), "memory_record_prompt_run", arguments).await
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use chrono::DateTime;
    use serde_json::{json, Value};

    use super::{prepare_codex_prompt_run_with, PrepareOutcome};
    use crate::runtime::{
        parse_payload, resolve_orchestration_lineage_with_env, resolve_project_from_cwd_with_env,
    };

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "shrimp-memory-codex-hook-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_jsonl(path: &PathBuf, items: &[Value]) {
        let content = items
            .iter()
            .map(serde_json::to_string)
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join("\n");
        fs::write(path, content).unwrap();
    }

    #[test]
    fn prepares_full_payload_with_worktree_lineage_model_fallback_and_truncation_stats() {
        let root = temp_dir("full-payload");
        let repo = root.join("shrimp-memory-rs");
        let wt_meta = repo.join(".git").join("worktrees").join("worker-alpha");
        fs::create_dir_all(&wt_meta).unwrap();
        fs::write(wt_meta.join("commondir"), "../..\n").unwrap();

        let worktree = root
            .join(".gemini")
            .join("antigravity-cli")
            .join("worktrees")
            .join("11111111-2222-3333-4444-555555555555")
            .join("worker-alpha");
        fs::create_dir_all(&worktree).unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", wt_meta.display()),
        )
        .unwrap();

        let transcript = root.join("rollout.jsonl");
        let long_cmd = "echo ".to_string() + &"z".repeat(2_500);
        write_jsonl(
            &transcript,
            &[
                json!({
                    "timestamp": "2026-12-01T08:00:00Z",
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-42" }
                }),
                json!({
                    "type": "turn_context",
                    "payload": { "turn_id": "turn-42", "model": "gpt-5.4-codex" }
                }),
                json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": "First request message" }]
                    }
                }),
                json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": "Steered follow-up message" }]
                    }
                }),
                json!({
                    "type": "event_msg",
                    "payload": {
                        "type": "item_completed",
                        "turn_id": "turn-42",
                        "item": {
                            "type": "CommandExecution",
                            "id": "cmd-1",
                            "command": ["/bin/bash", "-lc", long_cmd],
                            "status": "completed",
                            "exit_code": 0,
                            "aggregated_output": "ok"
                        }
                    }
                }),
                json!({
                    "timestamp": "2026-12-01T08:00:10Z",
                    "type": "response_item",
                    "payload": { "type": "message", "role": "assistant", "phase": "final_answer" }
                }),
            ],
        );

        let payload = parse_payload(
            &json!({
                "session_id": "sess-42",
                "turn_id": "turn-42",
                "cwd": worktree.to_string_lossy(),
                "transcript_path": transcript.to_string_lossy(),
                "last_assistant_message": "Final response body that exceeds twenty chars",
                "hook_event_name": "Stop"
            })
            .to_string(),
        )
        .unwrap();

        let stop_at = DateTime::parse_from_rfc3339("2026-12-01T08:00:12Z")
            .unwrap()
            .with_timezone(&chrono::Utc);

        let project_res = resolve_project_from_cwd_with_env(payload.cwd.as_deref(), None);
        let lineage = resolve_orchestration_lineage_with_env(&payload, payload.cwd.as_deref(), |_| None);

        let PrepareOutcome::Ready(prepared_trunc) = prepare_codex_prompt_run_with(
            &payload,
            stop_at,
            15,
            20,
            200,
            project_res.clone(),
            lineage.clone(),
        ) else {
            panic!("expected ready outcome");
        };

        let args = &prepared_trunc.arguments;
        let id = args["id"].as_str().unwrap();
        assert_eq!(id.len(), 36);
        assert_eq!(args["project"], json!("shrimp-memory-rs"));
        assert_eq!(args["outcome"], json!("success"));
        assert_eq!(args["duration_seconds"], json!(10.0));

        let meta = &args["metadata"];
        assert_eq!(meta["model"], json!("gpt-5.4-codex"));
        assert_eq!(meta["turn_aborted"], json!(false));
        assert_eq!(meta["project_resolution_source"], json!("git_worktree_commondir"));
        assert_eq!(meta["worktree_dir"], json!(worktree.to_string_lossy()));
        assert_eq!(meta["git_repo_root"], json!(repo.to_string_lossy()));
        assert_eq!(
            meta["root_conversation_id"],
            json!("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(meta["agent_name"], json!("worker-alpha"));
        assert_eq!(meta["caller_context"], json!("antigravity_subagent_worktree"));
        assert_eq!(meta["lineage_source"], json!("worktree_path_inferred"));
        assert_eq!(meta["request_capture_status"], json!("captured_truncated"));
        assert_eq!(meta["request_truncated"], json!(true));
        assert_eq!(meta["request_turn_user_message_count"], json!(2));
        assert_eq!(meta["request_turn_scoped"], json!(true));
        assert_eq!(meta["response_truncated"], json!(true));
        assert_eq!(meta["tool_call_count"], json!(1));
        assert_eq!(meta["tool_call_saved_count"], json!(1));
        assert_eq!(meta["tool_call_preview_truncated_count"], json!(1));
        assert_eq!(meta["collector_version"], json!(env!("CARGO_PKG_VERSION")));

        // Calling again with identical inputs produces the exact same deterministic ID.
        let PrepareOutcome::Ready(prepared_repeat) = prepare_codex_prompt_run_with(
            &payload,
            stop_at,
            15,
            20,
            200,
            project_res.clone(),
            lineage.clone(),
        ) else {
            panic!("expected ready outcome");
        };
        assert_eq!(prepared_repeat.arguments["id"], args["id"]);

        // Unlimited limits (0) produce non-truncated capture status.
        let PrepareOutcome::Ready(prepared_unlimited) = prepare_codex_prompt_run_with(
            &payload,
            stop_at,
            0,
            0,
            200,
            project_res,
            lineage,
        ) else {
            panic!("expected ready outcome");
        };
        assert_eq!(
            prepared_unlimited.arguments["metadata"]["request_capture_status"],
            json!("captured")
        );
        assert_eq!(
            prepared_unlimited.arguments["metadata"]["request_truncated"],
            json!(false)
        );
        assert_eq!(
            prepared_unlimited.arguments["metadata"]["response_truncated"],
            json!(false)
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn marks_aborted_turn_outcome_as_partial_even_with_assistant_message() {
        let root = temp_dir("aborted-turn");
        let transcript = root.join("rollout-aborted.jsonl");
        write_jsonl(
            &transcript,
            &[
                json!({
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-abort" }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "user_message", "message": "Do long task" }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "turn_aborted", "turn_id": "turn-abort" }
                }),
            ],
        );

        let payload = parse_payload(
            &json!({
                "session_id": "sess-abort",
                "turn_id": "turn-abort",
                "cwd": root.to_string_lossy(),
                "transcript_path": transcript.to_string_lossy(),
                "last_assistant_message": "Partial output before abort"
            })
            .to_string(),
        )
        .unwrap();

        let stop_at = DateTime::parse_from_rfc3339("2026-12-01T08:00:12Z")
            .unwrap()
            .with_timezone(&chrono::Utc);

        let project_res = resolve_project_from_cwd_with_env(payload.cwd.as_deref(), None);
        let lineage = resolve_orchestration_lineage_with_env(&payload, payload.cwd.as_deref(), |_| None);

        let PrepareOutcome::Ready(prepared) = prepare_codex_prompt_run_with(
            &payload,
            stop_at,
            200_000,
            100_000,
            1_000,
            project_res,
            lineage,
        ) else {
            panic!("expected ready outcome");
        };

        assert_eq!(prepared.arguments["outcome"], json!("partial"));
        assert_eq!(prepared.arguments["metadata"]["turn_aborted"], json!(true));

        let _ = fs::remove_dir_all(root);
    }
}
