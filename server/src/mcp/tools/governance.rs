use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use uuid::Uuid;

use super::{common::*, McpTool};
use crate::{
    domain::governance::{CurateMemory, MergeTopics, STATUSES},
    mcp::protocol::{CallToolResult, ToolAnnotations, ToolDefinition},
    web::AppState,
};

pub(crate) const CURATE: &str = "memory_curate_prompt_memory";
pub(crate) const MERGE: &str = "memory_merge_topics";

pub(super) struct CurateMemoryTool;
pub(super) struct MergeTopicsTool;

fn governance_annotations() -> ToolAnnotations {
    ToolAnnotations {
        destructive_hint: Some(true),
        idempotent_hint: Some(true),
        ..write_annotations()
    }
}

#[async_trait]
impl McpTool for CurateMemoryTool {
    fn definition(&self) -> ToolDefinition {
        tool_definition(
            CURATE,
            "校准单条记忆",
            "按 ID 修订生命周期、备注或话题归属。省略字段保留原值。",
            object_schema(
                json!({
                    "prompt_memory_id":{"type":"string","format":"uuid"},
                    "status":{"type":"string","enum":STATUSES}, "superseded_by":{"type":"string","format":"uuid"},
                    "remark":{"type":"string"}, "topic_key":{"type":"string"}, "topic_title":{"type":"string"}
                }),
                &["prompt_memory_id"],
            ),
            object_schema(json!({"memory":{"type":"object"}}), &["memory"]),
            governance_annotations(),
        )
    }

    async fn call(&self, state: Arc<AppState>, arguments: Option<Value>) -> Result<CallToolResult> {
        // Deserialize the patch directly: flattening it bypasses its
        // deny_unknown_fields contract and would silently accept retired fields.
        let mut args: serde_json::Map<String, Value> = decode_arguments(arguments)?;
        let id: Uuid = serde_json::from_value(
            args.remove("prompt_memory_id")
                .context("missing prompt_memory_id")?,
        )?;
        let patch: CurateMemory = serde_json::from_value(Value::Object(args))?;
        let memory = state.memory_service.curate_prompt_memory(id, patch).await?;
        success_result("已校准记忆", json!({"memory": memory}))
    }
}

#[async_trait]
impl McpTool for MergeTopicsTool {
    fn definition(&self) -> ToolDefinition {
        let mut input = object_schema(
            json!({
                "project":{"type":"string"}, "source_topic_keys":{"type":"array","items":{"type":"string"}},
                "source_topic_ids":{"type":"array","items":{"type":"string","format":"uuid"}},
                "target_topic_key":{"type":"string"}, "target_topic_title":{"type":"string"},
                "target_description":{"type":"string"}, "reason":{"type":"string"}
            }),
            &["project", "target_topic_key"],
        );
        input["anyOf"] =
            json!([{"required":["source_topic_keys"]},{"required":["source_topic_ids"]}]);
        tool_definition(
            MERGE,
            "合并话题",
            "迁移同项目源话题下的所有记忆并归档源话题。可按键或 ID 指定来源。",
            input,
            object_schema(
                json!({"target_topic_id":{"type":"string"}, "source_topic_ids":{"type":"array"},
                "moved_memories":{"type":"integer"}}),
                &["target_topic_id", "source_topic_ids", "moved_memories"],
            ),
            governance_annotations(),
        )
    }

    async fn call(&self, state: Arc<AppState>, arguments: Option<Value>) -> Result<CallToolResult> {
        let args: MergeTopics = decode_arguments(arguments)?;
        success_result("已合并话题", state.memory_service.merge_topics(args).await?)
    }
}
