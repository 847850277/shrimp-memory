use std::sync::Arc;

use anyhow::{anyhow, ensure, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::{
    domain::{PromptRun, PromptRunTag},
    mcp::protocol::{CallToolResult, ToolDefinition},
    service::{
        deterministic_prompt_run_tag_id, normalize_tag_source, normalize_tag_status,
        normalize_tag_token,
    },
    storage::{PromptRunReadQuery, PromptRunTagReadQuery, TimelineReadStoreExt},
    web::AppState,
};

use super::{
    common::{
        decode_arguments, non_empty, object_schema, read_only_annotations, success_result,
        tool_definition, write_annotations,
    },
    McpTool,
};

/// 手工或外部系统维护 prompt_run_tags。
pub(crate) struct TagPromptRunTool;

/// 查询 prompt_run_tags。
pub(crate) struct ListPromptRunTagsTool;

#[derive(Clone, Debug, Deserialize)]
struct TagPromptRunRequest {
    pub prompt_run_id: Uuid,
    pub prompt_memory_id: Option<Uuid>,
    pub project: Option<String>,
    pub source: Option<String>,
    pub status: Option<String>,
    pub metadata: Option<Value>,
    pub created_at: Option<DateTime<Utc>>,
    pub tags: Vec<PromptRunTagInput>,
}

#[derive(Clone, Debug, Deserialize)]
struct PromptRunTagInput {
    pub id: Option<Uuid>,
    pub tag_type: String,
    pub tag_value: String,
    pub label: Option<String>,
    pub source: Option<String>,
    pub confidence: Option<f32>,
    pub evidence: Option<String>,
    pub status: Option<String>,
    pub metadata: Option<Value>,
}

#[derive(Clone, Debug, Deserialize)]
struct ListPromptRunTagsRequest {
    pub id: Option<Uuid>,
    pub prompt_run_id: Option<Uuid>,
    pub prompt_memory_id: Option<Uuid>,
    pub project: Option<String>,
    pub tag_type: Option<String>,
    pub tag_value: Option<String>,
    pub source: Option<String>,
    pub status: Option<String>,
    pub limit: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
struct PromptRunTagMutationResponse {
    pub ok: bool,
    pub prompt_run_id: Uuid,
    pub prompt_run_tags: Vec<PromptRunTag>,
}

#[derive(Clone, Debug, Serialize)]
struct PromptRunTagListResponse {
    pub ok: bool,
    pub prompt_run_tags: Vec<PromptRunTag>,
}

#[async_trait]
impl McpTool for TagPromptRunTool {
    fn definition(&self) -> ToolDefinition {
        tool_definition(
            "memory_tag_prompt_run",
            "Tag Prompt Run",
            "Create or update prompt_run_tags for one prompt run. Reusing the same prompt_run_id, tag_type, tag_value and source updates the existing tag.",
            object_schema(
                json!({
                    "prompt_run_id": { "type": "string", "format": "uuid" },
                    "prompt_memory_id": { "type": "string", "format": "uuid" },
                    "project": { "type": "string" },
                    "source": { "type": "string" },
                    "status": { "type": "string" },
                    "metadata": { "type": "object" },
                    "created_at": { "type": "string", "format": "date-time" },
                    "tags": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string", "format": "uuid" },
                                "tag_type": { "type": "string" },
                                "tag_value": { "type": "string" },
                                "label": { "type": "string" },
                                "source": { "type": "string" },
                                "confidence": { "type": "number", "minimum": 0, "maximum": 1 },
                                "evidence": { "type": "string" },
                                "status": { "type": "string" },
                                "metadata": { "type": "object" }
                            },
                            "required": ["tag_type", "tag_value"],
                            "additionalProperties": false
                        }
                    }
                }),
                &["prompt_run_id", "tags"],
            ),
            object_schema(
                json!({
                    "ok": { "type": "boolean" },
                    "prompt_run_id": { "type": "string", "format": "uuid" },
                    "prompt_run_tags": { "type": "array" }
                }),
                &["ok", "prompt_run_id", "prompt_run_tags"],
            ),
            write_annotations(),
        )
    }

    async fn call(&self, state: Arc<AppState>, arguments: Option<Value>) -> Result<CallToolResult> {
        let request: TagPromptRunRequest = decode_arguments(arguments)?;
        ensure!(!request.tags.is_empty(), "tags must not be empty");

        let prompt_run = fetch_prompt_run(state.clone(), request.prompt_run_id).await?;
        let created_at = request.created_at.unwrap_or_else(Utc::now);
        let prompt_memory_id = request.prompt_memory_id.or(prompt_run.prompt_memory_id);
        let project = request.project.or_else(|| prompt_run.project.clone());
        let default_source = normalize_tag_source(request.source.as_deref().unwrap_or("human"));
        let default_status = normalize_tag_status(request.status.as_deref().unwrap_or("active"));
        let default_metadata = request.metadata.unwrap_or_else(empty_object);

        let mut prompt_run_tags = Vec::with_capacity(request.tags.len());
        for input in request.tags {
            let tag_type = normalize_tag_token(&input.tag_type);
            let tag_value = normalize_tag_token(&input.tag_value);
            let source = normalize_tag_source(input.source.as_deref().unwrap_or(&default_source));
            let status = normalize_tag_status(input.status.as_deref().unwrap_or(&default_status));
            let metadata = merge_metadata(&default_metadata, input.metadata);
            let id = input.id.unwrap_or_else(|| {
                deterministic_prompt_run_tag_id(prompt_run.id, &tag_type, &tag_value, &source)
            });
            let tag = PromptRunTag {
                id,
                prompt_run_id: prompt_run.id,
                prompt_memory_id,
                project: project.clone(),
                tag_type,
                tag_value,
                label: input.label,
                source,
                confidence: input.confidence,
                evidence: input.evidence,
                status,
                metadata,
                created_at,
            };
            prompt_run_tags.push(state.memory_service.save_prompt_run_tag(tag).await?);
        }

        success_result(
            format!(
                "Upserted {} prompt run tags for {}.",
                prompt_run_tags.len(),
                prompt_run.id
            ),
            PromptRunTagMutationResponse {
                ok: true,
                prompt_run_id: prompt_run.id,
                prompt_run_tags,
            },
        )
    }
}

#[async_trait]
impl McpTool for ListPromptRunTagsTool {
    fn definition(&self) -> ToolDefinition {
        tool_definition(
            "memory_list_prompt_run_tags",
            "List Prompt Run Tags",
            "List prompt_run_tags by prompt run, project, prompt memory, tag type/value, source, or status.",
            object_schema(
                json!({
                    "id": { "type": "string", "format": "uuid" },
                    "prompt_run_id": { "type": "string", "format": "uuid" },
                    "prompt_memory_id": { "type": "string", "format": "uuid" },
                    "project": { "type": "string" },
                    "tag_type": { "type": "string" },
                    "tag_value": { "type": "string" },
                    "source": { "type": "string" },
                    "status": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
                }),
                &[],
            ),
            object_schema(
                json!({
                    "ok": { "type": "boolean" },
                    "prompt_run_tags": { "type": "array" }
                }),
                &["ok", "prompt_run_tags"],
            ),
            read_only_annotations(),
        )
    }

    async fn call(&self, state: Arc<AppState>, arguments: Option<Value>) -> Result<CallToolResult> {
        let request: ListPromptRunTagsRequest = decode_arguments(arguments)?;
        ensure!(
            request.id.is_some()
                || request.prompt_run_id.is_some()
                || request.prompt_memory_id.is_some()
                || has_value(request.project.as_deref())
                || has_value(request.tag_type.as_deref())
                || has_value(request.tag_value.as_deref())
                || has_value(request.source.as_deref())
                || has_value(request.status.as_deref()),
            "at least one tag query filter is required"
        );

        let tags = state
            .timeline_reader
            .as_ref()
            .fetch(PromptRunTagReadQuery {
                prompt_run_ids: Vec::new(),
                id: request.id.map(|value| value.to_string()),
                prompt_run_id: request.prompt_run_id.map(|value| value.to_string()),
                prompt_memory_id: request.prompt_memory_id.map(|value| value.to_string()),
                project: non_empty(request.project),
                tag_type: request.tag_type.map(|value| normalize_tag_token(&value)),
                tag_value: request.tag_value.map(|value| normalize_tag_token(&value)),
                source: request.source.map(|value| normalize_tag_source(&value)),
                status: request.status.map(|value| normalize_tag_status(&value)),
                limit: normalize_limit(request.limit),
            })
            .await?;

        success_result(
            format!("Listed {} prompt run tags.", tags.len()),
            PromptRunTagListResponse {
                ok: true,
                prompt_run_tags: tags,
            },
        )
    }
}

async fn fetch_prompt_run(state: Arc<AppState>, prompt_run_id: Uuid) -> Result<PromptRun> {
    state
        .timeline_reader
        .as_ref()
        .fetch(PromptRunReadQuery::by_id(prompt_run_id.to_string()))
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("prompt run {} not found", prompt_run_id))
}

fn has_value(value: Option<&str>) -> bool {
    value.map(|value| !value.trim().is_empty()).unwrap_or(false)
}

fn normalize_limit(limit: Option<u64>) -> u64 {
    match limit.unwrap_or(20) {
        0 => 20,
        value => value.min(200),
    }
}

fn empty_object() -> Value {
    Value::Object(Map::new())
}

fn merge_metadata(base: &Value, override_value: Option<Value>) -> Value {
    match (base, override_value) {
        (Value::Object(base), Some(Value::Object(override_map))) => {
            let mut merged = base.clone();
            for (key, value) in override_map {
                merged.insert(key, value);
            }
            Value::Object(merged)
        }
        (_, Some(value)) => value,
        (value, None) => value.clone(),
    }
}
