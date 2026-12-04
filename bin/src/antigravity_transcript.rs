use std::{
    collections::{HashMap, VecDeque},
    env, fs,
    path::{Path, PathBuf},
};

use serde_json::{json, Map, Value};

use crate::{
    config::{
        max_tool_arguments_chars, max_tool_calls, max_tool_command_chars, max_tool_output_chars,
    },
    models::{AntigravityTurnSnapshot, ToolCallSnapshot},
    runtime::normalize_workspace_path,
    transcript::{trim_json_value_with_stats, trim_text, trim_text_with_stats},
    turn_timing::parse_timestamp,
};

#[derive(Debug, Clone)]
pub(crate) struct DetailedAntigravityTurn {
    pub(crate) snapshot: AntigravityTurnSnapshot,
    pub(crate) request_from_delegation: bool,
}

pub(crate) fn clean_user_input(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(after_open) = trimmed.strip_prefix("<USER_REQUEST>") {
        let inner = extract_before_user_request_close(after_open);
        return trim_text(Some(inner), usize::MAX, "");
    }

    if let Some((before_meta, _)) = trimmed.split_once("<ADDITIONAL_METADATA>") {
        return trim_text(Some(before_meta), usize::MAX, "");
    }

    if let Some((before_settings, _)) = trimmed.split_once("<USER_SETTINGS_CHANGE>") {
        return trim_text(Some(before_settings), usize::MAX, "");
    }

    Some(trimmed.to_string())
}

fn extract_before_user_request_close(after_open: &str) -> &str {
    for boundary in [
        "</USER_REQUEST>\n<ADDITIONAL_METADATA>",
        "</USER_REQUEST>\r\n<ADDITIONAL_METADATA>",
        "</USER_REQUEST>\n<USER_SETTINGS_CHANGE>",
        "</USER_REQUEST>\r\n<USER_SETTINGS_CHANGE>",
    ] {
        if let Some((inner, _)) = after_open.split_once(boundary) {
            return inner;
        }
    }

    if let Some((inner, _)) = after_open.rsplit_once("</USER_REQUEST>") {
        return inner;
    }

    after_open
}

pub(crate) fn resolve_antigravity_transcript_path(
    transcript_path: Option<&str>,
    artifact_dir: Option<&str>,
    conversation_id: Option<&str>,
) -> Option<String> {
    let normalized_transcript = transcript_path.and_then(normalize_workspace_path);
    if let Some(ref raw_path) = normalized_transcript {
        let preferred = prefer_full_transcript(Path::new(raw_path));
        if preferred.is_file() {
            return Some(preferred.to_string_lossy().into_owned());
        }
    }

    if let Some(artifact_dir) = artifact_dir.and_then(normalize_workspace_path) {
        let artifact_path = Path::new(&artifact_dir);
        if let Some(found) = find_logs_in_brain_dir(artifact_path) {
            return Some(found.to_string_lossy().into_owned());
        }
        if let Some(parent) = artifact_path.parent() {
            if let Some(found) = find_logs_in_brain_dir(parent) {
                return Some(found.to_string_lossy().into_owned());
            }
        }
    }

    if let Some(conversation_id) = conversation_id.map(str::trim).filter(|id| !id.is_empty()) {
        if let Ok(home) = env::var("HOME") {
            let gemini_root = PathBuf::from(home).join(".gemini");
            for product_dir in ["antigravity", "antigravity-cli", "antigravity-ide"] {
                let brain_dir = gemini_root.join(product_dir).join("brain").join(conversation_id);
                if let Some(found) = find_logs_in_brain_dir(&brain_dir) {
                    return Some(found.to_string_lossy().into_owned());
                }
            }
        }
    }

    normalized_transcript
}

fn prefer_full_transcript(path: &Path) -> PathBuf {
    if path.file_name().and_then(|name| name.to_str()) == Some("transcript.jsonl") {
        let full_path = path.with_file_name("transcript_full.jsonl");
        if full_path.is_file() {
            return full_path;
        }
    }
    path.to_path_buf()
}

fn find_logs_in_brain_dir(brain_dir: &Path) -> Option<PathBuf> {
    let logs_dir = brain_dir.join(".system_generated/logs");
    for filename in ["transcript_full.jsonl", "transcript.jsonl"] {
        let candidate = logs_dir.join(filename);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[allow(dead_code)]
pub(crate) fn extract_antigravity_turn(transcript_path: Option<&str>) -> AntigravityTurnSnapshot {
    extract_antigravity_turn_detailed(transcript_path).snapshot
}

pub(crate) fn extract_antigravity_turn_detailed(
    transcript_path: Option<&str>,
) -> DetailedAntigravityTurn {
    extract_antigravity_turn_detailed_with_limits(
        transcript_path,
        max_tool_command_chars(),
        max_tool_arguments_chars(),
        max_tool_output_chars(),
        max_tool_calls(),
    )
}

fn extract_antigravity_turn_detailed_with_limits(
    transcript_path: Option<&str>,
    tool_command_limit: usize,
    tool_arguments_limit: usize,
    tool_output_limit: usize,
    tool_calls_limit: usize,
) -> DetailedAntigravityTurn {
    let Some(transcript_path) = transcript_path else {
        return DetailedAntigravityTurn {
            snapshot: AntigravityTurnSnapshot {
                request_started_at: None,
                latest_user_message: None,
                latest_response_text: None,
                tool_call_snapshot: ToolCallSnapshot {
                    tool_calls: Vec::new(),
                    tool_call_count: 0,
                    tool_call_capture_status: "missing_transcript_path",
                },
            },
            request_from_delegation: false,
        };
    };

    let path = Path::new(transcript_path);
    let Ok(content) = fs::read_to_string(path) else {
        return DetailedAntigravityTurn {
            snapshot: AntigravityTurnSnapshot {
                request_started_at: None,
                latest_user_message: None,
                latest_response_text: None,
                tool_call_snapshot: ToolCallSnapshot {
                    tool_calls: Vec::new(),
                    tool_call_count: 0,
                    tool_call_capture_status: "missing_transcript_file",
                },
            },
            request_from_delegation: false,
        };
    };

    let mut parsed_steps: Vec<(usize, Option<i64>, Value)> = Vec::new();
    for (line_idx, line) in content.lines().enumerate() {
        let Ok(item) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let step_index = item.get("step_index").and_then(Value::as_i64);
        parsed_steps.push((line_idx, step_index, item));
    }

    parsed_steps.sort_by_key(|(line_idx, step_index, _)| {
        (step_index.unwrap_or(*line_idx as i64), *line_idx)
    });

    let mut last_user_pos: Option<usize> = None;
    let mut latest_user_message: Option<String> = None;
    let mut request_started_at = None;
    let mut request_from_delegation = false;

    for (pos, (_, _, item)) in parsed_steps.iter().enumerate() {
        if is_user_input_step(item) {
            if let Some(cleaned) = clean_user_input(item.get("content").and_then(Value::as_str)) {
                latest_user_message = Some(cleaned);
            }
            last_user_pos = Some(pos);
            request_started_at = parse_timestamp(item.get("created_at"));
        }
    }

    if last_user_pos.is_none() {
        let mut delegation_parts: Vec<String> = Vec::new();
        let mut delegation_last_pos: Option<usize> = None;
        let mut delegation_started_at = None;

        for (pos, (_, _, item)) in parsed_steps.iter().enumerate() {
            if !is_system_message_step(item) {
                break;
            }
            if let Some(delegation_prompt) = extract_initial_delegation_prompt(item) {
                if delegation_started_at.is_none() {
                    delegation_started_at = parse_timestamp(item.get("created_at"));
                }
                if delegation_parts.last() != Some(&delegation_prompt) {
                    delegation_parts.push(delegation_prompt);
                }
                delegation_last_pos = Some(pos);
            }
        }

        if let Some(pos) = delegation_last_pos {
            latest_user_message = Some(delegation_parts.join("\n\n---\n\n"));
            last_user_pos = Some(pos);
            request_started_at = delegation_started_at;
            request_from_delegation = true;
        }
    }

    let turn_slice = match last_user_pos {
        Some(pos) if pos < parsed_steps.len() => &parsed_steps[pos + 1..],
        _ => &parsed_steps[..],
    };

    let mut latest_response_text: Option<String> = None;
    let mut tool_calls: Vec<Map<String, Value>> = Vec::new();
    let mut pending_indices: VecDeque<usize> = VecDeque::new();
    let mut background_task_indices: HashMap<String, usize> = HashMap::new();

    for (line_idx, step_index, item) in turn_slice {
        let source = item
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let step_type = item
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let status = item.get("status").and_then(Value::as_str);
        let step_id = step_index.unwrap_or(*line_idx as i64);

        if source == "MODEL" && step_type == "PLANNER_RESPONSE" {
            if let Some(calls) = item.get("tool_calls").and_then(Value::as_array) {
                for (call_idx, call) in calls.iter().enumerate() {
                    let tool_name = call
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or("unknown_tool");
                    let mut entry = Map::new();
                    entry.insert(
                        "call_id".to_string(),
                        Value::String(format!("step_{step_id}_{call_idx}")),
                    );
                    entry.insert(
                        "tool_name".to_string(),
                        Value::String(tool_name.to_string()),
                    );
                    if let Some(status_str) = status {
                        entry.insert("status".to_string(), Value::String(status_str.to_string()));
                    }
                    if let Some(args) = call.get("args") {
                        if let Some(cmd_line) = extract_command_line(args) {
                            if let Some(capped_cmd) = trim_text_with_stats(
                                Some(&cmd_line),
                                tool_command_limit,
                                "\n\n[truncated tool command by antigravity stop hook]",
                            ) {
                                entry.insert("command".to_string(), json!([capped_cmd.text]));
                                if capped_cmd.truncated {
                                    entry
                                        .insert("command_truncated".to_string(), Value::Bool(true));
                                }
                            }
                        }
                        if let Some(arguments_preview) = trim_json_value_with_stats(
                            args,
                            tool_arguments_limit,
                            "\n\n[truncated tool arguments by antigravity stop hook]",
                        ) {
                            entry.insert(
                                "arguments_preview".to_string(),
                                Value::String(arguments_preview.text),
                            );
                            if arguments_preview.truncated {
                                entry.insert("arguments_truncated".to_string(), Value::Bool(true));
                            }
                        }
                    }
                    let idx = tool_calls.len();
                    tool_calls.push(entry);
                    pending_indices.push_back(idx);
                }
            }

            if let Some(text) = trim_text(
                item.get("content").and_then(Value::as_str),
                usize::MAX,
                "",
            ) {
                latest_response_text = Some(text);
            }
            continue;
        }

        if source == "SYSTEM" && step_type == "SYSTEM_MESSAGE" {
            if let Some((task_id, result_body)) =
                parse_background_task_completion(item.get("content").and_then(Value::as_str))
            {
                if let Some(&call_idx) = background_task_indices.get(&task_id) {
                    if let Some(entry) = tool_calls.get_mut(call_idx) {
                        let (cleaned_output, exit_code) = clean_step_output(Some(&result_body));
                        let resolved_status = match exit_code {
                            Some(code) if code != 0 => "ERROR",
                            _ => "DONE",
                        };
                        entry.insert(
                            "status".to_string(),
                            Value::String(resolved_status.to_string()),
                        );
                        if let Some(code) = exit_code {
                            entry.insert("exit_code".to_string(), json!(code));
                        }
                        if let Some(preview) = trim_text_with_stats(
                            cleaned_output.as_deref(),
                            tool_output_limit,
                            "\n\n[truncated tool output by antigravity stop hook]",
                        ) {
                            entry.insert("output_preview".to_string(), Value::String(preview.text));
                            if preview.truncated {
                                entry.insert("output_truncated".to_string(), Value::Bool(true));
                            } else {
                                entry.remove("output_truncated");
                            }
                        }
                    }
                }
            }
            continue;
        }

        let is_model_tool_result = source == "MODEL" && step_type != "PLANNER_RESPONSE";
        let is_system_tool_error = source == "SYSTEM" && step_type == "ERROR_MESSAGE";
        if !is_model_tool_result && !is_system_tool_error {
            continue;
        }

        let raw_output = item
            .get("content")
            .and_then(Value::as_str)
            .or_else(|| item.get("error").and_then(Value::as_str));
        let (cleaned_output, exit_code) = clean_step_output(raw_output);
        let output_preview = trim_text_with_stats(
            cleaned_output.as_deref(),
            tool_output_limit,
            "\n\n[truncated tool output by antigravity stop hook]",
        );

        if let Some(pending_idx) = pending_indices.pop_front() {
            if let Some(task_id) = parse_background_task_id(raw_output) {
                background_task_indices.insert(task_id, pending_idx);
            }
            if let Some(entry) = tool_calls.get_mut(pending_idx) {
                if is_system_tool_error {
                    entry.insert("status".to_string(), Value::String("error".to_string()));
                } else if let Some(status_str) = status {
                    entry.insert("status".to_string(), Value::String(status_str.to_string()));
                }
                if let Some(code) = exit_code {
                    entry.insert("exit_code".to_string(), json!(code));
                }
                if let Some(preview) = output_preview {
                    entry.insert("output_preview".to_string(), Value::String(preview.text));
                    if preview.truncated {
                        entry.insert("output_truncated".to_string(), Value::Bool(true));
                    }
                }
            }
        } else if is_model_tool_result && step_type != "GENERIC" {
            let mut entry = Map::new();
            entry.insert(
                "call_id".to_string(),
                Value::String(format!("step_{step_id}_0")),
            );
            entry.insert(
                "tool_name".to_string(),
                Value::String(step_type.to_ascii_lowercase()),
            );
            if let Some(status_str) = status {
                entry.insert("status".to_string(), Value::String(status_str.to_string()));
            }
            if let Some(code) = exit_code {
                entry.insert("exit_code".to_string(), json!(code));
            }
            if let Some(preview) = output_preview {
                entry.insert("output_preview".to_string(), Value::String(preview.text));
                if preview.truncated {
                    entry.insert("output_truncated".to_string(), Value::Bool(true));
                }
            }
            tool_calls.push(entry);
        }
    }

    let total_tool_call_count = tool_calls.len();
    let capped_tool_calls = tool_calls
        .into_iter()
        .take(tool_calls_limit)
        .map(Value::Object)
        .collect::<Vec<_>>();
    let tool_call_capture_status = if total_tool_call_count == 0 {
        "no_tool_calls"
    } else if total_tool_call_count > tool_calls_limit {
        "captured_truncated"
    } else {
        "captured"
    };

    DetailedAntigravityTurn {
        snapshot: AntigravityTurnSnapshot {
            request_started_at,
            latest_user_message,
            latest_response_text,
            tool_call_snapshot: ToolCallSnapshot {
                tool_calls: capped_tool_calls,
                tool_call_count: total_tool_call_count,
                tool_call_capture_status,
            },
        },
        request_from_delegation,
    }
}

fn is_user_input_step(item: &Value) -> bool {
    item.get("source").and_then(Value::as_str) == Some("USER_EXPLICIT")
        || item.get("type").and_then(Value::as_str) == Some("USER_INPUT")
}

fn is_system_message_step(item: &Value) -> bool {
    item.get("source").and_then(Value::as_str) == Some("SYSTEM")
        && item.get("type").and_then(Value::as_str) == Some("SYSTEM_MESSAGE")
}

fn extract_initial_delegation_prompt(item: &Value) -> Option<String> {
    if !is_system_message_step(item) {
        return None;
    }

    let raw_content = item.get("content").and_then(Value::as_str);
    if parse_background_task_completion(raw_content).is_some() {
        return None;
    }

    let cleaned = clean_delegation_system_message(raw_content)?;
    if is_swarm_board_nudge(&cleaned) {
        return None;
    }

    Some(cleaned)
}

fn is_swarm_board_nudge(cleaned: &str) -> bool {
    let trimmed = cleaned.trim();
    trimmed.starts_with("[swarm] new board message")
        || trimmed.starts_with("[board] the latest message is")
}

fn clean_delegation_system_message(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }

    let unwrapped = unwrap_system_message_tags(trimmed).trim();
    if unwrapped.is_empty() {
        return None;
    }

    let without_envelope = strip_message_envelope_prefix(unwrapped);
    clean_user_input(Some(without_envelope))
}

fn unwrap_system_message_tags(text: &str) -> &str {
    let after_open = if let Some(after) = text.strip_prefix("<SYSTEM_MESSAGE>") {
        Some(after)
    } else if text.starts_with("The following is a <SYSTEM_MESSAGE>") {
        text.split_once("\n<SYSTEM_MESSAGE>")
            .map(|(_, after)| after)
    } else {
        None
    };

    match after_open {
        Some(after) => extract_before_system_message_close(after),
        None => text,
    }
}

fn extract_before_system_message_close(after_open: &str) -> &str {
    if let Some((inner, _)) = after_open.rsplit_once("</SYSTEM_MESSAGE>") {
        return inner;
    }
    after_open
}

fn strip_message_envelope_prefix(text: &str) -> &str {
    let trimmed = text.trim_start();
    let Some(after_tag) = trimmed.strip_prefix("[Message]") else {
        return trimmed;
    };
    if !after_tag.starts_with(char::is_whitespace) {
        return trimmed;
    }
    let first_line_end = trimmed.find('\n').unwrap_or(trimmed.len());
    let first_line = &trimmed[..first_line_end];
    if let Some(content_pos) = first_line.find(" content=") {
        let value_start = content_pos + " content=".len();
        return &trimmed[value_start..];
    }
    trimmed
}

fn extract_command_line(args: &Value) -> Option<String> {
    let object = args.as_object()?;
    for key in ["CommandLine", "commandLine", "command", "cmd"] {
        if let Some(cmd) = object.get(key).and_then(Value::as_str) {
            let trimmed = cmd.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn clean_step_output(raw_output: Option<&str>) -> (Option<String>, Option<i64>) {
    let Some(raw) = raw_output else {
        return (None, None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, None);
    }

    let mut exit_code = None;
    let mut body_lines = Vec::new();
    let mut in_header = true;

    for line in trimmed.lines() {
        let stripped = line.trim();
        if in_header
            && (stripped.starts_with("Created At:")
                || stripped.starts_with("Completed At:")
                || stripped.is_empty())
        {
            continue;
        }
        in_header = false;
        if exit_code.is_none() {
            exit_code = parse_exit_code_line(stripped);
        }
        body_lines.push(line);
    }

    let cleaned = body_lines.join("\n").trim().to_string();
    if cleaned.is_empty() {
        (Some(trimmed.to_string()), exit_code)
    } else {
        (Some(cleaned), exit_code)
    }
}

fn parse_exit_code_line(line: &str) -> Option<i64> {
    for prefix in ["The command exited with code ", "Command exited with code "] {
        if let Some(rest) = line.strip_prefix(prefix) {
            let digits = rest.trim_end_matches('.');
            if let Ok(code) = digits.trim().parse::<i64>() {
                return Some(code);
            }
        }
    }
    None
}

fn parse_background_task_id(raw_output: Option<&str>) -> Option<String> {
    let raw = raw_output?;
    let marker = "Tool is running as a background task with task id: ";
    for line in raw.lines() {
        if let Some(rest) = line.trim().strip_prefix(marker) {
            let task_id = rest.trim();
            if !task_id.is_empty() {
                return Some(task_id.to_string());
            }
        }
    }
    None
}

fn parse_background_task_completion(raw_content: Option<&str>) -> Option<(String, String)> {
    let raw = raw_content?;
    let prefix = "Task id \"";
    let (_, after_prefix) = raw.split_once(prefix)?;
    let (task_id, after_id) = after_prefix.split_once("\" finished with result:")?;
    let body = after_id
        .strip_suffix("</SYSTEM_MESSAGE>")
        .unwrap_or(after_id)
        .trim();
    if task_id.trim().is_empty() {
        return None;
    }
    Some((task_id.trim().to_string(), body.to_string()))
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use serde_json::{json, Value};

    use super::{
        clean_user_input, extract_antigravity_turn, extract_antigravity_turn_detailed,
        extract_antigravity_turn_detailed_with_limits, resolve_antigravity_transcript_path,
    };
    use crate::transcript::count_truncated_tool_call_previews;

    fn temp_dir(name: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        dir.push(format!(
            "shrimp-memory-ag-test-{name}-{}-{}",
            std::process::id(),
            crate::runtime::now_epoch_ms()
        ));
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
    fn cleans_wrapped_antigravity_user_request() {
        let raw = "<USER_REQUEST>\n帮我给 bin 加上 antigravity hook 支持\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-11-04T13:00:00+08:00.\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nThe user changed setting 'Model Selection'.\n</USER_SETTINGS_CHANGE>";
        assert_eq!(
            clean_user_input(Some(raw)).as_deref(),
            Some("帮我给 bin 加上 antigravity hook 支持")
        );
    }

    #[test]
    fn prefers_sibling_transcript_full_jsonl() {
        let dir = temp_dir("prefer-full");
        let short_path = dir.join("transcript.jsonl");
        let full_path = dir.join("transcript_full.jsonl");
        fs::write(&short_path, "{}\n").unwrap();
        fs::write(&full_path, "{}\n").unwrap();

        let resolved =
            resolve_antigravity_transcript_path(short_path.to_str(), None, None).unwrap();
        assert_eq!(resolved, full_path.to_string_lossy());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn extracts_latest_turn_messages_and_tool_calls_in_step_order() {
        let dir = temp_dir("extract-turn");
        let path = dir.join("transcript_full.jsonl");
        write_jsonl(
            &path,
            &[
                json!({
                    "step_index": 0,
                    "source": "USER_EXPLICIT",
                    "type": "USER_INPUT",
                    "status": "DONE",
                    "content": "<USER_REQUEST>\n旧的一轮提问\n</USER_REQUEST>",
                    "created_at": "2026-11-04T12:00:00+08:00"
                }),
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "旧的一轮回答"
                }),
                json!({
                    "step_index": 2,
                    "source": "USER_EXPLICIT",
                    "type": "USER_INPUT",
                    "status": "DONE",
                    "content": "<USER_REQUEST>\n新的一轮：检查 cargo test\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\ntime\n</ADDITIONAL_METADATA>",
                    "created_at": "2026-11-04T13:00:00+08:00"
                }),
                json!({
                    "step_index": 4,
                    "source": "MODEL",
                    "type": "GENERIC",
                    "status": "DONE",
                    "content": "Created At: 2026-11-04T13:00:01+08:00\nCompleted At: 2026-11-04T13:00:02+08:00\n\nThe command exited with code 0.\nOutput:\ntest result: ok."
                }),
                json!({
                    "step_index": 3,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "",
                    "tool_calls": [
                        {
                            "name": "run_command",
                            "args": {
                                "CommandLine": "cargo test -p shrimp-memory-bin",
                                "Cwd": "/tmp"
                            }
                        }
                    ]
                }),
                json!({
                    "step_index": 5,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "测试已全部通过。"
                }),
            ],
        );

        let turn = extract_antigravity_turn(path.to_str());
        assert_eq!(
            turn.latest_user_message.as_deref(),
            Some("新的一轮：检查 cargo test")
        );
        assert_eq!(turn.latest_response_text.as_deref(), Some("测试已全部通过。"));
        assert_eq!(
            turn.request_started_at.unwrap().to_rfc3339(),
            "2026-11-04T05:00:00+00:00"
        );
        assert_eq!(turn.tool_call_snapshot.tool_call_capture_status, "captured");
        assert_eq!(turn.tool_call_snapshot.tool_call_count, 1);

        let call = &turn.tool_call_snapshot.tool_calls[0];
        assert_eq!(call.get("tool_name").and_then(Value::as_str), Some("run_command"));
        assert_eq!(call.get("exit_code").and_then(Value::as_i64), Some(0));
        assert!(call
            .get("output_preview")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .contains("test result: ok."));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn latest_request_without_timestamp_does_not_reuse_previous_start() {
        let dir = temp_dir("missing-start");
        let path = dir.join("transcript_full.jsonl");
        write_jsonl(
            &path,
            &[
                json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT",
                    "created_at": "2026-11-04T12:00:00+08:00", "content": "old"}),
                json!({"step_index": 1, "source": "USER_EXPLICIT", "type": "USER_INPUT",
                    "content": "new"}),
            ],
        );
        let turn = extract_antigravity_turn(path.to_str());
        assert_eq!(turn.latest_user_message.as_deref(), Some("new"));
        assert!(turn.request_started_at.is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn reconciles_background_task_output_from_system_message() {
        let dir = temp_dir("bg-task");
        let path = dir.join("transcript_full.jsonl");
        write_jsonl(
            &path,
            &[
                json!({
                    "step_index": 0,
                    "source": "USER_EXPLICIT",
                    "type": "USER_INPUT",
                    "status": "DONE",
                    "content": "<USER_REQUEST>\n召回最近记录\n</USER_REQUEST>"
                }),
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "正在拉取，请稍候。",
                    "tool_calls": [
                        {
                            "name": "run_command",
                            "args": { "CommandLine": "python3 fetch.py" }
                        }
                    ]
                }),
                json!({
                    "step_index": 2,
                    "source": "MODEL",
                    "type": "GENERIC",
                    "status": "RUNNING",
                    "content": "Created At: 2026-11-04T16:54:36+08:00\nTool is running as a background task with task id: conv-1/task-2\nTask Description: python3 fetch.py"
                }),
                json!({
                    "step_index": 3,
                    "source": "SYSTEM",
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": "<SYSTEM_MESSAGE>\n[Message] sender=conv-1/task-2 content=Task id \"conv-1/task-2\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nOK: saved 40 runs\n</SYSTEM_MESSAGE>"
                }),
                json!({
                    "step_index": 4,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "已召回完整 40 条项目执行记录与总结。"
                }),
            ],
        );

        let turn = extract_antigravity_turn(path.to_str());
        assert_eq!(
            turn.latest_response_text.as_deref(),
            Some("已召回完整 40 条项目执行记录与总结。")
        );
        let call = &turn.tool_call_snapshot.tool_calls[0];
        assert_eq!(call.get("status").and_then(Value::as_str), Some("DONE"));
        assert_eq!(call.get("exit_code").and_then(Value::as_i64), Some(0));
        assert!(call
            .get("output_preview")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .contains("OK: saved 40 runs"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn captures_step_zero_subagent_delegation_system_message() {
        let dir = temp_dir("subagent-delegation");
        let path = dir.join("transcript_full.jsonl");
        write_jsonl(
            &path,
            &[
                json!({
                    "step_index": 0,
                    "source": "SYSTEM",
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "created_at": "2026-12-01T08:30:31Z",
                    "content": "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-01T08:30:31Z sender=parent-conv-001 priority=MESSAGE_PRIORITY_HIGH content=分析 subagent transcript 并修复遗漏的 delegation 采集\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-01T16:30:31+08:00.\n</ADDITIONAL_METADATA>\n</SYSTEM_MESSAGE>"
                }),
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "",
                    "tool_calls": [
                        {
                            "name": "run_command",
                            "args": { "CommandLine": "cargo test --offline -p shrimp-memory-bin" }
                        }
                    ]
                }),
                json!({
                    "step_index": 2,
                    "source": "MODEL",
                    "type": "GENERIC",
                    "status": "DONE",
                    "content": "Created At: 2026-12-01T16:30:35+08:00\nCompleted At: 2026-12-01T16:30:36+08:00\n\nCommand exited with code 0.\n\nCommand output:\ntest result: ok."
                }),
                json!({
                    "step_index": 3,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "已完成子代理委派任务并验证测试通过。"
                }),
            ],
        );

        let detailed = extract_antigravity_turn_detailed(path.to_str());
        assert!(detailed.request_from_delegation);
        assert_eq!(
            detailed.snapshot.latest_user_message.as_deref(),
            Some("分析 subagent transcript 并修复遗漏的 delegation 采集")
        );
        assert_eq!(
            detailed.snapshot.request_started_at.unwrap().to_rfc3339(),
            "2026-12-01T08:30:31+00:00"
        );
        assert_eq!(
            detailed.snapshot.latest_response_text.as_deref(),
            Some("已完成子代理委派任务并验证测试通过。")
        );
        assert_eq!(detailed.snapshot.tool_call_snapshot.tool_call_count, 1);
        assert_eq!(
            detailed.snapshot.tool_call_snapshot.tool_calls[0]
                .get("exit_code")
                .and_then(Value::as_i64),
            Some(0)
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn captures_plain_wrapped_step_zero_delegation_prompt() {
        let dir = temp_dir("subagent-delegation-plain");
        let path = dir.join("transcript_full.jsonl");
        write_jsonl(
            &path,
            &[
                json!({
                    "step_index": 0,
                    "source": "SYSTEM",
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": "<SYSTEM_MESSAGE>\nInspect bin/src/antigravity_transcript.rs for edge cases\n</SYSTEM_MESSAGE>\n<USER_SETTINGS_CHANGE>\nmodel changed\n</USER_SETTINGS_CHANGE>"
                }),
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "Checked all edge cases."
                }),
            ],
        );

        let detailed = extract_antigravity_turn_detailed(path.to_str());
        assert!(detailed.request_from_delegation);
        assert_eq!(
            detailed.snapshot.latest_user_message.as_deref(),
            Some("Inspect bin/src/antigravity_transcript.rs for edge cases")
        );
        assert_eq!(
            detailed.snapshot.latest_response_text.as_deref(),
            Some("Checked all edge cases.")
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn does_not_capture_background_task_only_system_message() {
        let dir = temp_dir("bg-only-system");
        let path = dir.join("transcript_full.jsonl");
        write_jsonl(
            &path,
            &[
                json!({
                    "step_index": 0,
                    "source": "SYSTEM",
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": "<SYSTEM_MESSAGE>\n[Message] sender=conv-1/task-2 content=Task id \"conv-1/task-2\" finished with result:\nCommand exited with code 0.\n\nCommand output:\nOK\n</SYSTEM_MESSAGE>"
                }),
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "后台任务已完成。"
                }),
            ],
        );

        let detailed = extract_antigravity_turn_detailed(path.to_str());
        assert!(!detailed.request_from_delegation);
        assert!(detailed.snapshot.latest_user_message.is_none());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn does_not_capture_mid_turn_system_message_or_step_zero_error_message() {
        let dir = temp_dir("mid-turn-and-error-system");

        let mid_turn_path = dir.join("mid_turn.jsonl");
        write_jsonl(
            &mid_turn_path,
            &[
                json!({
                    "step_index": 0,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "Continuing without user input."
                }),
                json!({
                    "step_index": 1,
                    "source": "SYSTEM",
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": "<SYSTEM_MESSAGE>\n[Message] sender=system content=Mid-turn notice\n</SYSTEM_MESSAGE>"
                }),
            ],
        );
        let mid_turn = extract_antigravity_turn_detailed(mid_turn_path.to_str());
        assert!(!mid_turn.request_from_delegation);
        assert!(mid_turn.snapshot.latest_user_message.is_none());

        let error_path = dir.join("error_step_zero.jsonl");
        write_jsonl(
            &error_path,
            &[json!({
                "step_index": 0,
                "source": "SYSTEM",
                "type": "ERROR_MESSAGE",
                "status": "ERROR",
                "content": "tool execution failed"
            })],
        );
        let error_turn = extract_antigravity_turn_detailed(error_path.to_str());
        assert!(!error_turn.request_from_delegation);
        assert!(error_turn.snapshot.latest_user_message.is_none());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn explicit_user_input_takes_precedence_over_step_zero_system_message() {
        let dir = temp_dir("explicit-over-delegation");
        let path = dir.join("transcript_full.jsonl");
        write_jsonl(
            &path,
            &[
                json!({
                    "step_index": 0,
                    "source": "SYSTEM",
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "created_at": "2026-12-01T08:00:00Z",
                    "content": "<SYSTEM_MESSAGE>\n[Message] sender=parent content=Initial delegation\n</SYSTEM_MESSAGE>"
                }),
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "Delegation response"
                }),
                json!({
                    "step_index": 2,
                    "source": "USER_EXPLICIT",
                    "type": "USER_INPUT",
                    "status": "DONE",
                    "created_at": "2026-12-01T09:00:00Z",
                    "content": "<USER_REQUEST>\n后续显式用户指令\n</USER_REQUEST>"
                }),
                json!({
                    "step_index": 3,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "已按显式用户指令执行。"
                }),
            ],
        );

        let detailed = extract_antigravity_turn_detailed(path.to_str());
        assert!(!detailed.request_from_delegation);
        assert_eq!(
            detailed.snapshot.latest_user_message.as_deref(),
            Some("后续显式用户指令")
        );
        assert_eq!(
            detailed.snapshot.request_started_at.unwrap().to_rfc3339(),
            "2026-12-01T09:00:00+00:00"
        );
        assert_eq!(
            detailed.snapshot.latest_response_text.as_deref(),
            Some("已按显式用户指令执行。")
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn truncates_long_command_arguments_and_output_with_flags_and_counts_entries() {
        let dir = temp_dir("truncate-tool-previews");
        let path = dir.join("transcript_full.jsonl");
        let cmd_limit = 64;
        let arg_limit = 64;
        let out_limit = 64;
        let long_cmd = format!("python3 -c '{}'", "x".repeat(cmd_limit + 40));
        let long_output = "o".repeat(out_limit + 40);

        write_jsonl(
            &path,
            &[
                json!({
                    "step_index": 0,
                    "source": "USER_EXPLICIT",
                    "type": "USER_INPUT",
                    "status": "DONE",
                    "content": "<USER_REQUEST>\n运行长命令\n</USER_REQUEST>"
                }),
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "",
                    "tool_calls": [
                        {
                            "name": "run_command",
                            "args": { "CommandLine": long_cmd }
                        },
                        {
                            "name": "run_command",
                            "args": { "CommandLine": "echo short" }
                        },
                        {
                            "name": "run_command",
                            "args": { "CommandLine": "cat big.log" }
                        }
                    ]
                }),
                json!({
                    "step_index": 2,
                    "source": "MODEL",
                    "type": "GENERIC",
                    "status": "DONE",
                    "content": format!("Command exited with code 0.\n\n{long_output}")
                }),
                json!({
                    "step_index": 3,
                    "source": "MODEL",
                    "type": "GENERIC",
                    "status": "DONE",
                    "content": "Command exited with code 0.\n\nshort"
                }),
                json!({
                    "step_index": 4,
                    "source": "MODEL",
                    "type": "GENERIC",
                    "status": "DONE",
                    "content": format!("Command exited with code 0.\n\n{long_output}")
                }),
                json!({
                    "step_index": 5,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "完成"
                }),
            ],
        );

        let detailed = extract_antigravity_turn_detailed_with_limits(
            path.to_str(),
            cmd_limit,
            arg_limit,
            out_limit,
            64,
        );
        let calls = &detailed.snapshot.tool_call_snapshot.tool_calls;
        assert_eq!(calls.len(), 3);

        let first = &calls[0];
        let first_cmd = first["command"][0].as_str().unwrap();
        assert!(first_cmd.ends_with("\n\n[truncated tool command by antigravity stop hook]"));
        assert_eq!(first.get("command_truncated").and_then(Value::as_bool), Some(true));
        assert_eq!(
            first.get("arguments_truncated").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(first.get("output_truncated").and_then(Value::as_bool), Some(true));

        let second = &calls[1];
        assert_eq!(second["command"][0].as_str(), Some("echo short"));
        assert!(second.get("command_truncated").is_none());
        assert!(second.get("arguments_truncated").is_none());
        assert!(second.get("output_truncated").is_none());

        let third = &calls[2];
        assert!(third.get("command_truncated").is_none());
        assert!(third.get("arguments_truncated").is_none());
        assert_eq!(third.get("output_truncated").and_then(Value::as_bool), Some(true));

        assert_eq!(count_truncated_tool_call_previews(calls), 2);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn skips_leading_swarm_board_nudge_and_captures_step_one_delegation_prompt() {
        let dir = temp_dir("swarm-worker-delegation");
        let path = dir.join("transcript_full.jsonl");
        write_jsonl(
            &path,
            &[
                json!({
                    "step_index": 0,
                    "source": "SYSTEM",
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "created_at": "2026-12-01T16:55:42+08:00",
                    "content": "<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-01T08:55:42Z sender=system priority=MESSAGE_PRIORITY_HIGH content=[swarm] new board message #7\n</SYSTEM_MESSAGE>"
                }),
                json!({
                    "step_index": 1,
                    "source": "SYSTEM",
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "created_at": "2026-12-01T16:55:43+08:00",
                    "content": "The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-01T08:55:43Z sender=11111111-1111-4111-8111-111111111111 content=You have just started. Your assignment is to verify the merged fixes.\n</SYSTEM_MESSAGE>"
                }),
                json!({
                    "step_index": 2,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "Verification complete."
                }),
                json!({
                    "step_index": 3,
                    "source": "SYSTEM",
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": "<SYSTEM_MESSAGE>\n[Message] sender=coord content=Mid-turn message that must not be treated as initial delegation\n</SYSTEM_MESSAGE>"
                }),
            ],
        );

        let detailed = extract_antigravity_turn_detailed(path.to_str());
        assert!(detailed.request_from_delegation);
        assert_eq!(
            detailed.snapshot.latest_user_message.as_deref(),
            Some("You have just started. Your assignment is to verify the merged fixes.")
        );
        assert_eq!(
            detailed.snapshot.request_started_at.unwrap().to_rfc3339(),
            "2026-12-01T08:55:43+00:00"
        );
        assert_eq!(
            detailed.snapshot.latest_response_text.as_deref(),
            Some("Verification complete.")
        );

        // A transcript with only a swarm nudge before PLANNER_RESPONSE must not capture it.
        let nudge_only_path = dir.join("nudge_only.jsonl");
        write_jsonl(
            &nudge_only_path,
            &[
                json!({
                    "step_index": 0,
                    "source": "SYSTEM",
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": "<SYSTEM_MESSAGE>\n[Message] sender=system content=[swarm] new board message #8\n</SYSTEM_MESSAGE>"
                }),
                json!({
                    "step_index": 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "content": "Checked board."
                }),
            ],
        );
        let nudge_only = extract_antigravity_turn_detailed(nudge_only_path.to_str());
        assert!(!nudge_only.request_from_delegation);
        assert!(nudge_only.snapshot.latest_user_message.is_none());

        let _ = fs::remove_dir_all(dir);
    }
}
