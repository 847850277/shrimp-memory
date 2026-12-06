// `tools/` 定义 MCP 对外暴露的 memory_* 工具。
// 这一层负责工具注册、schema 描述以及调用时的统一错误包装。
mod common;
pub(crate) mod governance;
mod prompt_run;
mod prompt_run_health;
mod prompt_run_query;
mod prompt_run_tag;

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;

use crate::{
    logging::mcp as mcp_log,
    mcp::protocol::{CallToolResult, ToolDefinition},
    web::AppState,
};

use prompt_run::RecordPromptRunTool;
use prompt_run_health::GetIngestHealthTool;
use prompt_run_query::{
    FindSimilarWorkTool, GetCurrentProjectContextTool, GetPromptRunDetailTool,
    GetTopicKnowledgeTool, ListProjectPromptRunsTool, SummarizeProjectActivityTool,
};
use prompt_run_tag::{ListPromptRunTagsTool, TagPromptRunTool};

/// MCP 工具抽象。
#[async_trait]
pub(crate) trait McpTool: Send + Sync {
    /// 返回工具元数据与输入输出 schema。
    fn definition(&self) -> ToolDefinition;
    /// 执行工具调用。
    async fn call(&self, state: Arc<AppState>, arguments: Option<Value>) -> Result<CallToolResult>;
}

/// MCP 工具注册表。
pub(crate) struct McpToolRegistry {
    tools: Vec<Arc<dyn McpTool>>,
}

pub(crate) fn is_read_only_tool(name: &str) -> bool {
    matches!(
        name,
        "memory_get_current_project_context"
            | "memory_find_similar_work"
            | "memory_get_topic_knowledge"
            | "memory_summarize_project_activity"
            | "memory_get_ingest_health"
            | "memory_list_project_prompt_runs"
            | "memory_get_prompt_run_detail"
            | "memory_list_prompt_run_tags"
    )
}

impl McpToolRegistry {
    /// 构造默认工具集合。
    pub(crate) fn new() -> Self {
        Self {
            tools: vec![
                Arc::new(RecordPromptRunTool),
                Arc::new(GetCurrentProjectContextTool),
                Arc::new(FindSimilarWorkTool),
                Arc::new(GetTopicKnowledgeTool),
                Arc::new(SummarizeProjectActivityTool),
                Arc::new(GetIngestHealthTool),
                Arc::new(ListProjectPromptRunsTool),
                Arc::new(GetPromptRunDetailTool),
                Arc::new(TagPromptRunTool),
                Arc::new(ListPromptRunTagsTool),
                Arc::new(governance::CurateMemoryTool),
                Arc::new(governance::MergeTopicsTool),
            ],
        }
    }

    /// 返回全部工具定义，供 `tools/list` 使用。
    pub(crate) fn definitions(&self) -> Vec<ToolDefinition> {
        self.tools.iter().map(|tool| tool.definition()).collect()
    }

    /// 按名称查找并执行工具。
    pub(crate) async fn call(
        &self,
        state: Arc<AppState>,
        name: &str,
        arguments: Option<Value>,
    ) -> CallToolResult {
        if state.config.mcp_read_only && !is_read_only_tool(name) {
            return common::error_result("MCP_READ_ONLY=true: write tools are disabled");
        }
        let Some(tool) = self
            .tools
            .iter()
            .find(|tool| tool.definition().name == name)
            .cloned()
        else {
            return common::error_result(format!("unknown MCP tool: {name}"));
        };

        match tool.call(state, arguments).await {
            Ok(result) => {
                mcp_log::tool_succeeded(name);
                result
            }
            Err(error) => {
                mcp_log::tool_failed(name, &error);
                common::error_result(error.to_string())
            }
        }
    }
}

impl Default for McpToolRegistry {
    /// 构造默认工具注册表。
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::McpToolRegistry;

    #[test]
    fn registry_exposes_expected_tool_set() {
        let definitions = McpToolRegistry::new().definitions();
        let names = definitions
            .iter()
            .map(|definition| definition.name.as_str())
            .collect::<Vec<_>>();

        assert_eq!(
            names,
            vec![
                "memory_record_prompt_run",
                "memory_get_current_project_context",
                "memory_find_similar_work",
                "memory_get_topic_knowledge",
                "memory_summarize_project_activity",
                "memory_get_ingest_health",
                "memory_list_project_prompt_runs",
                "memory_get_prompt_run_detail",
                "memory_tag_prompt_run",
                "memory_list_prompt_run_tags",
                "memory_curate_prompt_memory",
                "memory_merge_topics",
            ]
        );
    }
}
