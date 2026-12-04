use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
};

use serde_json::{json, Map, Value};

use crate::{
    config::{
        max_tool_arguments_chars, max_tool_calls, max_tool_command_chars, max_tool_output_chars,
    },
    models::ToolCallSnapshot,
};

const TRUNCATED_TOOL_COMMAND_NOTE: &str = "\n\n[truncated tool command by codex stop hook]";
const TRUNCATED_TOOL_ARGUMENTS_NOTE: &str = "\n\n[truncated tool arguments by codex stop hook]";
const TRUNCATED_TOOL_OUTPUT_NOTE: &str = "\n\n[truncated tool output by codex stop hook]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrimmedText {
    pub(crate) text: String,
    pub(crate) original_chars: usize,
    pub(crate) stored_chars: usize,
    pub(crate) truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnUserMessage {
    pub(crate) text: String,
    pub(crate) message_count: usize,
    pub(crate) turn_scoped: bool,
}

pub(crate) fn trim_text_with_stats(
    content: Option<&str>,
    max_chars: usize,
    truncated_note: &str,
) -> Option<TrimmedText> {
    let text = content.unwrap_or_default().trim();
    if text.is_empty() {
        return None;
    }
    let original_chars = text.chars().count();
    if max_chars == 0 || original_chars <= max_chars {
        return Some(TrimmedText {
            text: text.to_string(),
            original_chars,
            stored_chars: original_chars,
            truncated: false,
        });
    }
    let mut truncated = String::new();
    for ch in text.chars().take(max_chars) {
        truncated.push(ch);
    }
    truncated.push_str(truncated_note);
    let stored_chars = truncated.chars().count();
    Some(TrimmedText {
        text: truncated,
        original_chars,
        stored_chars,
        truncated: true,
    })
}

pub(crate) fn trim_text(
    content: Option<&str>,
    max_chars: usize,
    truncated_note: &str,
) -> Option<String> {
    trim_text_with_stats(content, max_chars, truncated_note).map(|trimmed| trimmed.text)
}

pub(crate) fn truncate_for_log(content: &str, max_chars: usize) -> String {
    trim_text(Some(content), max_chars, "\n\n[truncated log preview]").unwrap_or_default()
}

pub(crate) fn resolve_transcript_path(
    transcript_path: Option<&str>,
    session_id: Option<&str>,
) -> Option<String> {
    if let Some(transcript_path) = transcript_path
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(transcript_path.to_string());
    }
    find_transcript_path_by_session_id(session_id)
}

pub(crate) fn summarize_response(
    response_text: Option<&str>,
    tool_calls: &[Value],
    max_chars: usize,
) -> Option<String> {
    summarize_response_with_note(
        response_text,
        tool_calls,
        max_chars,
        "\n\n[truncated summary by codex stop hook]",
    )
}

pub(crate) fn summarize_response_with_note(
    response_text: Option<&str>,
    tool_calls: &[Value],
    max_chars: usize,
    truncated_note: &str,
) -> Option<String> {
    let mut parts = Vec::new();

    if let Some(content_summary) = summarize_response_text(response_text.unwrap_or_default()) {
        parts.push(content_summary);
    }
    if let Some(tool_summary) = summarize_tool_calls(tool_calls) {
        parts.push(tool_summary);
    }

    if parts.is_empty() {
        return None;
    }

    let summary = parts.join(" ");
    trim_text(
        Some(&summary),
        max_chars,
        truncated_note,
    )
}

#[allow(dead_code)]
pub(crate) fn latest_user_message(transcript_path: Option<&str>) -> Option<String> {
    extract_turn_user_message(transcript_path, None).map(|message| message.text)
}

pub(crate) fn extract_turn_user_message(
    transcript_path: Option<&str>,
    turn_id: Option<&str>,
) -> Option<TurnUserMessage> {
    let path = Path::new(transcript_path?);
    let content = fs::read_to_string(path).ok()?;
    extract_turn_user_message_from_content(&content, turn_id)
}

fn extract_turn_user_message_from_content(
    content: &str,
    turn_id: Option<&str>,
) -> Option<TurnUserMessage> {
    let target = turn_id.map(str::trim).filter(|id| !id.is_empty());
    let mut has_any_task_started = false;
    let mut has_task_started_with_turn_id = false;

    let mut active_target_turn = false;
    let mut matched_target_turn = false;
    let mut target_messages: Vec<String> = Vec::new();

    let mut latest_turn_active = false;
    let mut latest_turn_messages: Vec<String> = Vec::new();
    let mut legacy_latest_message: Option<String> = None;

    for line in content.lines() {
        let Ok(item) = serde_json::from_str::<Value>(line) else {
            continue;
        };

        if item.get("type").and_then(Value::as_str) == Some("event_msg") {
            if let Some(payload) = item.get("payload").and_then(Value::as_object) {
                let event_type = payload
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let event_turn = payload
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty());

                if event_type == "task_started" {
                    has_any_task_started = true;
                    if event_turn.is_some() {
                        has_task_started_with_turn_id = true;
                    }
                    latest_turn_active = true;
                    latest_turn_messages.clear();

                    if let Some(target_id) = target {
                        if event_turn == Some(target_id) {
                            active_target_turn = true;
                            matched_target_turn = true;
                            target_messages.clear();
                        } else {
                            active_target_turn = false;
                        }
                    }
                    continue;
                }

                if event_type == "task_complete" || event_type == "turn_aborted" {
                    latest_turn_active = false;
                    if let Some(target_id) = target {
                        if event_turn == Some(target_id)
                            || (event_turn.is_none() && active_target_turn)
                        {
                            active_target_turn = false;
                        }
                    }
                    continue;
                }
            }
        }

        let Some(message) = legacy_user_message(&item).or_else(|| response_item_user_message(&item))
        else {
            continue;
        };

        legacy_latest_message = Some(message.clone());

        if latest_turn_active {
            push_distinct_consecutive(&mut latest_turn_messages, &message);
        }
        if active_target_turn {
            push_distinct_consecutive(&mut target_messages, &message);
        }
    }

    if target.is_some() && matched_target_turn {
        return build_turn_user_message(target_messages, true);
    }

    if target.is_some() && has_task_started_with_turn_id {
        return None;
    }

    if has_any_task_started {
        return build_turn_user_message(latest_turn_messages, false);
    }

    legacy_latest_message.map(|text| TurnUserMessage {
        text,
        message_count: 1,
        turn_scoped: false,
    })
}

fn push_distinct_consecutive(messages: &mut Vec<String>, message: &str) {
    if messages.last().map(String::as_str) != Some(message) {
        messages.push(message.to_string());
    }
}

fn build_turn_user_message(messages: Vec<String>, turn_scoped: bool) -> Option<TurnUserMessage> {
    if messages.is_empty() {
        return None;
    }
    let message_count = messages.len();
    Some(TurnUserMessage {
        text: messages.join("\n\n---\n\n"),
        message_count,
        turn_scoped,
    })
}

pub(crate) fn extract_codex_model(
    transcript_path: Option<&str>,
    turn_id: Option<&str>,
) -> Option<String> {
    let path = Path::new(transcript_path?);
    let content = fs::read_to_string(path).ok()?;
    extract_codex_model_from_content(&content, turn_id)
}

fn extract_codex_model_from_content(content: &str, turn_id: Option<&str>) -> Option<String> {
    let target = turn_id.map(str::trim).filter(|id| !id.is_empty());
    let mut active_turn = false;
    let mut matched_model: Option<String> = None;
    let mut latest_model: Option<String> = None;

    for line in content.lines() {
        let Ok(item) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
        let Some(payload) = item.get("payload").and_then(Value::as_object) else {
            continue;
        };

        if item_type == "event_msg" {
            let event_type = payload
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let event_turn = payload
                .get("turn_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty());
            if let Some(target_id) = target {
                if event_type == "task_started" {
                    active_turn = event_turn == Some(target_id);
                } else if (event_type == "task_complete" || event_type == "turn_aborted")
                    && (event_turn == Some(target_id) || (event_turn.is_none() && active_turn))
                {
                    active_turn = false;
                }
            }
            continue;
        }

        if item_type != "turn_context" {
            continue;
        }

        let Some(model) = payload
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };

        latest_model = Some(model.to_string());
        if let Some(target_id) = target {
            let ctx_turn_id = payload
                .get("turn_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty());
            if ctx_turn_id == Some(target_id) || (ctx_turn_id.is_none() && active_turn) {
                matched_model = Some(model.to_string());
            }
        }
    }

    matched_model.or(latest_model)
}

pub(crate) fn was_codex_turn_aborted(
    transcript_path: Option<&str>,
    turn_id: Option<&str>,
) -> bool {
    let Some(path) = transcript_path.map(Path::new) else {
        return false;
    };
    let Ok(content) = fs::read_to_string(path) else {
        return false;
    };
    was_codex_turn_aborted_in_content(&content, turn_id)
}

fn was_codex_turn_aborted_in_content(content: &str, turn_id: Option<&str>) -> bool {
    let target = turn_id.map(str::trim).filter(|id| !id.is_empty());
    let mut active_turn = false;
    let mut target_aborted = false;
    let mut latest_aborted = false;

    for line in content.lines() {
        let Ok(item) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if item.get("type").and_then(Value::as_str) != Some("event_msg") {
            continue;
        }
        let Some(payload) = item.get("payload").and_then(Value::as_object) else {
            continue;
        };
        let event_type = payload
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let event_turn = payload
            .get("turn_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty());

        match event_type {
            "task_started" => {
                latest_aborted = false;
                if let Some(target_id) = target {
                    if event_turn == Some(target_id) {
                        active_turn = true;
                        target_aborted = false;
                    } else {
                        active_turn = false;
                    }
                }
            }
            "turn_aborted" => {
                latest_aborted = true;
                if let Some(target_id) = target {
                    if event_turn == Some(target_id) || (event_turn.is_none() && active_turn) {
                        target_aborted = true;
                        active_turn = false;
                    }
                }
            }
            "task_complete" => {
                latest_aborted = false;
                if let Some(target_id) = target {
                    if event_turn == Some(target_id) || (event_turn.is_none() && active_turn) {
                        active_turn = false;
                    }
                }
            }
            _ => {}
        }
    }

    if target.is_some() {
        target_aborted
    } else {
        latest_aborted
    }
}

pub(crate) fn count_truncated_tool_call_previews(tool_calls: &[Value]) -> usize {
    tool_calls
        .iter()
        .filter(|call| {
            call.as_object().is_some_and(|obj| {
                obj.iter().any(|(key, value)| {
                    key.ends_with("_truncated") && value.as_bool() == Some(true)
                })
            })
        })
        .count()
}

pub(crate) fn extract_tool_calls(
    transcript_path: Option<&str>,
    turn_id: Option<&str>,
) -> ToolCallSnapshot {
    extract_tool_calls_with_limits(
        transcript_path,
        turn_id,
        max_tool_calls(),
        max_tool_command_chars(),
        max_tool_arguments_chars(),
        max_tool_output_chars(),
    )
}

fn extract_tool_calls_with_limits(
    transcript_path: Option<&str>,
    turn_id: Option<&str>,
    tool_calls_limit: usize,
    tool_command_limit: usize,
    tool_arguments_limit: usize,
    tool_output_limit: usize,
) -> ToolCallSnapshot {
    let Some(transcript_path) = transcript_path else {
        return ToolCallSnapshot {
            tool_calls: Vec::new(),
            tool_call_count: 0,
            tool_call_capture_status: "missing_transcript_path",
        };
    };

    let path = Path::new(transcript_path);
    let Ok(content) = fs::read_to_string(path) else {
        return ToolCallSnapshot {
            tool_calls: Vec::new(),
            tool_call_count: 0,
            tool_call_capture_status: "missing_transcript_file",
        };
    };

    let target_turn_id = turn_id.unwrap_or_default().trim().to_string();
    let mut active_turn = target_turn_id.is_empty();
    let mut matched_turn = target_turn_id.is_empty();
    let mut ordered_call_ids: Vec<String> = Vec::new();
    let mut tool_calls_by_id: HashMap<String, Map<String, Value>> = HashMap::new();

    for line in content.lines() {
        let Ok(item) = serde_json::from_str::<Value>(line) else {
            continue;
        };

        let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
        let payload = item
            .get("payload")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        if item_type == "event_msg" {
            let event_type = payload
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !target_turn_id.is_empty() && event_type == "task_started" {
                active_turn =
                    payload.get("turn_id").and_then(Value::as_str) == Some(target_turn_id.as_str());
                matched_turn = matched_turn || active_turn;
                continue;
            }
            if !target_turn_id.is_empty()
                && event_type == "task_complete"
                && payload.get("turn_id").and_then(Value::as_str) == Some(target_turn_id.as_str())
            {
                break;
            }
            if !active_turn {
                continue;
            }
            if event_type == "item_completed" {
                let Some(item) = payload.get("item").and_then(Value::as_object) else {
                    continue;
                };
                if item.get("type").and_then(Value::as_str) != Some("CommandExecution") {
                    continue;
                }

                let call_id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("command_execution:{}", ordered_call_ids.len() + 1));
                let entry = tool_calls_by_id.entry(call_id.clone()).or_insert_with(|| {
                    ordered_call_ids.push(call_id.clone());
                    let mut entry = Map::new();
                    entry.insert("call_id".to_string(), Value::String(call_id.clone()));
                    entry.insert(
                        "tool_name".to_string(),
                        Value::String("exec_command".to_string()),
                    );
                    entry
                });
                entry.insert(
                    "call_kind".to_string(),
                    Value::String("shell_command".to_string()),
                );

                if let Some(command) = item.get("command") {
                    let (truncated_cmd, was_truncated) =
                        truncate_command_value(command, tool_command_limit);
                    entry.insert("command".to_string(), truncated_cmd);
                    if was_truncated {
                        entry.insert("command_truncated".to_string(), Value::Bool(true));
                    }
                }
                if let Some(parsed_cmd) = item.get("parsed_cmd") {
                    let (truncated_parsed, was_truncated) =
                        truncate_parsed_cmd_value(parsed_cmd, tool_command_limit);
                    entry.insert("parsed_cmd".to_string(), truncated_parsed);
                    if was_truncated {
                        entry.insert("command_truncated".to_string(), Value::Bool(true));
                    }
                }
                if let Some(status) = item.get("status") {
                    entry.insert("status".to_string(), status.clone());
                }
                if let Some(exit_code) = item.get("exit_code") {
                    entry.insert("exit_code".to_string(), exit_code.clone());
                }
                if let Some(duration_ms) = item.get("duration").and_then(duration_to_ms) {
                    entry.insert("duration_ms".to_string(), json!(duration_ms));
                }
                if let Some(output_preview) = trim_text_with_stats(
                    item.get("aggregated_output")
                        .or_else(|| item.get("stdout"))
                        .or_else(|| item.get("stderr"))
                        .and_then(Value::as_str),
                    tool_output_limit,
                    TRUNCATED_TOOL_OUTPUT_NOTE,
                ) {
                    entry.insert(
                        "output_preview".to_string(),
                        Value::String(output_preview.text),
                    );
                    if output_preview.truncated {
                        entry.insert("output_truncated".to_string(), Value::Bool(true));
                    }
                }
                continue;
            }

            if event_type != "exec_command_end" {
                continue;
            }

            let call_id = payload
                .get("call_id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("exec_command_end:{}", ordered_call_ids.len() + 1));
            let entry = tool_calls_by_id.entry(call_id.clone()).or_insert_with(|| {
                ordered_call_ids.push(call_id.clone());
                let mut entry = Map::new();
                entry.insert("call_id".to_string(), Value::String(call_id.clone()));
                entry.insert(
                    "tool_name".to_string(),
                    Value::String("exec_command".to_string()),
                );
                entry
            });
            entry.insert(
                "call_kind".to_string(),
                Value::String("shell_command".to_string()),
            );

            if let Some(command) = payload.get("command") {
                let (truncated_cmd, was_truncated) =
                    truncate_command_value(command, tool_command_limit);
                entry.insert("command".to_string(), truncated_cmd);
                if was_truncated {
                    entry.insert("command_truncated".to_string(), Value::Bool(true));
                }
            }
            if let Some(parsed_cmd) = payload.get("parsed_cmd") {
                let (truncated_parsed, was_truncated) =
                    truncate_parsed_cmd_value(parsed_cmd, tool_command_limit);
                entry.insert("parsed_cmd".to_string(), truncated_parsed);
                if was_truncated {
                    entry.insert("command_truncated".to_string(), Value::Bool(true));
                }
            }
            if let Some(status) = payload.get("status") {
                entry.insert("status".to_string(), status.clone());
            }
            if let Some(exit_code) = payload.get("exit_code") {
                entry.insert("exit_code".to_string(), exit_code.clone());
            }
            if let Some(duration_ms) = payload.get("duration").and_then(duration_to_ms) {
                entry.insert("duration_ms".to_string(), json!(duration_ms));
            }
            if let Some(output_preview) = trim_text_with_stats(
                payload.get("aggregated_output").and_then(Value::as_str),
                tool_output_limit,
                TRUNCATED_TOOL_OUTPUT_NOTE,
            ) {
                entry.insert(
                    "output_preview".to_string(),
                    Value::String(output_preview.text),
                );
                if output_preview.truncated {
                    entry.insert("output_truncated".to_string(), Value::Bool(true));
                }
            }
            continue;
        }

        if item_type != "response_item" || !active_turn {
            continue;
        }

        let response_type = payload
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if response_type == "function_call" || response_type == "custom_tool_call" {
            let call_id = payload
                .get("call_id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("{response_type}:{}", ordered_call_ids.len() + 1));
            let entry = tool_calls_by_id.entry(call_id.clone()).or_insert_with(|| {
                ordered_call_ids.push(call_id.clone());
                let mut entry = Map::new();
                entry.insert("call_id".to_string(), Value::String(call_id.clone()));
                entry
            });

            let tool_name = payload.get("name").and_then(Value::as_str);
            if let Some(tool_name) = tool_name {
                entry.insert(
                    "tool_name".to_string(),
                    Value::String(tool_name.to_string()),
                );
            }
            let call_kind = if response_type == "custom_tool_call" && tool_name == Some("exec") {
                "code_exec_wrapper"
            } else {
                "tool_call"
            };
            if entry.get("call_kind").and_then(Value::as_str) != Some("shell_command") {
                entry.insert("call_kind".to_string(), Value::String(call_kind.to_string()));
            }
            if let Some(status) = payload.get("status") {
                entry.insert("status".to_string(), status.clone());
            }
            let arguments = payload
                .get("arguments")
                .or_else(|| payload.get("input"))
                .and_then(|value| {
                    trim_json_value_with_stats(
                        value,
                        tool_arguments_limit,
                        TRUNCATED_TOOL_ARGUMENTS_NOTE,
                    )
                });
            if let Some(arguments_preview) = arguments {
                entry.insert(
                    "arguments_preview".to_string(),
                    Value::String(arguments_preview.text),
                );
                if arguments_preview.truncated {
                    entry.insert("arguments_truncated".to_string(), Value::Bool(true));
                }
            }
            continue;
        }

        if response_type != "function_call_output" && response_type != "custom_tool_call_output" {
            continue;
        }

        let Some(call_id) = payload.get("call_id").and_then(Value::as_str) else {
            continue;
        };
        let entry = tool_calls_by_id
            .entry(call_id.to_string())
            .or_insert_with(|| {
                ordered_call_ids.push(call_id.to_string());
                let mut entry = Map::new();
                entry.insert("call_id".to_string(), Value::String(call_id.to_string()));
                entry.insert(
                    "call_kind".to_string(),
                    Value::String("tool_call".to_string()),
                );
                entry
            });
        if entry.contains_key("output_preview") {
            continue;
        }
        if let Some(output_preview) = payload.get("output").and_then(|value| {
            trim_json_value_with_stats(value, tool_output_limit, TRUNCATED_TOOL_OUTPUT_NOTE)
        }) {
            entry.insert(
                "output_preview".to_string(),
                Value::String(output_preview.text),
            );
            if output_preview.truncated {
                entry.insert("output_truncated".to_string(), Value::Bool(true));
            }
        }
    }

    let total_tool_call_count = ordered_call_ids.len();
    let tool_calls = ordered_call_ids
        .into_iter()
        .take(tool_calls_limit)
        .filter_map(|call_id| tool_calls_by_id.remove(&call_id))
        .map(Value::Object)
        .collect::<Vec<_>>();

    let tool_call_capture_status = if !matched_turn {
        "turn_not_found"
    } else if total_tool_call_count == 0 {
        "no_tool_calls"
    } else if total_tool_call_count > tool_calls_limit {
        "captured_truncated"
    } else {
        "captured"
    };

    ToolCallSnapshot {
        tool_calls,
        tool_call_count: total_tool_call_count,
        tool_call_capture_status,
    }
}

fn truncate_command_value(value: &Value, max_chars: usize) -> (Value, bool) {
    match value {
        Value::String(text) => {
            if let Some(trimmed) =
                trim_text_with_stats(Some(text), max_chars, TRUNCATED_TOOL_COMMAND_NOTE)
            {
                if trimmed.truncated {
                    return (Value::String(trimmed.text), true);
                }
            }
            (value.clone(), false)
        }
        Value::Array(items) => {
            let mut any_truncated = false;
            let mapped = items
                .iter()
                .map(|item| match item {
                    Value::String(text) => {
                        if let Some(trimmed) = trim_text_with_stats(
                            Some(text),
                            max_chars,
                            TRUNCATED_TOOL_COMMAND_NOTE,
                        ) {
                            if trimmed.truncated {
                                any_truncated = true;
                                return Value::String(trimmed.text);
                            }
                        }
                        item.clone()
                    }
                    other => other.clone(),
                })
                .collect::<Vec<_>>();
            (Value::Array(mapped), any_truncated)
        }
        other => (other.clone(), false),
    }
}

fn truncate_parsed_cmd_value(value: &Value, max_chars: usize) -> (Value, bool) {
    match value {
        Value::Array(items) => {
            let mut any_truncated = false;
            let mapped = items
                .iter()
                .map(|item| {
                    let Some(obj) = item.as_object() else {
                        return item.clone();
                    };
                    let mut cloned = obj.clone();
                    if let Some(cmd_str) = obj.get("cmd").and_then(Value::as_str) {
                        if let Some(trimmed) = trim_text_with_stats(
                            Some(cmd_str),
                            max_chars,
                            TRUNCATED_TOOL_COMMAND_NOTE,
                        ) {
                            if trimmed.truncated {
                                any_truncated = true;
                                cloned.insert("cmd".to_string(), Value::String(trimmed.text));
                            }
                        }
                    }
                    Value::Object(cloned)
                })
                .collect::<Vec<_>>();
            (Value::Array(mapped), any_truncated)
        }
        other => (other.clone(), false),
    }
}

fn legacy_user_message(item: &Value) -> Option<String> {
    if item.get("type").and_then(Value::as_str) != Some("event_msg") {
        return None;
    }
    let payload = item.get("payload").and_then(Value::as_object)?;
    if payload.get("type").and_then(Value::as_str) != Some("user_message") {
        return None;
    }
    let message = trim_text(payload.get("message").and_then(Value::as_str), 0, "")?;
    if is_injected_context_block(&message) {
        return None;
    }
    Some(message)
}

fn response_item_user_message(item: &Value) -> Option<String> {
    if item.get("type").and_then(Value::as_str) != Some("response_item") {
        return None;
    }
    let payload = item.get("payload").and_then(Value::as_object)?;
    if payload.get("type").and_then(Value::as_str) != Some("message")
        || payload.get("role").and_then(Value::as_str) != Some("user")
    {
        return None;
    }

    let parts = payload
        .get("content")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|content| {
            if content.get("type").and_then(Value::as_str) != Some("input_text") {
                return None;
            }
            let text = content.get("text").and_then(Value::as_str)?.trim();
            if text.is_empty() || is_injected_context_block(text) {
                return None;
            }
            Some(text.to_string())
        })
        .collect::<Vec<_>>();

    let message = parts.join("\n\n");
    trim_text(Some(&message), 0, "")
}

fn is_injected_context_block(text: &str) -> bool {
    // Codex emits repository instructions as a user-role message. Match the
    // envelope so requests that merely discuss AGENTS.md remain user input.
    if let Some((heading, body)) = text.split_once('\n') {
        let heading = heading.trim_end();
        if (heading == "# AGENTS.md instructions"
            || heading.starts_with("# AGENTS.md instructions for "))
            && body.trim_start().starts_with("<INSTRUCTIONS>")
        {
            return true;
        }
    }

    [
        "<app-context>",
        "<apps_instructions>",
        "<collaboration_mode>",
        "<environment_context>",
        "<model_switch>",
        "<permissions instructions>",
        "<plugins_instructions>",
        "<recommended_plugins>",
        "<skills_instructions>",
        "<subagent_notification>",
        "<turn_aborted>",
    ]
    .iter()
    .any(|prefix| text.starts_with(prefix))
}

fn find_transcript_path_by_session_id(session_id: Option<&str>) -> Option<String> {
    let session_id = session_id?.trim();
    if session_id.is_empty() {
        return None;
    }

    let root = PathBuf::from(env::var("HOME").ok()?).join(".codex/sessions");
    let mut stack = vec![root];
    let mut matches = Vec::new();

    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if file_name.starts_with("rollout-")
                && file_name.ends_with(".jsonl")
                && file_name.contains(session_id)
            {
                matches.push(path);
            }
        }
    }

    matches.sort();
    matches
        .pop()
        .map(|path| path.to_string_lossy().into_owned())
}

fn summarize_response_text(response_text: &str) -> Option<String> {
    let content_budget = usize::min(240, usize::max(80, response_text.chars().count()));
    let mut selected_lines = Vec::new();

    for raw_line in response_text.lines() {
        if selected_lines.len() >= 3 {
            break;
        }
        let Some(line) = normalize_summary_line(raw_line) else {
            continue;
        };
        if selected_lines.last() == Some(&line) {
            continue;
        }
        selected_lines.push(line);
    }

    if selected_lines.is_empty() {
        return None;
    }

    let mut summary = selected_lines.remove(0);
    for line in selected_lines {
        let addition_len = if summary.is_empty() {
            line.chars().count()
        } else {
            1 + line.chars().count()
        };
        if summary.chars().count() + addition_len > content_budget {
            break;
        }
        if !summary.ends_with('。') && !summary.ends_with('！') && !summary.ends_with('？') {
            summary.push('；');
        } else {
            summary.push(' ');
        }
        summary.push_str(&line);
    }

    Some(summary)
}

fn summarize_tool_calls(tool_calls: &[Value]) -> Option<String> {
    if tool_calls.is_empty() {
        return None;
    }

    let rendered = tool_calls
        .iter()
        .take(3)
        .filter_map(summarize_tool_call)
        .collect::<Vec<_>>();

    if rendered.is_empty() {
        return Some(format!("工具调用{}次。", tool_calls.len()));
    }

    let mut summary = format!("工具调用{}次：{}", tool_calls.len(), rendered.join("；"));
    if tool_calls.len() > rendered.len() {
        summary.push_str(" 等。");
    } else {
        summary.push('。');
    }
    Some(summary)
}

fn summarize_tool_call(tool_call: &Value) -> Option<String> {
    let command = extract_tool_command(tool_call).or_else(|| {
        tool_call
            .get("tool_name")
            .and_then(Value::as_str)
            .map(str::to_string)
    })?;

    let output_preview = tool_call
        .get("output_preview")
        .and_then(Value::as_str)
        .map(collapse_whitespace)
        .filter(|value| !value.is_empty());

    if let Some(output_preview) = output_preview {
        if looks_like_version_probe(&command, &output_preview)
            && output_preview.chars().count() <= 120
        {
            return Some(format!("{command} => {output_preview}"));
        }
    }

    Some(command)
}

fn extract_tool_command(tool_call: &Value) -> Option<String> {
    if let Some(command) = tool_call.get("command").and_then(Value::as_array) {
        if let Some(shell_command) = command.last().and_then(Value::as_str) {
            let normalized = collapse_whitespace(shell_command);
            if !normalized.is_empty() {
                return Some(normalized);
            }
        }
    }
    if let Some(shell_command) = tool_call.get("command").and_then(Value::as_str) {
        let normalized = collapse_whitespace(shell_command);
        if !normalized.is_empty() {
            return Some(normalized);
        }
    }

    tool_call
        .get("parsed_cmd")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(Value::as_object)
        .and_then(|item| item.get("cmd"))
        .and_then(Value::as_str)
        .map(collapse_whitespace)
        .filter(|value| !value.is_empty())
}

fn normalize_summary_line(raw_line: &str) -> Option<String> {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() || trimmed.starts_with("```") {
        return None;
    }

    let mut line = trimmed.to_string();
    for prefix in ["- ", "* ", "• ", "1. ", "2. ", "3. "] {
        if let Some(stripped) = line.strip_prefix(prefix) {
            line = stripped.trim().to_string();
            break;
        }
    }

    let normalized = collapse_whitespace(&line.replace('`', ""));
    if normalized.is_empty() {
        return None;
    }
    Some(normalized)
}

fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn looks_like_version_probe(command: &str, output_preview: &str) -> bool {
    command.contains("--version")
        || command.contains("-V")
        || output_preview.contains("version")
        || output_preview.contains("rustc ")
        || output_preview.contains("cargo ")
}

fn maybe_decode_json(value: &Value) -> Value {
    match value {
        Value::String(text) => serde_json::from_str(text).unwrap_or_else(|_| value.clone()),
        _ => value.clone(),
    }
}

pub(crate) fn trim_json_value_with_stats(
    value: &Value,
    max_chars: usize,
    truncated_note: &str,
) -> Option<TrimmedText> {
    match maybe_decode_json(value) {
        Value::Null => None,
        Value::String(text) => trim_text_with_stats(Some(&text), max_chars, truncated_note),
        other => {
            let rendered = serde_json::to_string(&other).unwrap_or_else(|_| other.to_string());
            trim_text_with_stats(Some(&rendered), max_chars, truncated_note)
        }
    }
}

fn duration_to_ms(value: &Value) -> Option<u64> {
    let object = value.as_object()?;
    let secs = object.get("secs")?.as_f64()?;
    let nanos = object.get("nanos")?.as_f64()?;
    Some((secs * 1000.0 + nanos / 1_000_000.0) as u64)
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use serde_json::{json, Value};

    use super::{
        count_truncated_tool_call_previews, extract_codex_model, extract_tool_calls,
        extract_tool_calls_with_limits, extract_turn_user_message, latest_user_message,
        summarize_response, trim_text, trim_text_with_stats, was_codex_turn_aborted, TrimmedText,
        TurnUserMessage,
    };

    fn temp_transcript_path(name: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "shrimp-memory-bin-{name}-{}.jsonl",
            std::process::id()
        ));
        path
    }

    fn write_jsonl(path: &PathBuf, items: &[serde_json::Value]) {
        let content = items
            .iter()
            .map(serde_json::to_string)
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join("\n");
        fs::write(path, content).unwrap();
    }

    #[test]
    fn summarize_response_compacts_content_and_tools() {
        let response_text = "当前还是 `rustc 1.89.0 (29483883e 2025-08-04)`。\n\n顺手确认了一下，`cargo` 也是 `1.89.0`，即 `cargo 1.89.0 (c24e10642 2025-06-23)`。";
        let tool_calls = vec![
            json!({
                "command": ["/bin/zsh", "-lc", "rustc --version"],
                "output_preview": "rustc 1.89.0 (29483883e 2025-08-04)"
            }),
            json!({
                "command": ["/bin/zsh", "-lc", "cargo --version"],
                "output_preview": "cargo 1.89.0 (c24e10642 2025-06-23)"
            }),
        ];

        let summary = summarize_response(Some(response_text), &tool_calls, 1_000).unwrap();

        assert_ne!(summary, response_text);
        assert!(summary.contains("工具调用2次"));
        assert!(summary.contains("rustc --version"));
        assert!(summary.contains("cargo --version"));
    }

    #[test]
    fn summarize_response_without_tools_still_compresses_lines() {
        let response_text = "第一段说明。\n\n第二段补充细节。\n\n第三段背景。";

        let summary = summarize_response(Some(response_text), &[], 1_000).unwrap();

        assert_eq!(summary, "第一段说明。 第二段补充细节。 第三段背景。");
    }

    #[test]
    fn summarize_response_returns_none_for_empty_inputs() {
        assert!(summarize_response(None, &[], 1_000).is_none());
        assert!(summarize_response(Some("   "), &[], 1_000).is_none());
    }

    #[test]
    fn captures_new_codex_response_item_user_message() {
        let path = temp_transcript_path("user-message");
        write_jsonl(
            &path,
            &[
                json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [
                            { "type": "input_text", "text": "<environment_context>\n  <cwd>/tmp</cwd>\n</environment_context>" }
                        ]
                    }
                }),
                json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [
                            { "type": "input_text", "text": "修复 Codex hook 的 request_text 采集" }
                        ]
                    }
                }),
            ],
        );

        let message = latest_user_message(path.to_str()).unwrap();

        assert_eq!(message, "修复 Codex hook 的 request_text 采集");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn captures_new_codex_custom_tool_calls() {
        let path = temp_transcript_path("tool-calls");
        write_jsonl(
            &path,
            &[
                json!({
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-1" }
                }),
                json!({
                    "type": "response_item",
                    "payload": {
                        "type": "custom_tool_call",
                        "call_id": "call-1",
                        "name": "exec",
                        "status": "completed",
                        "input": "await tools.exec_command({cmd: \"cargo test\"});"
                    }
                }),
                json!({
                    "type": "response_item",
                    "payload": {
                        "type": "custom_tool_call_output",
                        "call_id": "call-1",
                        "output": [{ "type": "input_text", "text": "tests passed" }]
                    }
                }),
                json!({
                    "type": "event_msg",
                    "payload": {
                        "type": "item_completed",
                        "turn_id": "turn-1",
                        "item": {
                            "type": "CommandExecution",
                            "id": "exec-1",
                            "command": ["/bin/zsh", "-lc", "cargo test"],
                            "status": "completed",
                            "exit_code": 0,
                            "aggregated_output": "tests passed\n"
                        }
                    }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-1" }
                }),
            ],
        );

        let snapshot = extract_tool_calls(path.to_str(), Some("turn-1"));

        assert_eq!(snapshot.tool_call_capture_status, "captured");
        assert_eq!(snapshot.tool_call_count, 2);
        assert!(snapshot
            .tool_calls
            .iter()
            .any(|call| call.get("tool_name").and_then(Value::as_str) == Some("exec")));
        assert!(snapshot.tool_calls.iter().any(|call| {
            call.get("command")
                .and_then(Value::as_array)
                .and_then(|command| command.last())
                .and_then(Value::as_str)
                == Some("cargo test")
        }));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn trim_text_with_stats_tracks_counts_and_supports_unlimited_zero() {
        let truncated = trim_text_with_stats(Some("  你好世界abcdef  "), 4, " [cut]").unwrap();
        assert_eq!(
            truncated,
            TrimmedText {
                text: "你好世界 [cut]".to_string(),
                original_chars: 10,
                stored_chars: 10,
                truncated: true,
            }
        );

        let unlimited = trim_text_with_stats(Some("你好世界abcdef"), 0, " [cut]").unwrap();
        assert_eq!(
            unlimited,
            TrimmedText {
                text: "你好世界abcdef".to_string(),
                original_chars: 10,
                stored_chars: 10,
                truncated: false,
            }
        );
        assert_eq!(
            trim_text(Some("你好世界abcdef"), 0, " [cut]").as_deref(),
            Some("你好世界abcdef")
        );
        assert!(trim_text_with_stats(Some("   "), 10, " [cut]").is_none());
    }

    #[test]
    fn extracts_turn_scoped_multi_user_messages_and_filters_injected_blocks() {
        let path = temp_transcript_path("turn-scoped-user-messages");
        write_jsonl(
            &path,
            &[
                json!({
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-1" }
                }),
                json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": "第一个回合的问题" }]
                    }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-1" }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-2" }
                }),
                json!({
                    "type": "event_msg",
                    "payload": {
                        "type": "user_message",
                        "message": "<subagent_notification>helper done</subagent_notification>"
                    }
                }),
                json!({
                    "type": "event_msg",
                    "payload": {
                        "type": "user_message",
                        "message": "<turn_aborted>interrupted</turn_aborted>"
                    }
                }),
                json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": "第二个回合主指令" }]
                    }
                }),
                json!({
                    "type": "event_msg",
                    "payload": {
                        "type": "user_message",
                        "message": "第二个回合主指令"
                    }
                }),
                json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [
                            { "type": "input_text", "text": "<turn_aborted>ignored</turn_aborted>" },
                            { "type": "input_text", "text": "中途 steer 补充要求" }
                        ]
                    }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-2" }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-3" }
                }),
                json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": "<environment_context>only injected</environment_context>" }]
                    }
                }),
            ],
        );

        let turn1 = extract_turn_user_message(path.to_str(), Some("turn-1")).unwrap();
        assert_eq!(
            turn1,
            TurnUserMessage {
                text: "第一个回合的问题".to_string(),
                message_count: 1,
                turn_scoped: true,
            }
        );

        let turn2 = extract_turn_user_message(path.to_str(), Some("turn-2")).unwrap();
        assert_eq!(
            turn2,
            TurnUserMessage {
                text: "第二个回合主指令\n\n---\n\n中途 steer 补充要求".to_string(),
                message_count: 2,
                turn_scoped: true,
            }
        );

        // Turn 3 has only injected blocks and must not borrow Turn 2's messages.
        assert_eq!(extract_turn_user_message(path.to_str(), Some("turn-3")), None);
        // Unmatched turn_id in a turn-tracked file must return None.
        assert_eq!(
            extract_turn_user_message(path.to_str(), Some("missing-turn")),
            None
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    fn excludes_agents_instruction_envelopes_from_turn_requests() {
        for heading in [
            "# AGENTS.md instructions",
            "# AGENTS.md instructions for /workspace/project",
        ] {
            let instructions =
                format!("{heading}\n\n<INSTRUCTIONS>\nUse offline tests.\n</INSTRUCTIONS>");
            for message_type in ["response_item", "event_msg"] {
                let path = temp_transcript_path("agents-instructions");
                let message = if message_type == "response_item" {
                    json!({
                        "type": "response_item",
                        "payload": {
                            "type": "message", "role": "user",
                            "content": [
                                { "type": "input_text", "text": instructions },
                                { "type": "input_text", "text": "<environment_context>injected</environment_context>" }
                            ]
                        }
                    })
                } else {
                    json!({
                        "type": "event_msg",
                        "payload": { "type": "user_message", "message": instructions }
                    })
                };
                let mut items = vec![
                    json!({
                        "type": "event_msg",
                        "payload": { "type": "task_started", "turn_id": "turn-agents" }
                    }),
                    message,
                ];
                write_jsonl(&path, &items);
                assert_eq!(
                    extract_turn_user_message(path.to_str(), Some("turn-agents")),
                    None
                );
                assert_eq!(latest_user_message(path.to_str()), None);

                items.push(json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message", "role": "user",
                        "content": [{ "type": "input_text", "text": "你看下最新提交改动合理吗" }]
                    }
                }));
                write_jsonl(&path, &items);
                assert_eq!(
                    extract_turn_user_message(path.to_str(), Some("turn-agents")),
                    Some(TurnUserMessage {
                        text: "你看下最新提交改动合理吗".to_string(),
                        message_count: 1,
                        turn_scoped: true,
                    })
                );
                let _ = fs::remove_file(path);
            }
        }
    }

    #[test]
    fn preserves_user_requests_discussing_agents_instructions() {
        for text in [
            "请修改 AGENTS.md 的测试约定",
            "# AGENTS.md instructions\n请解释这个标题的含义",
            "# AGENTS.md instructions 怎么写？",
        ] {
            let content = json!({
                "type": "response_item",
                "payload": {
                    "type": "message", "role": "user",
                    "content": [{ "type": "input_text", "text": text }]
                }
            })
            .to_string();
            let captured = super::extract_turn_user_message_from_content(&content, None).unwrap();
            assert_eq!(captured.text, text);
            assert_eq!(captured.message_count, 1);
        }
    }

    #[test]
    fn extract_turn_user_message_falls_back_when_turn_id_absent_or_legacy() {
        let path = temp_transcript_path("turn-fallback");
        write_jsonl(
            &path,
            &[
                json!({
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-1" }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "user_message", "message": "首轮消息" }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-1" }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-2" }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "user_message", "message": "最新轮消息1" }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "user_message", "message": "最新轮消息2" }
                }),
            ],
        );

        let latest = extract_turn_user_message(path.to_str(), None).unwrap();
        assert_eq!(
            latest,
            TurnUserMessage {
                text: "最新轮消息1\n\n---\n\n最新轮消息2".to_string(),
                message_count: 2,
                turn_scoped: false,
            }
        );
        assert_eq!(
            latest_user_message(path.to_str()).as_deref(),
            Some("最新轮消息1\n\n---\n\n最新轮消息2")
        );
        let _ = fs::remove_file(path);

        let legacy_path = temp_transcript_path("legacy-no-task-started");
        write_jsonl(
            &legacy_path,
            &[
                json!({
                    "type": "event_msg",
                    "payload": { "type": "user_message", "message": "旧版第一条" }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "user_message", "message": "旧版第二条" }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "user_message", "message": "<turn_aborted>ignored</turn_aborted>" }
                }),
            ],
        );
        let legacy = extract_turn_user_message(legacy_path.to_str(), Some("turn-x")).unwrap();
        assert_eq!(
            legacy,
            TurnUserMessage {
                text: "旧版第二条".to_string(),
                message_count: 1,
                turn_scoped: false,
            }
        );
        let _ = fs::remove_file(legacy_path);
    }

    #[test]
    fn extracts_codex_model_and_turn_aborted_state() {
        let path = temp_transcript_path("model-and-abort");
        write_jsonl(
            &path,
            &[
                json!({
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-1" }
                }),
                json!({
                    "type": "turn_context",
                    "payload": { "turn_id": "turn-1", "model": "gpt-5.3-codex" }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-1" }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-2" }
                }),
                json!({
                    "type": "turn_context",
                    "payload": { "model": "gpt-5.4" }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "turn_aborted", "turn_id": "turn-2", "reason": "interrupted" }
                }),
            ],
        );

        assert_eq!(
            extract_codex_model(path.to_str(), Some("turn-1")).as_deref(),
            Some("gpt-5.3-codex")
        );
        assert_eq!(
            extract_codex_model(path.to_str(), Some("turn-2")).as_deref(),
            Some("gpt-5.4")
        );
        assert_eq!(
            extract_codex_model(path.to_str(), None).as_deref(),
            Some("gpt-5.4")
        );

        assert!(!was_codex_turn_aborted(path.to_str(), Some("turn-1")));
        assert!(was_codex_turn_aborted(path.to_str(), Some("turn-2")));
        assert!(was_codex_turn_aborted(path.to_str(), None));
        assert!(!was_codex_turn_aborted(path.to_str(), Some("turn-missing")));

        let _ = fs::remove_file(path);
    }

    #[test]
    fn truncates_tool_commands_previews_and_tags_call_kinds() {
        let path = temp_transcript_path("tool-hygiene");
        let long_cmd = "x".repeat(120);
        let long_args = "a".repeat(120);
        let long_output = "o".repeat(120);

        write_jsonl(
            &path,
            &[
                json!({
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-1" }
                }),
                json!({
                    "type": "response_item",
                    "payload": {
                        "type": "custom_tool_call",
                        "call_id": "call-exec-wrapper",
                        "name": "exec",
                        "status": "completed",
                        "input": long_args
                    }
                }),
                json!({
                    "type": "response_item",
                    "payload": {
                        "type": "custom_tool_call_output",
                        "call_id": "call-exec-wrapper",
                        "output": long_output
                    }
                }),
                json!({
                    "type": "event_msg",
                    "payload": {
                        "type": "item_completed",
                        "turn_id": "turn-1",
                        "item": {
                            "type": "CommandExecution",
                            "id": "cmd-1",
                            "command": ["/bin/bash", "-lc", long_cmd],
                            "parsed_cmd": [{ "type": "unknown", "cmd": long_cmd }],
                            "status": "completed",
                            "exit_code": 0,
                            "aggregated_output": "short output"
                        }
                    }
                }),
                json!({
                    "type": "response_item",
                    "payload": {
                        "type": "function_call",
                        "call_id": "call-plain",
                        "name": "read_file",
                        "arguments": "{\"path\":\"README.md\"}"
                    }
                }),
                json!({
                    "type": "response_item",
                    "payload": {
                        "type": "function_call_output",
                        "call_id": "call-plain",
                        "output": "ok"
                    }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-1" }
                }),
            ],
        );

        let snapshot = extract_tool_calls_with_limits(path.to_str(), Some("turn-1"), 64, 40, 40, 40);
        assert_eq!(snapshot.tool_call_count, 3);
        assert_eq!(snapshot.tool_calls.len(), 3);
        assert_eq!(count_truncated_tool_call_previews(&snapshot.tool_calls), 2);

        let wrapper = &snapshot.tool_calls[0];
        assert_eq!(wrapper["call_kind"], json!("code_exec_wrapper"));
        assert_eq!(wrapper["arguments_truncated"], json!(true));
        assert_eq!(wrapper["output_truncated"], json!(true));
        // Ensure output_preview was not double-truncated.
        let out_str = wrapper["output_preview"].as_str().unwrap();
        assert_eq!(
            out_str.matches("[truncated tool output by codex stop hook]").count(),
            1
        );

        let shell = &snapshot.tool_calls[1];
        assert_eq!(shell["call_kind"], json!("shell_command"));
        assert_eq!(shell["command_truncated"], json!(true));
        assert!(shell["command"][2]
            .as_str()
            .unwrap()
            .ends_with("[truncated tool command by codex stop hook]"));
        assert!(shell["parsed_cmd"][0]["cmd"]
            .as_str()
            .unwrap()
            .ends_with("[truncated tool command by codex stop hook]"));
        assert!(shell.get("output_truncated").is_none());

        let plain = &snapshot.tool_calls[2];
        assert_eq!(plain["call_kind"], json!("tool_call"));
        assert!(plain.get("arguments_truncated").is_none());
        assert!(plain.get("output_truncated").is_none());

        // Unlimited command/arg/output limit (0) produces 0 truncated previews.
        let unlimited = extract_tool_calls_with_limits(path.to_str(), Some("turn-1"), 64, 0, 0, 0);
        assert_eq!(count_truncated_tool_call_previews(&unlimited.tool_calls), 0);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn truncates_exec_command_end_string_command_and_output() {
        let path = temp_transcript_path("exec-command-end-hygiene");
        let long_cmd = "cat <<'EOF'\n".to_string() + &"b".repeat(120);
        let long_out = "r".repeat(120);

        write_jsonl(
            &path,
            &[
                json!({
                    "type": "event_msg",
                    "payload": { "type": "task_started", "turn_id": "turn-1" }
                }),
                json!({
                    "type": "event_msg",
                    "payload": {
                        "type": "exec_command_end",
                        "call_id": "exec-end-1",
                        "command": long_cmd,
                        "parsed_cmd": [{ "cmd": long_cmd }],
                        "status": "completed",
                        "exit_code": 0,
                        "aggregated_output": long_out
                    }
                }),
                json!({
                    "type": "event_msg",
                    "payload": { "type": "task_complete", "turn_id": "turn-1" }
                }),
            ],
        );

        let snapshot = extract_tool_calls_with_limits(path.to_str(), Some("turn-1"), 64, 30, 30, 30);
        assert_eq!(snapshot.tool_call_count, 1);
        assert_eq!(count_truncated_tool_call_previews(&snapshot.tool_calls), 1);
        let entry = &snapshot.tool_calls[0];
        assert_eq!(entry["call_kind"], json!("shell_command"));
        assert_eq!(entry["command_truncated"], json!(true));
        assert_eq!(entry["output_truncated"], json!(true));
        assert!(entry["command"]
            .as_str()
            .unwrap()
            .ends_with("[truncated tool command by codex stop hook]"));
        assert!(entry["parsed_cmd"][0]["cmd"]
            .as_str()
            .unwrap()
            .ends_with("[truncated tool command by codex stop hook]"));
        assert!(entry["output_preview"]
            .as_str()
            .unwrap()
            .ends_with("[truncated tool output by codex stop hook]"));

        let _ = fs::remove_file(path);
    }
}
