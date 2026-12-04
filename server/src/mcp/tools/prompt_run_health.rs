use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{ensure, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{
    domain::{PromptMemorySource, PromptRun, PromptRunTag},
    mcp::protocol::{CallToolResult, ToolDefinition},
    storage::{
        PromptMemorySourceReadQuery, PromptRunReadQuery, PromptRunTagReadQuery,
        TimelineReadStoreExt, PROMPT_RUN_ORDER_LATEST,
    },
    web::AppState,
};

use super::{
    common::{
        decode_arguments, object_schema, read_only_annotations, success_result, tool_definition,
    },
    McpTool,
};

/// 检查最近 prompt_runs 的摄入质量。
pub(crate) struct GetIngestHealthTool;

#[derive(Clone, Debug, Deserialize)]
struct GetIngestHealthRequest {
    pub project: String,
    pub source: Option<String>,
    pub session_id: Option<String>,
    pub limit: Option<u64>,
    pub include_samples: Option<bool>,
}

#[derive(Clone, Debug, Serialize)]
struct IngestHealthWindow {
    pub requested_limit: u64,
    pub inspected_run_count: usize,
    pub latest_created_at: Option<DateTime<Utc>>,
    pub oldest_created_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Default, Serialize)]
struct IngestHealthCounts {
    pub total_runs: usize,
    pub missing_request_text_runs: usize,
    pub request_not_captured_runs: usize,
    pub missing_response_summary_runs: usize,
    pub response_summary_equals_response_text_runs: usize,
    pub missing_prompt_run_digest_runs: usize,
    pub missing_digest_summary_runs: usize,
    pub missing_active_tags_runs: usize,
    pub unbound_prompt_memory_runs: usize,
    pub unextracted_prompt_runs: usize,
    pub unlinked_source_runs: usize,
    pub failed_outcome_runs: usize,
    pub total_tool_call_count: usize,
}

#[derive(Clone, Debug, Serialize)]
struct IngestHealthRates {
    pub request_text_coverage: f64,
    pub request_capture_success: f64,
    pub response_summary_coverage: f64,
    pub digest_coverage: f64,
    pub tag_coverage: f64,
    pub prompt_memory_binding: f64,
    pub extraction_progress: f64,
    pub source_link_coverage: f64,
}

#[derive(Clone, Debug, Serialize)]
struct IngestHealthIssue {
    pub code: String,
    pub severity: String,
    pub count: usize,
    pub message: String,
}

#[derive(Clone, Debug, Serialize)]
struct IngestHealthRunSample {
    pub id: Uuid,
    pub created_at: DateTime<Utc>,
    pub source: String,
    pub session_id: Option<String>,
    pub prompt_memory_id: Option<Uuid>,
    pub request_summary: String,
    pub response_summary: Option<String>,
    pub issue_codes: Vec<String>,
    pub request_capture_status: Option<String>,
    pub tool_call_capture_status: Option<String>,
    pub digest_source: Option<String>,
    pub active_tag_count: usize,
    pub tool_call_count: usize,
}

#[derive(Clone, Debug, Serialize)]
struct IngestHealthResponse {
    pub ok: bool,
    pub project: String,
    pub status: String,
    pub window: IngestHealthWindow,
    pub counts: IngestHealthCounts,
    pub rates: IngestHealthRates,
    pub issues: Vec<IngestHealthIssue>,
    pub sample_runs: Vec<IngestHealthRunSample>,
}

#[async_trait]
impl McpTool for GetIngestHealthTool {
    fn definition(&self) -> ToolDefinition {
        tool_definition(
            "memory_get_ingest_health",
            "Get Ingest Health",
            "Check recent prompt_run ingestion quality for one project: request capture, summaries, digest, tags, and prompt_memory binding.",
            object_schema(
                json!({
                    "project": { "type": "string" },
                    "source": { "type": "string" },
                    "session_id": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                    "include_samples": { "type": "boolean" }
                }),
                &["project"],
            ),
            object_schema(
                json!({
                    "ok": { "type": "boolean" },
                    "project": { "type": "string" },
                    "status": { "type": "string" },
                    "window": { "type": "object" },
                    "counts": { "type": "object" },
                    "rates": { "type": "object" },
                    "issues": { "type": "array" },
                    "sample_runs": { "type": "array" }
                }),
                &[
                    "ok",
                    "project",
                    "status",
                    "window",
                    "counts",
                    "rates",
                    "issues",
                    "sample_runs",
                ],
            ),
            read_only_annotations(),
        )
    }

    async fn call(&self, state: Arc<AppState>, arguments: Option<Value>) -> Result<CallToolResult> {
        let request: GetIngestHealthRequest = decode_arguments(arguments)?;
        ensure!(
            !request.project.trim().is_empty(),
            "project must not be empty"
        );

        let limit = normalize_health_limit(request.limit);
        let prompt_runs = state
            .timeline_reader
            .as_ref()
            .fetch(PromptRunReadQuery {
                ids: Vec::new(),
                id: None,
                prompt_memory_id: None,
                session_id: request.session_id.clone(),
                project: Some(request.project.clone()),
                source: request.source.clone(),
                outcome: None,
                before_created_at: None,
                before_id: None,
                order: PROMPT_RUN_ORDER_LATEST.to_string(),
                limit,
            })
            .await?;

        let tags_by_run = fetch_tags_by_run(state.clone(), &prompt_runs).await?;
        let memory_sources = fetch_project_memory_sources(state, &request.project).await?;
        let linked_source_run_ids = memory_sources
            .iter()
            .map(|source| source.prompt_run_id)
            .collect::<HashSet<_>>();
        let include_samples = request.include_samples.unwrap_or(true);
        let health = build_ingest_health(
            &request.project,
            limit,
            &prompt_runs,
            &tags_by_run,
            &linked_source_run_ids,
        );
        let mut response = health;
        if !include_samples {
            response.sample_runs.clear();
        }

        success_result(
            format!(
                "Ingest health for project {}: {}. inspected={}, missing_request={}, unextracted={}, unlinked_sources={}, missing_tags={}.",
                response.project,
                response.status,
                response.counts.total_runs,
                response.counts.missing_request_text_runs,
                response.counts.unextracted_prompt_runs,
                response.counts.unlinked_source_runs,
                response.counts.missing_active_tags_runs
            ),
            response,
        )
    }
}

async fn fetch_project_memory_sources(
    state: Arc<AppState>,
    project: &str,
) -> Result<Vec<PromptMemorySource>> {
    state
        .timeline_reader
        .as_ref()
        .fetch(PromptMemorySourceReadQuery {
            prompt_memory_ids: Vec::new(),
            prompt_memory_id: None,
            prompt_run_id: None,
            project: Some(project.to_string()),
            relation_role: None,
            limit: 1_000,
        })
        .await
}

async fn fetch_tags_by_run(
    state: Arc<AppState>,
    prompt_runs: &[PromptRun],
) -> Result<HashMap<Uuid, Vec<PromptRunTag>>> {
    let mut tags_by_run = HashMap::with_capacity(prompt_runs.len());
    for prompt_run in prompt_runs {
        let tags = state
            .timeline_reader
            .as_ref()
            .fetch(PromptRunTagReadQuery {
                prompt_run_ids: Vec::new(),
                id: None,
                prompt_run_id: Some(prompt_run.id.to_string()),
                prompt_memory_id: None,
                project: None,
                tag_type: None,
                tag_value: None,
                source: None,
                status: Some("active".to_string()),
                limit: 20,
            })
            .await?;
        tags_by_run.insert(prompt_run.id, tags);
    }
    Ok(tags_by_run)
}

fn build_ingest_health(
    project: &str,
    limit: u64,
    prompt_runs: &[PromptRun],
    tags_by_run: &HashMap<Uuid, Vec<PromptRunTag>>,
    linked_source_run_ids: &HashSet<Uuid>,
) -> IngestHealthResponse {
    let mut counts = IngestHealthCounts {
        total_runs: prompt_runs.len(),
        ..Default::default()
    };
    let mut sample_runs = Vec::new();

    for prompt_run in prompt_runs {
        let tags = tags_by_run
            .get(&prompt_run.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let has_source_link = linked_source_run_ids.contains(&prompt_run.id)
            || prompt_run.prompt_memory_id.is_some();
        let is_extracted =
            prompt_run.memory_extracted_at.is_some() || prompt_run.prompt_memory_id.is_some();
        let issue_codes = run_issue_codes(prompt_run, tags, is_extracted, has_source_link);

        if request_text_missing(prompt_run) {
            counts.missing_request_text_runs += 1;
        }
        if request_not_captured(prompt_run) {
            counts.request_not_captured_runs += 1;
        }
        if response_summary_missing(prompt_run) {
            counts.missing_response_summary_runs += 1;
        }
        if response_summary_equals_response_text(prompt_run) {
            counts.response_summary_equals_response_text_runs += 1;
        }
        if prompt_run_digest_missing(prompt_run) {
            counts.missing_prompt_run_digest_runs += 1;
        }
        if digest_summary_missing(prompt_run) {
            counts.missing_digest_summary_runs += 1;
        }
        if tags.is_empty() {
            counts.missing_active_tags_runs += 1;
        }
        if !has_source_link {
            counts.unbound_prompt_memory_runs += 1;
            counts.unlinked_source_runs += 1;
        }
        if !is_extracted {
            counts.unextracted_prompt_runs += 1;
        }
        if prompt_run.outcome.as_deref() == Some("failed") {
            counts.failed_outcome_runs += 1;
        }
        counts.total_tool_call_count += tool_call_count(&prompt_run.metadata);

        if !issue_codes.is_empty() && sample_runs.len() < 20 {
            sample_runs.push(IngestHealthRunSample {
                id: prompt_run.id,
                created_at: prompt_run.created_at,
                source: prompt_run.source.clone(),
                session_id: prompt_run.session_id.clone(),
                prompt_memory_id: prompt_run.prompt_memory_id,
                request_summary: summarize_text(&prompt_run.request_text, 120),
                response_summary: prompt_run.response_summary.clone(),
                issue_codes,
                request_capture_status: metadata_string(
                    &prompt_run.metadata,
                    "request_capture_status",
                ),
                tool_call_capture_status: metadata_string(
                    &prompt_run.metadata,
                    "tool_call_capture_status",
                ),
                digest_source: prompt_run
                    .metadata
                    .get("prompt_run_digest")
                    .and_then(|digest| digest.get("source"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                active_tag_count: tags.len(),
                tool_call_count: tool_call_count(&prompt_run.metadata),
            });
        }
    }

    let issues = build_health_issues(&counts);
    let status = health_status(&issues);

    IngestHealthResponse {
        ok: true,
        project: project.to_string(),
        status,
        window: IngestHealthWindow {
            requested_limit: limit,
            inspected_run_count: prompt_runs.len(),
            latest_created_at: prompt_runs.first().map(|run| run.created_at),
            oldest_created_at: prompt_runs.last().map(|run| run.created_at),
        },
        counts: counts.clone(),
        rates: IngestHealthRates {
            request_text_coverage: coverage_rate(
                counts.total_runs,
                counts.missing_request_text_runs,
            ),
            request_capture_success: coverage_rate(
                counts.total_runs,
                counts.request_not_captured_runs,
            ),
            response_summary_coverage: coverage_rate(
                counts.total_runs,
                counts.missing_response_summary_runs,
            ),
            digest_coverage: coverage_rate(
                counts.total_runs,
                counts.missing_prompt_run_digest_runs,
            ),
            tag_coverage: coverage_rate(counts.total_runs, counts.missing_active_tags_runs),
            prompt_memory_binding: coverage_rate(
                counts.total_runs,
                counts.unbound_prompt_memory_runs,
            ),
            extraction_progress: coverage_rate(
                counts.total_runs,
                counts.unextracted_prompt_runs,
            ),
            source_link_coverage: coverage_rate(
                counts.total_runs,
                counts.unlinked_source_runs,
            ),
        },
        issues,
        sample_runs,
    }
}

fn run_issue_codes(
    prompt_run: &PromptRun,
    active_tags: &[PromptRunTag],
    is_extracted: bool,
    has_source_link: bool,
) -> Vec<String> {
    let mut issues = Vec::new();
    if request_text_missing(prompt_run) {
        issues.push("missing_request_text".to_string());
    }
    if request_not_captured(prompt_run) {
        issues.push("request_not_captured".to_string());
    }
    if response_summary_missing(prompt_run) {
        issues.push("missing_response_summary".to_string());
    }
    if response_summary_equals_response_text(prompt_run) {
        issues.push("response_summary_equals_response_text".to_string());
    }
    if prompt_run_digest_missing(prompt_run) {
        issues.push("missing_prompt_run_digest".to_string());
    }
    if digest_summary_missing(prompt_run) {
        issues.push("missing_digest_summary".to_string());
    }
    if active_tags.is_empty() {
        issues.push("missing_active_tags".to_string());
    }
    if !is_extracted {
        issues.push("unextracted_prompt_run".to_string());
    }
    if !has_source_link {
        issues.push("unbound_prompt_memory".to_string());
    }
    if prompt_run.outcome.as_deref() == Some("failed") {
        issues.push("failed_outcome".to_string());
    }
    issues
}

fn build_health_issues(counts: &IngestHealthCounts) -> Vec<IngestHealthIssue> {
    let mut issues = Vec::new();
    push_issue(
        &mut issues,
        "no_recent_prompt_runs",
        "warning",
        usize::from(counts.total_runs == 0),
        "No prompt_runs were found in the inspected window.",
    );
    push_issue(
        &mut issues,
        "missing_request_text",
        "critical",
        counts.missing_request_text_runs,
        "Some recent prompt_runs have empty or placeholder request_text.",
    );
    push_issue(
        &mut issues,
        "request_not_captured",
        "critical",
        counts.request_not_captured_runs,
        "Some recent prompt_runs report request_capture_status other than captured.",
    );
    push_issue(
        &mut issues,
        "missing_response_summary",
        "warning",
        counts.missing_response_summary_runs,
        "Some recent prompt_runs have no response_summary.",
    );
    push_issue(
        &mut issues,
        "response_summary_equals_response_text",
        "warning",
        counts.response_summary_equals_response_text_runs,
        "Some response_summary values still look like a full response copy.",
    );
    push_issue(
        &mut issues,
        "missing_prompt_run_digest",
        "warning",
        counts.missing_prompt_run_digest_runs,
        "Some recent prompt_runs do not have metadata.prompt_run_digest.",
    );
    push_issue(
        &mut issues,
        "missing_digest_summary",
        "warning",
        counts.missing_digest_summary_runs,
        "Some prompt_run_digest payloads do not include one_line_summary.",
    );
    push_issue(
        &mut issues,
        "missing_active_tags",
        "warning",
        counts.missing_active_tags_runs,
        "Some recent prompt_runs have no active prompt_run_tags.",
    );
    push_issue(
        &mut issues,
        "unbound_prompt_memory",
        "info",
        counts.unbound_prompt_memory_runs,
        "Some recent prompt_runs are not yet bound to prompt_memories.",
    );
    push_issue(
        &mut issues,
        "failed_outcome",
        "warning",
        counts.failed_outcome_runs,
        "Some recent prompt_runs ended with failed outcome.",
    );
    issues
}

fn push_issue(
    issues: &mut Vec<IngestHealthIssue>,
    code: &str,
    severity: &str,
    count: usize,
    message: &str,
) {
    if count == 0 {
        return;
    }
    issues.push(IngestHealthIssue {
        code: code.to_string(),
        severity: severity.to_string(),
        count,
        message: message.to_string(),
    });
}

fn health_status(issues: &[IngestHealthIssue]) -> String {
    if issues.iter().any(|issue| issue.severity == "critical") {
        "critical".to_string()
    } else if issues.iter().any(|issue| issue.severity == "warning") {
        "warning".to_string()
    } else {
        "healthy".to_string()
    }
}

fn normalize_health_limit(limit: Option<u64>) -> u64 {
    match limit.unwrap_or(50) {
        0 => 50,
        value => value.min(200),
    }
}

fn request_text_missing(prompt_run: &PromptRun) -> bool {
    let request_text = prompt_run.request_text.trim();
    request_text.is_empty() || request_text.contains("[missing captured user request]")
}

fn request_not_captured(prompt_run: &PromptRun) -> bool {
    metadata_string(&prompt_run.metadata, "request_capture_status")
        .map(|status| {
            let trimmed = status.trim();
            trimmed != "captured" && !trimmed.starts_with("captured_")
        })
        .unwrap_or(false)
}

fn response_summary_missing(prompt_run: &PromptRun) -> bool {
    prompt_run
        .response_summary
        .as_deref()
        .map(|summary| summary.trim().is_empty())
        .unwrap_or(true)
}

fn response_summary_equals_response_text(prompt_run: &PromptRun) -> bool {
    let Some(summary) = prompt_run.response_summary.as_deref() else {
        return false;
    };
    let Some(response) = prompt_run.response_text.as_deref() else {
        return false;
    };
    let summary = summary.trim();
    let response = response.trim();
    !summary.is_empty() && summary == response
}

fn prompt_run_digest_missing(prompt_run: &PromptRun) -> bool {
    prompt_run
        .metadata
        .get("prompt_run_digest")
        .map(Value::is_null)
        .unwrap_or(true)
}

fn digest_summary_missing(prompt_run: &PromptRun) -> bool {
    prompt_run
        .metadata
        .get("prompt_run_digest")
        .and_then(|digest| digest.get("one_line_summary"))
        .and_then(Value::as_str)
        .map(|summary| summary.trim().is_empty())
        .unwrap_or(true)
}

fn metadata_string(metadata: &Value, key: &str) -> Option<String> {
    metadata
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn tool_call_count(metadata: &Value) -> usize {
    let saved_len = metadata
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    metadata
        .get("tool_call_count")
        .and_then(Value::as_u64)
        .map(|value| usize::try_from(value).unwrap_or(usize::MAX).max(saved_len))
        .unwrap_or(saved_len)
}

fn coverage_rate(total: usize, missing: usize) -> f64 {
    if total == 0 {
        return 0.0;
    }
    let covered = total.saturating_sub(missing) as f64 / total as f64;
    (covered * 1000.0).round() / 1000.0
}

fn summarize_text(text: &str, max_chars: usize) -> String {
    let mut summary = text.trim().replace('\n', " ");
    if summary.chars().count() > max_chars {
        summary = summary.chars().take(max_chars).collect::<String>();
        summary.push('…');
    }
    summary
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use serde_json::json;
    use uuid::Uuid;

    use crate::domain::PromptRun;

    use super::{build_ingest_health, request_not_captured, request_text_missing, tool_call_count};

    #[test]
    fn request_not_captured_accepts_all_captured_variants() {
        for status in [
            "captured",
            "captured_truncated",
            "captured_from_payload",
            "captured_from_payload_truncated",
            "captured_from_transcript",
            "captured_from_transcript_truncated",
            "captured_from_delegation",
            "captured_from_delegation_truncated",
        ] {
            let mut run = prompt_run("real prompt");
            run.metadata["request_capture_status"] = json!(status);
            assert!(
                !request_not_captured(&run),
                "status {status} should be treated as captured"
            );
        }

        for status in ["missing", "failed", "", "capturedx"] {
            let mut run = prompt_run("real prompt");
            run.metadata["request_capture_status"] = json!(status);
            assert!(
                request_not_captured(&run),
                "status {status:?} should be treated as not captured"
            );
        }

        let mut absent = prompt_run("real prompt");
        absent.metadata.as_object_mut().unwrap().remove("request_capture_status");
        assert!(!request_not_captured(&absent));
    }

    #[test]
    fn tool_call_count_preserves_truncated_total() {
        let metadata = json!({
            "tool_call_count": 237,
            "tool_calls": [{ "tool_name": "exec_command" }, { "tool_name": "read_file" }]
        });
        assert_eq!(tool_call_count(&metadata), 237);
        assert_eq!(
            tool_call_count(&json!({
                "tool_call_count": 1,
                "tool_calls": [{ "tool_name": "exec_command" }, { "tool_name": "read_file" }]
            })),
            2
        );
    }

    #[test]
    fn detects_missing_request_marker() {
        let prompt_run = prompt_run("[missing captured user request]");
        assert!(request_text_missing(&prompt_run));
    }

    #[test]
    fn health_status_is_critical_for_missing_request() {
        let prompt_run = prompt_run("[missing captured user request]");
        let health = build_ingest_health(
            "shrimp-memory-rs",
            50,
            &[prompt_run],
            &Default::default(),
            &Default::default(),
        );

        assert_eq!(health.status, "critical");
        assert_eq!(health.counts.missing_request_text_runs, 1);
        assert_eq!(health.counts.unextracted_prompt_runs, 1);
        assert_eq!(health.counts.unlinked_source_runs, 1);
        assert_eq!(health.sample_runs.len(), 1);
    }

    fn prompt_run(request_text: &str) -> PromptRun {
        PromptRun {
            id: Uuid::new_v4(),
            prompt_memory_id: None,
            source: "codex".to_string(),
            session_id: Some("session-1".to_string()),
            project: Some("shrimp-memory-rs".to_string()),
            request_text: request_text.to_string(),
            response_text: Some("response".to_string()),
            response_summary: Some("summary".to_string()),
            feedback: None,
            outcome: Some("success".to_string()),
            duration_seconds: None,
            metadata: json!({
                "request_capture_status": "captured",
                "prompt_run_digest": {
                    "source": "llm",
                    "one_line_summary": "summary"
                }
            }),
            memory_extracted_at: None,
            created_at: Utc::now(),
        }
    }
}
