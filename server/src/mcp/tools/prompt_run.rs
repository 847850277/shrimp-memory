use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};
use tracing::info;

use crate::{
    api::{CreatePromptRunRequest, PromptRunResponse},
    config::PromptRunLogMode,
    domain::PromptRun,
    mcp::protocol::{CallToolResult, ToolDefinition},
    web::AppState,
};

use super::{
    common::{decode_arguments, object_schema, success_result, tool_definition, write_annotations},
    McpTool,
};

/// 记录提示词 request / response 的 MCP 工具。
pub(crate) struct RecordPromptRunTool;

#[async_trait]
impl McpTool for RecordPromptRunTool {
    /// 返回提示词执行记录工具定义。
    fn definition(&self) -> ToolDefinition {
        tool_definition(
            "memory_record_prompt_run",
            "Record Prompt Run",
            "Record one prompt request/response interaction from Codex or another client.",
            object_schema(
                json!({
                    "id": { "type": "string", "format": "uuid" },
                    "prompt_memory_id": { "type": "string", "format": "uuid" },
                    "source": { "type": "string" },
                    "session_id": { "type": "string" },
                    "project": { "type": "string" },
                    "request_text": { "type": "string" },
                    "response_text": { "type": "string" },
                    "response_summary": { "type": "string" },
                    "feedback": { "type": "string" },
                    "outcome": { "type": "string" },
                    "duration_seconds": {
                        "type": ["number", "null"],
                        "minimum": 0,
                        "maximum": PromptRun::max_duration_seconds().to_string()
                            .parse::<serde_json::Number>().expect("valid decimal maximum"),
                        "description": "Total seconds from this turn's request start to final response completion, including tool execution and waits. Omit or use null when unknown."
                    },
                    "metadata": { "type": "object" },
                    "created_at": { "type": "string", "format": "date-time" }
                }),
                &["source", "request_text"],
            ),
            object_schema(
                json!({
                    "ok": { "type": "boolean" },
                    "prompt_run": { "type": "object" }
                }),
                &["ok", "prompt_run"],
            ),
            write_annotations(),
        )
    }

    /// 执行提示词 request / response 记录写入。
    async fn call(
        &self,
        state: Arc<AppState>,
        arguments: Option<serde_json::Value>,
    ) -> Result<CallToolResult> {
        let request: CreatePromptRunRequest = decode_arguments(arguments)?;
        let source = request.source.clone();
        log_prompt_run_request(state.config.prompt_run_log_mode, &request);
        let prompt_run = state
            .memory_service
            .save_prompt_run(request.into_domain())
            .await?;
        success_result(
            format!("Recorded prompt run from source {}.", source),
            PromptRunResponse {
                ok: true,
                prompt_run,
            },
        )
    }
}

fn log_prompt_run_request(log_mode: PromptRunLogMode, request: &CreatePromptRunRequest) {
    let metadata_log = serde_json::to_string(&request.metadata)
        .unwrap_or_else(|error| format!("failed to serialize metadata: {error}"));
    if log_mode.is_full() {
        info!(
            log_mode = log_mode.as_str(),
            source = %request.source,
            session_id = request.session_id.as_deref(),
            project = request.project.as_deref(),
            request_text = %request.request_text,
            request_text_chars = request.request_text.chars().count(),
            response_text = request.response_text.as_deref(),
            response_text_chars = optional_text_chars(request.response_text.as_deref()),
            response_summary = request.response_summary.as_deref(),
            response_summary_chars = optional_text_chars(request.response_summary.as_deref()),
            metadata = %metadata_log,
            metadata_chars = metadata_log.chars().count(),
            "memory_record_prompt_run received full user reported request, response, and metadata"
        );
        return;
    }

    let metadata_keys = metadata_key_preview(&request.metadata, 12);
    let request_text_preview = compact_log_text(&request.request_text, 500);
    let response_text_preview = request
        .response_text
        .as_deref()
        .map(|value| compact_log_text(value, 500));
    let response_summary_preview = request
        .response_summary
        .as_deref()
        .map(|value| compact_log_text(value, 300));
    info!(
        log_mode = log_mode.as_str(),
        source = %request.source,
        session_id = request.session_id.as_deref(),
        project = request.project.as_deref(),
        request_text_preview = %request_text_preview,
        request_text_chars = request.request_text.chars().count(),
        response_text_preview = response_text_preview.as_deref(),
        response_text_chars = optional_text_chars(request.response_text.as_deref()),
        response_summary_preview = response_summary_preview.as_deref(),
        response_summary_chars = optional_text_chars(request.response_summary.as_deref()),
        metadata_key_count = metadata_object_key_count(&request.metadata),
        metadata_keys = %metadata_keys.join(","),
        metadata_chars = metadata_log.chars().count(),
        tool_call_count = metadata_tool_call_count(&request.metadata),
        "memory_record_prompt_run received compact user reported request, response, and metadata"
    );
}

fn optional_text_chars(value: Option<&str>) -> usize {
    value.map(|value| value.chars().count()).unwrap_or(0)
}

fn metadata_object_key_count(value: &Value) -> usize {
    value.as_object().map(|object| object.len()).unwrap_or(0)
}

fn metadata_key_preview(value: &Value, limit: usize) -> Vec<String> {
    let Some(object) = value.as_object() else {
        return Vec::new();
    };

    object.keys().take(limit).cloned().collect()
}

fn metadata_tool_call_count(value: &Value) -> usize {
    let saved_len = value
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    value
        .get("tool_call_count")
        .and_then(Value::as_u64)
        .map(|value| usize::try_from(value).unwrap_or(usize::MAX).max(saved_len))
        .unwrap_or(saved_len)
}

fn compact_log_text(value: &str, max_chars: usize) -> String {
    let collapsed = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }

    let mut output = collapsed.chars().take(max_chars).collect::<String>();
    output.push_str("...");
    output
}
