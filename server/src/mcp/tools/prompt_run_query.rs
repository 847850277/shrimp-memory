use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{anyhow, ensure, Result};
use async_trait::async_trait;
use bigdecimal::BigDecimal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{
    domain::{
        normalize_topic_key, MemoryTopic, PromptMemory, PromptMemorySource, PromptRun, PromptRunTag,
    },
    mcp::protocol::{CallToolResult, ToolDefinition},
    storage::{
        query::{RecallMemoryQuery, RecallRunQuery, RecallRunSearchQuery, RecallTopicMemoryQuery},
        MemoryTopicReadQuery, PromptMemoryReadQuery, PromptMemorySourceReadQuery,
        PromptRunReadQuery, PromptRunTagReadQuery, TimelineReadStoreExt, PROMPT_RUN_ORDER_LATEST,
    },
    web::AppState,
};

use super::{
    common::{
        decode_arguments, non_empty, object_schema, read_only_annotations, success_result,
        tool_definition,
    },
    McpTool,
};

mod candidates;
mod context;
#[cfg(test)]
mod ranking_tests;
mod relevance;

/// 列出某个项目下最近的 prompt run。
pub(crate) struct ListProjectPromptRunsTool;

/// 聚合当前项目上下文，返回话题与完整记忆卡片、最近主线和高频主题。
pub(crate) struct GetCurrentProjectContextTool;

/// 根据当前问题查找最像的话题知识点及历史工作记录。
pub(crate) struct FindSimilarWorkTool;

/// 按话题查看完整记忆卡片、适用条件与来源 runs。
pub(crate) struct GetTopicKnowledgeTool;

/// 汇总项目最近活动，按主题和 run 类型压缩成高层视图。
pub(crate) struct SummarizeProjectActivityTool;

/// 查询某条 prompt run 的完整详情。
pub(crate) struct GetPromptRunDetailTool;

#[derive(Clone, Debug, Deserialize)]
struct ListProjectPromptRunsRequest {
    pub project: String,
    pub prompt_memory_id: Option<Uuid>,
    pub session_id: Option<String>,
    pub source: Option<String>,
    pub outcome: Option<String>,
    pub limit: Option<u64>,
    pub cursor: Option<PromptRunPageCursor>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct PromptRunPageCursor {
    /// 上一页最后一条 run 的 `created_at`，使用服务端返回的值原样传回。
    pub before_created_at: String,
    /// 上一页最后一条 run 的 `id`，与 `before_created_at` 一起构成稳定时间轴游标。
    pub before_id: Uuid,
}

#[derive(Clone, Debug, Deserialize)]
struct GetCurrentProjectContextRequest {
    pub project: String,
    pub limit: Option<u64>,
    pub recent_run_limit: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
struct FindSimilarWorkRequest {
    pub project: Option<String>,
    pub query: String,
    pub prompt_memory_id: Option<Uuid>,
    pub session_id: Option<String>,
    pub limit: Option<u64>,
    pub result_limit: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
struct GetTopicKnowledgeRequest {
    pub project: Option<String>,
    pub topic_key: Option<String>,
    pub topic_id: Option<Uuid>,
    pub include_inactive: Option<bool>,
    pub limit: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
struct SummarizeProjectActivityRequest {
    pub project: String,
    pub limit: Option<u64>,
    pub cluster_limit: Option<u64>,
    pub run_limit: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
struct GetPromptRunDetailRequest {
    pub prompt_run_id: Uuid,
    pub include_prompt_memory: Option<bool>,
}

#[derive(Clone, Debug, Serialize)]
struct PromptRunListItem {
    pub project: Option<String>,
    pub id: Uuid,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub source: String,
    pub session_id: Option<String>,
    pub prompt_memory_id: Option<Uuid>,
    pub outcome: Option<String>,
    #[serde(with = "bigdecimal::serde::json_num_option")]
    pub duration_seconds: Option<BigDecimal>,
    pub request_summary: String,
    pub response_summary: Option<String>,
    pub tool_call_count: usize,
}

#[derive(Serialize)]
struct ProjectPromptRunListResponse {
    pub ok: bool,
    pub project: String,
    pub prompt_runs: Vec<PromptRunListItem>,
    pub has_more: bool,
    pub next_cursor: Option<PromptRunPageCursor>,
    pub page_limit: u64,
}

#[derive(Clone, Debug, Serialize)]
struct PromptMemoryContext {
    pub id: Uuid,
    pub scope_key: String,
    pub title: String,
    pub rationale: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct PromptMemoryRecallItem {
    pub project: Option<String>,
    pub id: Uuid,
    pub topic_id: Option<Uuid>,
    pub topic_key: Option<String>,
    pub topic_title: Option<String>,
    pub revision_no: u32,
    pub status: String,
    pub scope_key: String,
    pub title: String,
    pub prompt: String,
    pub prompt_summary: String,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub rationale: Option<String>,
    pub remark: Option<String>,
    pub source_run_ids: Vec<Uuid>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Clone, Debug, Serialize)]
struct TopicKnowledgeGroup {
    pub project: Option<String>,
    pub topic_id: Option<Uuid>,
    pub topic_key: String,
    pub topic_title: String,
    pub description: Option<String>,
    pub memories: Vec<PromptMemoryRecallItem>,
}

#[derive(Serialize)]
struct TopicKnowledgeResponse {
    pub ok: bool,
    pub project: Option<String>,
    pub topic_count: usize,
    pub knowledge_count: usize,
    pub topics: Vec<TopicKnowledgeGroup>,
    pub source_runs: Vec<PromptRunListItem>,
}

#[derive(Clone, Debug, Serialize)]
struct ProjectTagSummary {
    pub tag: String,
    pub label: String,
    pub run_count: usize,
}

#[derive(Clone, Debug, Serialize)]
struct OutcomeSummary {
    pub outcome: String,
    pub run_count: usize,
}

#[derive(Clone, Debug, Serialize)]
struct PromptMemoryCoverage {
    pub linked_run_count: usize,
    pub unlinked_run_count: usize,
}

#[derive(Clone, Debug, Serialize)]
struct ProjectContext {
    pub project: String,
    pub analyzed_run_count: usize,
    pub latest_activity_at: Option<chrono::DateTime<chrono::Utc>>,
    pub current_session_id: Option<String>,
    pub current_prompt_memory: Option<PromptMemoryContext>,
    pub topics: Vec<TopicKnowledgeGroup>,
    pub active_prompt_memories: Vec<PromptMemoryRecallItem>,
    pub current_focus_summary: String,
    pub top_tags: Vec<ProjectTagSummary>,
    pub recent_prompt_runs: Vec<PromptRunListItem>,
    pub outcome_counts: Vec<OutcomeSummary>,
    pub prompt_memory_coverage: PromptMemoryCoverage,
    pub total_tool_call_count: usize,
}

#[derive(Serialize)]
struct ProjectContextResponse {
    pub ok: bool,
    pub project_context: ProjectContext,
}

#[derive(Clone, Debug, Serialize)]
struct SimilarWorkMatch {
    pub prompt_run: PromptRunListItem,
    pub similarity_score: f32,
    pub run_kind: String,
    pub explanation: String,
    pub matched_terms: Vec<String>,
    pub matched_tags: Vec<String>,
    pub match_reasons: Vec<String>,
    pub hybrid_scores: HybridScoreExplanation,
}

#[derive(Clone, Debug, Serialize)]
struct SimilarPromptMemoryMatch {
    pub prompt_memory: PromptMemoryRecallItem,
    pub similarity_score: f32,
    pub explanation: String,
    pub matched_terms: Vec<String>,
    pub match_reasons: Vec<String>,
    pub hybrid_scores: HybridScoreExplanation,
}

#[derive(Clone, Debug, Default)]
struct HybridSearchScores {
    bm25_score: f32,
    vector_score: f32,
    rrf_score: f32,
    bm25_rank: Option<usize>,
    vector_rank: Option<usize>,
    matched_terms: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
struct HybridScoreExplanation {
    pub bm25_score: f32,
    pub vector_score: f32,
    pub rrf_score: f32,
    pub bm25_rank: Option<usize>,
    pub vector_rank: Option<usize>,
}

#[derive(Clone, Debug, Serialize)]
struct RecallExplanation {
    pub strategy: String,
    pub query_terms: Vec<String>,
    pub query_phrases: Vec<String>,
    pub ranking_signals: Vec<String>,
}

#[derive(Serialize)]
struct SimilarWorkResponse {
    pub ok: bool,
    pub project: Option<String>,
    pub query: String,
    pub analyzed_run_count: usize,
    pub analyzed_prompt_memory_count: usize,
    pub recall_explanation: RecallExplanation,
    pub matched_topics: Vec<TopicKnowledgeGroup>,
    pub similar_prompt_memories: Vec<SimilarPromptMemoryMatch>,
    pub similar_runs: Vec<SimilarWorkMatch>,
    pub recall_context: context::RecallContext,
    pub run_candidate_coverage: candidates::Coverage,
}

#[derive(Clone, Debug, Serialize)]
struct ActivityRunItem {
    pub id: Uuid,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub run_kind: String,
    pub request_summary: String,
    pub response_summary: Option<String>,
    pub source_tags: Vec<String>,
    pub tool_call_count: usize,
}

#[derive(Clone, Debug, Serialize)]
struct ActivityTopicCluster {
    pub topic: String,
    pub label: String,
    pub run_count: usize,
    pub representative_runs: Vec<ActivityRunItem>,
}

#[derive(Clone, Debug, Serialize)]
struct RunKindSummary {
    pub run_kind: String,
    pub run_count: usize,
}

#[derive(Clone, Debug, Serialize)]
struct ProjectActivitySummary {
    pub project: String,
    pub analyzed_run_count: usize,
    pub latest_activity_at: Option<chrono::DateTime<chrono::Utc>>,
    pub activity_summary: String,
    pub topic_clusters: Vec<ActivityTopicCluster>,
    pub run_kind_counts: Vec<RunKindSummary>,
    pub key_decisions: Vec<ActivityRunItem>,
    pub completed_changes: Vec<ActivityRunItem>,
    pub debugging_runs: Vec<ActivityRunItem>,
    pub verification_runs: Vec<ActivityRunItem>,
}

#[derive(Serialize)]
struct ProjectActivitySummaryResponse {
    pub ok: bool,
    pub project_activity: ProjectActivitySummary,
}

#[derive(Clone, Debug, Serialize)]
struct PromptRunDetail {
    pub prompt_run: PromptRun,
    pub prompt_memory: Option<PromptMemory>,
    pub linked_prompt_memories: Vec<PromptMemoryRecallItem>,
    pub prompt_run_tags: Vec<PromptRunTag>,
    pub tool_calls: Vec<Value>,
    pub tool_call_count: usize,
    pub tool_call_saved_count: usize,
}

#[derive(Serialize)]
struct PromptRunDetailResponse {
    pub ok: bool,
    pub prompt_run_detail: PromptRunDetail,
}

#[async_trait]
impl McpTool for ListProjectPromptRunsTool {
    fn definition(&self) -> ToolDefinition {
        tool_definition(
            "memory_list_project_prompt_runs",
            "List Project Prompt Runs",
            "List the most recent prompt runs for one project, with lightweight summaries for quick recall.",
            object_schema(
                json!({
                    "project": { "type": "string" },
                    "prompt_memory_id": { "type": "string", "format": "uuid" },
                    "session_id": { "type": "string" },
                    "source": { "type": "string" },
                    "outcome": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                    "cursor": {
                        "type": "object",
                        "description": "Use next_cursor from the previous response to fetch older prompt runs on the timeline.",
                        "properties": {
                            "before_created_at": { "type": "string" },
                            "before_id": { "type": "string", "format": "uuid" }
                        },
                        "required": ["before_created_at", "before_id"]
                    }
                }),
                &["project"],
            ),
            object_schema(
                json!({
                    "ok": { "type": "boolean" },
                    "project": { "type": "string" },
                    "prompt_runs": { "type": "array" },
                    "has_more": { "type": "boolean" },
                    "next_cursor": { "type": ["object", "null"] },
                    "page_limit": { "type": "integer" }
                }),
                &["ok", "project", "prompt_runs", "has_more", "page_limit"],
            ),
            read_only_annotations(),
        )
    }

    async fn call(&self, state: Arc<AppState>, arguments: Option<Value>) -> Result<CallToolResult> {
        let request: ListProjectPromptRunsRequest = decode_arguments(arguments)?;
        ensure!(
            !request.project.trim().is_empty(),
            "project must not be empty"
        );

        let page = fetch_project_prompt_runs_page(state.as_ref(), &request).await?;

        let items = page
            .prompt_runs
            .iter()
            .map(prompt_run_list_item)
            .collect::<Vec<_>>();

        success_result(
            format!(
                "Listed {} prompt runs for project {}.",
                items.len(),
                request.project
            ),
            ProjectPromptRunListResponse {
                ok: true,
                project: request.project,
                prompt_runs: items,
                has_more: page.has_more,
                next_cursor: page.next_cursor,
                page_limit: page.page_limit,
            },
        )
    }
}

const PROMPT_RUN_PAGE_SIZE: u64 = 50;

struct PromptRunPage {
    prompt_runs: Vec<PromptRun>,
    has_more: bool,
    next_cursor: Option<PromptRunPageCursor>,
    page_limit: u64,
}

async fn fetch_project_prompt_runs_page(
    state: &AppState,
    request: &ListProjectPromptRunsRequest,
) -> Result<PromptRunPage> {
    let total_limit = normalize_limit(request.limit);
    let fetch_limit = total_limit.saturating_add(1);
    let mut prompt_runs = Vec::new();
    let mut before_created_at = request
        .cursor
        .as_ref()
        .map(|cursor| cursor.before_created_at.clone());
    let mut before_id = request
        .cursor
        .as_ref()
        .map(|cursor| cursor.before_id.to_string());

    while (prompt_runs.len() as u64) < fetch_limit {
        let remaining = fetch_limit.saturating_sub(prompt_runs.len() as u64);
        let page_limit = remaining.min(PROMPT_RUN_PAGE_SIZE);
        let page = state
            .timeline_reader
            .as_ref()
            .fetch(RecallRunQuery(PromptRunReadQuery {
                ids: Vec::new(),
                id: None,
                prompt_memory_id: request.prompt_memory_id.map(|value| value.to_string()),
                session_id: request.session_id.clone(),
                project: Some(request.project.clone()),
                source: request.source.clone(),
                outcome: request.outcome.clone(),
                before_created_at: before_created_at.clone(),
                before_id: before_id.clone(),
                order: PROMPT_RUN_ORDER_LATEST.to_string(),
                limit: page_limit,
            }))
            .await?;

        let Some(last_prompt_run) = page.last() else {
            break;
        };

        let page_len = page.len();
        let cursor = prompt_run_page_cursor(last_prompt_run);
        prompt_runs.extend(page);
        before_created_at = Some(cursor.before_created_at);
        before_id = Some(cursor.before_id.to_string());

        if page_len < page_limit as usize {
            break;
        }
    }

    let has_more = (prompt_runs.len() as u64) > total_limit;
    if has_more {
        prompt_runs.truncate(total_limit as usize);
    }
    let next_cursor = if has_more {
        prompt_runs.last().map(prompt_run_page_cursor)
    } else {
        None
    };

    Ok(PromptRunPage {
        prompt_runs,
        has_more,
        next_cursor,
        page_limit: total_limit,
    })
}

/// 生成基于 `created_at + id` 的稳定分页游标。
///
/// `prompt_runs.created_at` 在 MySQL 中按东八区 `DATETIME(6)` 保存，
/// 这里保持相同格式，避免翻页时的时区和精度偏差。
fn prompt_run_page_cursor(prompt_run: &PromptRun) -> PromptRunPageCursor {
    let east8 = chrono::FixedOffset::east_opt(8 * 60 * 60).expect("valid east-8 offset");
    let created_at = prompt_run
        .created_at
        .with_timezone(&east8)
        .format("%Y-%m-%d %H:%M:%S%.6f")
        .to_string();
    PromptRunPageCursor {
        before_created_at: created_at,
        before_id: prompt_run.id,
    }
}

#[async_trait]
impl McpTool for GetCurrentProjectContextTool {
    fn definition(&self) -> ToolDefinition {
        tool_definition(
            "memory_get_current_project_context",
            "Get Current Project Context",
            "Summarize one project's current working context from active prompt_memories, recent prompt runs, and persisted prompt_run_tags.",
            object_schema(
                json!({
                    "project": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100 },
                    "recent_run_limit": { "type": "integer", "minimum": 1, "maximum": 10 }
                }),
                &["project"],
            ),
            object_schema(
                json!({
                    "ok": { "type": "boolean" },
                    "project_context": { "type": "object" }
                }),
                &["ok", "project_context"],
            ),
            read_only_annotations(),
        )
    }

    async fn call(&self, state: Arc<AppState>, arguments: Option<Value>) -> Result<CallToolResult> {
        let request: GetCurrentProjectContextRequest = decode_arguments(arguments)?;
        ensure!(
            !request.project.trim().is_empty(),
            "project must not be empty"
        );
        let context_limit = normalize_context_limit(request.limit);

        // 这里先拿一小段最近 run，当成“当前项目上下文”的可信窗口，
        // 避免把很久以前的历史工作混进当前主线判断里。
        let mut prompt_runs = state
            .timeline_reader
            .as_ref()
            .fetch(RecallRunQuery(PromptRunReadQuery {
                ids: Vec::new(),
                id: None,
                prompt_memory_id: None,
                session_id: None,
                project: Some(request.project.clone()),
                source: None,
                outcome: None,
                before_created_at: None,
                before_id: None,
                order: PROMPT_RUN_ORDER_LATEST.to_string(),
                limit: context_limit,
            }))
            .await?;
        prompt_runs.sort_by(|left, right| right.created_at.cmp(&left.created_at));

        // 当前 prompt memory 直接取最近窗口里最先出现的关联记录。
        // 这个策略很朴素，但足够稳定，也能和现在的 cwd 绑定方式对齐。
        let current_prompt_memory = match prompt_runs.iter().find_map(|run| run.prompt_memory_id) {
            Some(prompt_memory_id) => state
                .timeline_reader
                .fetch(RecallTopicMemoryQuery(PromptMemoryReadQuery::by_id(
                    prompt_memory_id.to_string(),
                )))
                .await?
                .into_iter()
                .next()
                .map(|prompt_memory| PromptMemoryContext {
                    id: prompt_memory.id,
                    scope_key: prompt_memory.scope_key,
                    title: prompt_memory.title,
                    rationale: prompt_memory.rationale,
                }),
            None => None,
        };
        let prompt_run_tags =
            fetch_recall_run_tags(&state, Some(&request.project), &prompt_runs).await?;
        let memory_topics =
            fetch_project_memory_topics(state.clone(), &request.project, 100).await?;
        let topics_by_id = memory_topics
            .iter()
            .map(|topic| (topic.id, topic.clone()))
            .collect::<HashMap<_, _>>();
        let active_prompt_memories: Vec<_> = state
            .timeline_reader
            .fetch(RecallMemoryQuery {
                memory_id: None,
                project: Some(request.project.clone()),
                search_terms: Vec::new(),
                limit: context_limit,
                context_order: true,
            })
            .await?
            .into_iter()
            .map(|memory| memory)
            .collect();
        let memory_sources =
            fetch_project_prompt_memory_sources(state.clone(), &request.project, 1_000).await?;
        let source_runs_by_memory = group_source_run_ids_by_memory(&memory_sources);
        let active_prompt_memory_items = active_prompt_memories
            .iter()
            .map(|memory| {
                prompt_memory_recall_item_enriched(memory, &topics_by_id, &source_runs_by_memory)
            })
            .collect::<Vec<_>>();
        let topics = build_topic_knowledge_groups(
            &active_prompt_memories,
            &topics_by_id,
            &source_runs_by_memory,
            None,
        );
        let top_tags = top_project_tags(&prompt_runs, &prompt_run_tags, 5);
        let recent_run_limit = normalize_recent_run_limit(request.recent_run_limit);
        let recent_prompt_runs = prompt_runs
            .iter()
            .take(recent_run_limit)
            .map(prompt_run_list_item)
            .collect::<Vec<_>>();
        let outcome_counts = summarize_outcomes(&prompt_runs);
        let linked_run_ids = memory_sources
            .iter()
            .map(|source| source.prompt_run_id)
            .collect::<HashSet<_>>();
        let linked_run_count = prompt_runs
            .iter()
            .filter(|run| run.prompt_memory_id.is_some() || linked_run_ids.contains(&run.id))
            .count();
        let current_focus_summary = summarize_project_focus(
            &request.project,
            &prompt_runs,
            current_prompt_memory.as_ref(),
            &active_prompt_memory_items,
            &top_tags,
        );

        success_result(
            format!("Loaded current project context for {}.", request.project),
            ProjectContextResponse {
                ok: true,
                project_context: ProjectContext {
                    project: request.project,
                    analyzed_run_count: prompt_runs.len(),
                    latest_activity_at: prompt_runs.first().map(|run| run.created_at),
                    current_session_id: prompt_runs.iter().find_map(|run| run.session_id.clone()),
                    current_prompt_memory,
                    topics,
                    active_prompt_memories: active_prompt_memory_items,
                    current_focus_summary,
                    top_tags,
                    recent_prompt_runs,
                    outcome_counts,
                    prompt_memory_coverage: PromptMemoryCoverage {
                        linked_run_count,
                        unlinked_run_count: prompt_runs.len().saturating_sub(linked_run_count),
                    },
                    total_tool_call_count: prompt_runs
                        .iter()
                        .map(|run| tool_call_count(&run.metadata))
                        .sum(),
                },
            },
        )
    }
}

#[async_trait]
impl McpTool for FindSimilarWorkTool {
    fn definition(&self) -> ToolDefinition {
        tool_definition(
            "memory_find_similar_work",
            "Find Similar Work",
            "Find historical background memories together with original source runs and possible follow-ups. Memories explain background; check related request/response originals before stating the current status. Newer or same-session records alone do not prove a state change.",
            object_schema(
                json!({
                    "project": { "type": ["string", "null"], "description": "传入项目名时仅检索该项目，省略时跨全部项目检索长期记忆与历史记录。" },
                    "query": { "type": "string" },
                    "prompt_memory_id": { "type": "string", "format": "uuid" },
                    "session_id": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "description": "近期记忆和 run 各自的候选条数，默认 20。另取历史记忆关键词候选 100～200 条、历史 run 请求/摘要关键词候选 40～100 条，并补前 3 张命中记忆各 6～20 条来源 run；去重后统一排序，跨项目关键词候选交替选取。" },
                    "result_limit": { "type": "integer", "minimum": 1, "maximum": 10 }
                }),
                &["query"],
            ),
            object_schema(
                json!({
                    "ok": { "type": "boolean" },
                    "project": { "type": ["string", "null"] },
                    "query": { "type": "string" },
                    "analyzed_run_count": { "type": "integer" },
                    "analyzed_prompt_memory_count": { "type": "integer" },
                    "recall_explanation": { "type": "object" },
                    "matched_topics": { "type": "array" },
                    "similar_prompt_memories": { "type": "array" },
                    "similar_runs": { "type": "array" },
                    "run_candidate_coverage": { "type": "object", "description": "近期、历史关键词和记忆来源候选的数量与失败警告；complete_history=false，候选窗口有界。" },
                    "recall_context": { "type": "object", "description": "历史背景与原始证据：backgrounds 关联来源和可能的后续记录，runs 提供 request/response 原文及截断标记。按 guidance 核对同一对象、环境和明确结果后回答；不代表全量历史或自动确认的最新状态。" }
                }),
                &[
                    "ok",
                    "project",
                    "query",
                    "analyzed_run_count",
                    "analyzed_prompt_memory_count",
                    "recall_explanation",
                    "matched_topics",
                    "similar_prompt_memories",
                    "similar_runs",
                    "recall_context",
                ],
            ),
            read_only_annotations(),
        )
    }

    async fn call(&self, state: Arc<AppState>, arguments: Option<Value>) -> Result<CallToolResult> {
        let request: FindSimilarWorkRequest = decode_arguments(arguments)?;
        let project = non_empty(request.project);
        ensure!(!request.query.trim().is_empty(), "query must not be empty");
        let limit = normalize_limit(request.limit);
        let query_terms = search_terms(&request.query);

        let run_scope = PromptRunReadQuery {
            id: None,
            prompt_memory_id: request.prompt_memory_id.map(|id| id.to_string()),
            project: project.clone(),
            session_id: request.session_id.clone(),
            limit,
            ..PromptRunReadQuery::by_id("")
        };
        let mut history_scope = run_scope.clone();
        history_scope.limit = limit.clamp(40, 100);
        let (recent_runs, historical_runs, prompt_memories) = tokio::join!(
            state.timeline_reader.fetch(RecallRunSearchQuery {
                runs: run_scope.clone(),
                search_terms: Vec::new()
            }),
            candidates::fetch(
                &state,
                history_scope,
                memory_recall_terms(&request.query, &query_terms)
            ),
            state.timeline_reader.fetch(RecallMemoryQuery {
                // A global ID lookup can reach a memory outside the recent window.
                // Scoped searches keep their existing project corpus for hybrid scoring.
                memory_id: request
                    .prompt_memory_id
                    .filter(|_| project.is_none())
                    .map(|id| id.to_string()),
                project: project.clone(),
                search_terms: if request.prompt_memory_id.is_none() {
                    memory_recall_terms(&request.query, &query_terms)
                } else {
                    Vec::new()
                },
                limit,
                context_order: false,
            }),
        );
        let prompt_memories = prompt_memories?;
        let (topics_by_id, source_runs_by_memory) =
            recall_memory_links(&state, project.as_deref(), &prompt_memories).await?;

        // 查询先拆成关键词和短语；结构化标签直接来自 prompt_run_tags。
        let query_phrases = search_phrases(&request.query, &query_terms);
        let prompt_memory_docs = prompt_memories
            .iter()
            .map(|memory| {
                let topic = catalog_topic(memory, &topics_by_id);
                (
                    memory.id.to_string(),
                    prompt_memory_hybrid_text(memory, topic),
                )
            })
            .collect::<Vec<_>>();
        let prompt_memory_hybrid_scores = hybrid_search_scores(&request.query, &prompt_memory_docs);
        let mut similar_prompt_memories = prompt_memories
            .iter()
            .filter(|memory| {
                request
                    .prompt_memory_id
                    .map(|prompt_memory_id| prompt_memory_id == memory.id)
                    .unwrap_or(true)
            })
            .filter_map(|memory| {
                let hybrid_scores = prompt_memory_hybrid_scores
                    .get(&memory.id.to_string())
                    .cloned()
                    .unwrap_or_default();
                score_similar_prompt_memory(
                    memory,
                    &topics_by_id,
                    &source_runs_by_memory,
                    &request.query,
                    &query_terms,
                    &query_phrases,
                    &hybrid_scores,
                )
            })
            .collect::<Vec<_>>();
        similar_prompt_memories.sort_by(|left, right| {
            // Fixed half-point bands make near-equal semantic scores use activity,
            // without arbitrary verification/environment bonuses or non-transitive ties.
            let rank = |m: &SimilarPromptMemoryMatch| {
                (
                    (m.similarity_score * 2.0).round() as i64,
                    m.prompt_memory.updated_at,
                    m.prompt_memory.id,
                )
            };
            rank(right).cmp(&rank(left))
        });
        let result_limit = normalize_result_limit(request.result_limit);
        if let Some(best) = similar_prompt_memories.first().map(|m| m.similarity_score) {
            let floor = 6.0_f32.max(best * 0.20);
            similar_prompt_memories.retain(|m| m.similarity_score >= floor);
        }
        similar_prompt_memories.truncate(result_limit);
        let matched_memory_ids = similar_prompt_memories
            .iter()
            .map(|item| item.prompt_memory.id)
            .collect::<HashSet<_>>();
        let mut matched_topics = build_topic_knowledge_groups(
            &prompt_memories,
            &topics_by_id,
            &source_runs_by_memory,
            Some(&matched_memory_ids),
        );

        let scores: HashMap<_, _> = similar_prompt_memories
            .iter()
            .map(|m| (m.prompt_memory.id, m.similarity_score))
            .collect();
        let topic_score = |topic: &TopicKnowledgeGroup| {
            topic
                .memories
                .iter()
                .filter_map(|m| scores.get(&m.id))
                .copied()
                .fold(0.0_f32, f32::max)
        };
        for topic in &mut matched_topics {
            topic.memories.sort_by(|a, b| {
                scores[&b.id]
                    .total_cmp(&scores[&a.id])
                    .then_with(|| b.updated_at.cmp(&a.updated_at))
                    .then_with(|| b.id.cmp(&a.id))
            });
        }
        matched_topics.sort_by(|a, b| {
            topic_score(b).total_cmp(&topic_score(a)).then_with(|| {
                b.memories
                    .first()
                    .map(|m| m.updated_at)
                    .cmp(&a.memories.first().map(|m| m.updated_at))
            })
        });

        let (prompt_runs, run_candidate_coverage) = candidates::merge(
            &state,
            &run_scope,
            recent_runs?,
            historical_runs,
            &similar_prompt_memories,
        )
        .await;
        let prompt_run_tags =
            fetch_recall_run_tags(&state, project.as_deref(), &prompt_runs).await?;
        let tags_by_prompt_run = group_tags_by_prompt_run(&prompt_runs, &prompt_run_tags);

        let prompt_run_docs = prompt_runs
            .iter()
            .map(|prompt_run| {
                let tags = tags_by_prompt_run
                    .get(&prompt_run.id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                (
                    prompt_run.id.to_string(),
                    prompt_run_hybrid_text(prompt_run, tags),
                )
            })
            .collect::<Vec<_>>();
        let prompt_run_hybrid_scores = hybrid_search_scores(&request.query, &prompt_run_docs);
        let mut similar_runs = prompt_runs
            .iter()
            .enumerate()
            .filter_map(|(index, prompt_run)| {
                let tags = tags_by_prompt_run
                    .get(&prompt_run.id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                score_similar_work(
                    prompt_run,
                    tags,
                    &request.query,
                    &query_terms,
                    &query_phrases,
                    index,
                    prompt_run_hybrid_scores
                        .get(&prompt_run.id.to_string())
                        .cloned()
                        .unwrap_or_default(),
                )
            })
            .collect::<Vec<_>>();
        similar_runs.sort_by(|left, right| {
            right
                .similarity_score
                .partial_cmp(&left.similarity_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| right.prompt_run.created_at.cmp(&left.prompt_run.created_at))
        });
        if let Some(best) = similar_runs.first().map(|r| r.similarity_score) {
            similar_runs.retain(|r| r.similarity_score >= 6.0_f32.max(best * 0.20));
        }
        similar_runs.truncate(result_limit);

        let recall_context = context::load(
            &state,
            &similar_prompt_memories,
            &similar_runs,
            &request.query,
            request.session_id.as_deref(),
        )
        .await;

        success_result(
            format!(
                "Found {} similar prompt runs in {}.",
                similar_runs.len(),
                project.as_deref().unwrap_or("all projects")
            ),
            SimilarWorkResponse {
                ok: true,
                project,
                query: request.query,
                analyzed_run_count: prompt_runs.len(),
                analyzed_prompt_memory_count: prompt_memories.len(),
                recall_explanation: build_recall_explanation(&query_terms, &query_phrases),
                matched_topics,
                similar_prompt_memories,
                similar_runs,
                recall_context,
                run_candidate_coverage,
            },
        )
    }
}

#[async_trait]
impl McpTool for GetTopicKnowledgeTool {
    fn definition(&self) -> ToolDefinition {
        tool_definition(
            "memory_get_topic_knowledge",
            "Get Topic Knowledge",
            "Browse topics and complete independent memory cards with source prompt runs, ordered by recent updates.",
            object_schema(
                json!({
                    "project": { "type": ["string", "null"], "description": "传入项目名时查看该项目的话题，省略时跨全部项目浏览或按标识下钻。" },
                    "topic_key": { "type": "string" },
                    "topic_id": { "type": "string", "format": "uuid" },
                    "include_inactive": { "type": "boolean" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
                }),
                &[],
            ),
            object_schema(
                json!({
                    "ok": { "type": "boolean" },
                    "project": { "type": ["string", "null"] },
                    "topic_count": { "type": "integer" },
                    "knowledge_count": { "type": "integer" },
                    "topics": { "type": "array" },
                    "source_runs": { "type": "array" }
                }),
                &[
                    "ok",
                    "project",
                    "topic_count",
                    "knowledge_count",
                    "topics",
                    "source_runs",
                ],
            ),
            read_only_annotations(),
        )
    }

    async fn call(&self, state: Arc<AppState>, arguments: Option<Value>) -> Result<CallToolResult> {
        let request: GetTopicKnowledgeRequest = decode_arguments(arguments)?;
        let project = non_empty(request.project);
        let limit = request.limit.unwrap_or(50).clamp(1, 100);
        let is_scoped_drilldown = request.topic_key.is_some() || request.topic_id.is_some();
        let include_inactive = request
            .include_inactive
            .unwrap_or(project.is_some() || is_scoped_drilldown);
        let memories = state
            .timeline_reader
            .fetch(RecallTopicMemoryQuery(PromptMemoryReadQuery {
                id: None,
                topic_key: request
                    .topic_key
                    .as_deref()
                    .filter(|_| request.topic_id.is_none())
                    .map(normalize_topic_key),
                topic_id: request.topic_id.map(|id| id.to_string()),
                scope_key: None,
                project: project.clone(),
                status: None,
                include_inactive,
                limit,
            }))
            .await?;
        let (topics_by_id, source_runs_by_memory) =
            recall_memory_links(&state, project.as_deref(), &memories).await?;
        let topics =
            build_topic_knowledge_groups(&memories, &topics_by_id, &source_runs_by_memory, None);

        let mut source_runs = Vec::new();
        if is_scoped_drilldown {
            let mut seen = HashSet::new();
            let ids: Vec<_> = memories
                .iter()
                .filter_map(|m| source_runs_by_memory.get(&m.id))
                .flatten()
                .filter(|id| seen.insert(**id))
                .take(30)
                .map(Uuid::to_string)
                .collect();
            if !ids.is_empty() {
                let runs = state
                    .timeline_reader
                    .fetch(RecallRunQuery(PromptRunReadQuery {
                        ids,
                        id: None,
                        project: project.clone(),
                        prompt_memory_id: None,
                        session_id: None,
                        source: None,
                        outcome: None,
                        before_created_at: None,
                        before_id: None,
                        order: PROMPT_RUN_ORDER_LATEST.into(),
                        limit: 30,
                    }))
                    .await?;
                source_runs = runs.iter().map(prompt_run_list_item).collect();
            }
        }

        success_result(
            format!(
                "Loaded {} topics ({} knowledge points) in {}.",
                topics.len(),
                memories.len(),
                project.as_deref().unwrap_or("all projects")
            ),
            TopicKnowledgeResponse {
                ok: true,
                project,
                topic_count: topics.len(),
                knowledge_count: memories.len(),
                topics,
                source_runs,
            },
        )
    }
}

#[async_trait]
impl McpTool for SummarizeProjectActivityTool {
    fn definition(&self) -> ToolDefinition {
        tool_definition(
            "memory_summarize_project_activity",
            "Summarize Project Activity",
            "Summarize recent project activity from prompt runs and persisted prompt_run_tags, grouped by themes, run kinds, decisions, implementation work, debugging, and verification.",
            object_schema(
                json!({
                    "project": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                    "cluster_limit": { "type": "integer", "minimum": 1, "maximum": 8 },
                    "run_limit": { "type": "integer", "minimum": 1, "maximum": 10 }
                }),
                &["project"],
            ),
            object_schema(
                json!({
                    "ok": { "type": "boolean" },
                    "project_activity": { "type": "object" }
                }),
                &["ok", "project_activity"],
            ),
            read_only_annotations(),
        )
    }

    async fn call(&self, state: Arc<AppState>, arguments: Option<Value>) -> Result<CallToolResult> {
        let request: SummarizeProjectActivityRequest = decode_arguments(arguments)?;
        ensure!(
            !request.project.trim().is_empty(),
            "project must not be empty"
        );

        let mut prompt_runs = state
            .timeline_reader
            .as_ref()
            .fetch(RecallRunQuery(PromptRunReadQuery {
                ids: Vec::new(),
                id: None,
                prompt_memory_id: None,
                session_id: None,
                project: Some(request.project.clone()),
                source: None,
                outcome: None,
                before_created_at: None,
                before_id: None,
                order: PROMPT_RUN_ORDER_LATEST.to_string(),
                limit: normalize_limit(request.limit),
            }))
            .await?;
        prompt_runs.sort_by(|left, right| right.created_at.cmp(&left.created_at));

        let prompt_run_tags =
            fetch_recall_run_tags(&state, Some(&request.project), &prompt_runs).await?;
        let tags_by_prompt_run = group_tags_by_prompt_run(&prompt_runs, &prompt_run_tags);
        let cluster_limit = normalize_cluster_limit(request.cluster_limit);
        let run_limit = normalize_result_limit(request.run_limit);
        let top_tags = top_project_tags(&prompt_runs, &prompt_run_tags, cluster_limit);
        let topic_clusters =
            activity_topic_clusters(&prompt_runs, &tags_by_prompt_run, &top_tags, run_limit);
        let run_kind_counts = summarize_run_kinds(&prompt_runs, &tags_by_prompt_run);
        let key_decisions = activity_runs_by_predicate(
            &prompt_runs,
            &tags_by_prompt_run,
            run_limit,
            is_key_decision_run,
        );
        let completed_changes = activity_runs_by_kind(
            &prompt_runs,
            &tags_by_prompt_run,
            "implementation",
            run_limit,
        );
        let debugging_runs =
            activity_runs_by_kind(&prompt_runs, &tags_by_prompt_run, "debugging", run_limit);
        let verification_runs =
            activity_runs_by_kind(&prompt_runs, &tags_by_prompt_run, "verification", run_limit);
        let activity_summary = summarize_project_activity_focus(
            &request.project,
            &prompt_runs,
            &top_tags,
            &run_kind_counts,
        );

        success_result(
            format!("Summarized project activity for {}.", request.project),
            ProjectActivitySummaryResponse {
                ok: true,
                project_activity: ProjectActivitySummary {
                    project: request.project,
                    analyzed_run_count: prompt_runs.len(),
                    latest_activity_at: prompt_runs.first().map(|run| run.created_at),
                    activity_summary,
                    topic_clusters,
                    run_kind_counts,
                    key_decisions,
                    completed_changes,
                    debugging_runs,
                    verification_runs,
                },
            },
        )
    }
}

#[async_trait]
impl McpTool for GetPromptRunDetailTool {
    fn definition(&self) -> ToolDefinition {
        tool_definition(
            "memory_get_prompt_run_detail",
            "Get Prompt Run Detail",
            "Fetch one prompt run by its exact ID, with full stored request/response, feedback, and unabridged metadata at prompt_run_detail.prompt_run.metadata. Use this to inspect capture context, cwd/model, custom metadata, or recorded tool inputs/outputs after recall. Includes tags and optional linked memories. Returns what was stored; missing or capture-truncated data cannot be reconstructed.",
            object_schema(
                json!({
                    "prompt_run_id": { "type": "string", "format": "uuid", "description": "Exact run ID from recall, source_run_ids, or the project timeline." },
                    "include_prompt_memory": { "type": "boolean", "default": true, "description": "Include associated memory cards. Setting false still returns the full run, metadata, tags, and recorded tool calls." }
                }),
                &["prompt_run_id"],
            ),
            object_schema(
                json!({
                    "ok": { "type": "boolean" },
                    "prompt_run_detail": {
                        "type": "object",
                        "properties": {
                            "prompt_run": {
                                "type": "object",
                                "description": "Full stored run. This detail lookup does not apply recall text budgets or metadata projection.",
                                "properties": {
                                    "id": { "type": "string", "format": "uuid" },
                                    "request_text": { "type": "string", "description": "Full stored request; a missing-capture placeholder may be present." },
                                    "response_text": { "type": ["string", "null"], "description": "Full stored response, or null if not captured." },
                                    "response_summary": { "type": ["string", "null"] },
                                    "feedback": { "type": ["string", "null"] },
                                    "metadata": { "description": "Complete stored JSON, including any custom fields, capture context, tool_calls and derived digest. Field availability depends on capture. Digest/tag summaries do not override original evidence." }
                                },
                                "required": ["id", "request_text", "response_text", "response_summary", "feedback", "metadata"],
                                "additionalProperties": true
                            },
                            "prompt_memory": { "type": ["object", "null"] },
                            "linked_prompt_memories": { "type": "array", "items": { "type": "object" } },
                            "prompt_run_tags": { "type": "array", "items": { "type": "object" } },
                            "tool_calls": { "type": "array", "items": {}, "description": "Convenience view of the saved metadata.tool_calls array; only captured entries are available." },
                            "tool_call_count": { "type": "integer", "description": "Maximum of the recorded total and the saved array length; may exceed tool_call_saved_count." },
                            "tool_call_saved_count": { "type": "integer", "description": "Number of tool call entries actually saved and returned." }
                        },
                        "required": ["prompt_run", "prompt_memory", "linked_prompt_memories", "prompt_run_tags", "tool_calls", "tool_call_count", "tool_call_saved_count"],
                        "additionalProperties": false
                    }
                }),
                &["ok", "prompt_run_detail"],
            ),
            read_only_annotations(),
        )
    }

    async fn call(&self, state: Arc<AppState>, arguments: Option<Value>) -> Result<CallToolResult> {
        let request: GetPromptRunDetailRequest = decode_arguments(arguments)?;
        let prompt_run = fetch_prompt_run(state.clone(), request.prompt_run_id).await?;

        let prompt_memory = if request.include_prompt_memory.unwrap_or(true) {
            match prompt_run.prompt_memory_id {
                Some(prompt_memory_id) => {
                    fetch_prompt_memory(state.clone(), prompt_memory_id).await?
                }
                None => None,
            }
        } else {
            None
        };

        let mut linked_prompt_memories = Vec::new();
        if request.include_prompt_memory.unwrap_or(true) {
            let sources = fetch_prompt_memory_sources_by_run(state.clone(), prompt_run.id).await?;
            let mut memory_ids = sources
                .iter()
                .map(|source| source.prompt_memory_id)
                .collect::<Vec<_>>();
            if let Some(primary_id) = prompt_run.prompt_memory_id {
                if !memory_ids.contains(&primary_id) {
                    memory_ids.insert(0, primary_id);
                }
            }
            let topics_by_id = match prompt_run.project.as_deref() {
                Some(project) => fetch_project_memory_topics(state.clone(), project, 100)
                    .await?
                    .into_iter()
                    .map(|topic| (topic.id, topic))
                    .collect::<HashMap<_, _>>(),
                None => HashMap::new(),
            };
            let source_runs_by_memory = group_source_run_ids_by_memory(&sources);
            for memory_id in memory_ids.into_iter().take(20) {
                if let Some(memory) = fetch_prompt_memory(state.clone(), memory_id).await? {
                    linked_prompt_memories.push(prompt_memory_recall_item_enriched(
                        &memory,
                        &topics_by_id,
                        &source_runs_by_memory,
                    ));
                }
            }
        }

        let prompt_run_tags = state
            .timeline_reader
            .as_ref()
            .fetch(PromptRunTagReadQuery::by_prompt_run(
                prompt_run.id.to_string(),
                100,
            ))
            .await?;

        let prompt_run_id = prompt_run.id;
        let prompt_run_detail = build_prompt_run_detail(
            prompt_run,
            prompt_memory,
            linked_prompt_memories,
            prompt_run_tags,
        );

        success_result(
            format!("Loaded prompt run detail for {}.", prompt_run_id),
            PromptRunDetailResponse {
                ok: true,
                prompt_run_detail,
            },
        )
    }
}

fn build_prompt_run_detail(
    prompt_run: PromptRun,
    prompt_memory: Option<PromptMemory>,
    linked_prompt_memories: Vec<PromptMemoryRecallItem>,
    prompt_run_tags: Vec<PromptRunTag>,
) -> PromptRunDetail {
    let prompt_memory = prompt_memory.map(|mut memory| {
        if let Some(metadata) = memory.metadata.as_object_mut() {
            metadata.remove("history");
        }
        memory
    });
    let tool_calls = tool_calls(&prompt_run.metadata);
    let tool_call_saved_count = tool_calls.len();
    let tool_call_count = tool_call_count(&prompt_run.metadata);
    PromptRunDetail {
        prompt_run,
        prompt_memory,
        linked_prompt_memories,
        prompt_run_tags,
        tool_calls,
        tool_call_count,
        tool_call_saved_count,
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

async fn fetch_prompt_memory(
    state: Arc<AppState>,
    prompt_memory_id: Uuid,
) -> Result<Option<PromptMemory>> {
    Ok(state
        .timeline_reader
        .as_ref()
        .fetch(PromptMemoryReadQuery::by_id(prompt_memory_id.to_string()))
        .await?
        .into_iter()
        .next())
}

async fn fetch_recall_run_tags(
    state: &AppState,
    project: Option<&str>,
    prompt_runs: &[PromptRun],
) -> Result<Vec<PromptRunTag>> {
    if prompt_runs.is_empty() {
        return Ok(Vec::new());
    }
    let limit = ((prompt_runs.len() as u64).saturating_mul(8)).clamp(50, 2_000);
    Ok(state
        .timeline_reader
        .as_ref()
        .fetch(PromptRunTagReadQuery {
            prompt_run_ids: prompt_runs.iter().map(|run| run.id.to_string()).collect(),
            id: None,
            prompt_run_id: None,
            prompt_memory_id: None,
            project: project.map(str::to_owned),
            tag_type: None,
            tag_value: None,
            source: None,
            status: Some("active".to_string()),
            limit,
        })
        .await?)
}

// Look up links for this candidate window. A busy project's recent topics and
// evidence must not displace the metadata of a match from another project.
async fn recall_memory_links(
    state: &AppState,
    project: Option<&str>,
    memories: &[PromptMemory],
) -> Result<(HashMap<Uuid, MemoryTopic>, HashMap<Uuid, Vec<Uuid>>)> {
    if memories.is_empty() {
        return Ok((HashMap::new(), HashMap::new()));
    }
    let ids: HashSet<_> = memories.iter().filter_map(|m| m.topic_id).collect();
    let mut topics = HashMap::new();
    if !ids.is_empty() {
        let found = state
            .timeline_reader
            .fetch(MemoryTopicReadQuery {
                limit: ids.len() as u64,
                ids: ids.into_iter().map(|id| id.to_string()).collect(),
                id: None,
                project: project.map(str::to_owned),
                topic_key: None,
                status: Some("active".into()),
            })
            .await?;
        topics.extend(found.into_iter().map(|t| (t.id, t)));
    }
    let owners: HashMap<_, _> = memories
        .iter()
        .map(|m| (m.id, m.project.as_deref()))
        .collect();
    let mut sources = state
        .timeline_reader
        .fetch(PromptMemorySourceReadQuery {
            prompt_memory_ids: memories.iter().map(|m| m.id.to_string()).collect(),
            prompt_memory_id: None,
            prompt_run_id: None,
            project: project.map(str::to_owned),
            relation_role: None,
            limit: 1_000,
        })
        .await?;
    sources.retain(|s| {
        s.project.as_deref().is_none_or(|p| {
            owners
                .get(&s.prompt_memory_id)
                .copied()
                .flatten()
                .is_some_and(|owner| owner.eq_ignore_ascii_case(p))
        })
    });
    Ok((topics, group_source_run_ids_by_memory(&sources)))
}

async fn fetch_project_memory_topics(
    state: Arc<AppState>,
    project: &str,
    limit: u64,
) -> Result<Vec<MemoryTopic>> {
    Ok(state
        .timeline_reader
        .as_ref()
        .fetch(MemoryTopicReadQuery {
            ids: Vec::new(),
            id: None,
            project: Some(project.to_string()),
            topic_key: None,
            status: Some("active".to_string()),
            limit: limit.clamp(1, 200),
        })
        .await?)
}

async fn fetch_project_prompt_memory_sources(
    state: Arc<AppState>,
    project: &str,
    limit: u64,
) -> Result<Vec<PromptMemorySource>> {
    Ok(state
        .timeline_reader
        .as_ref()
        .fetch(PromptMemorySourceReadQuery {
            prompt_memory_ids: Vec::new(),
            prompt_memory_id: None,
            prompt_run_id: None,
            project: Some(project.to_string()),
            relation_role: None,
            limit: limit.clamp(1, 2_000),
        })
        .await?)
}

async fn fetch_prompt_memory_sources_by_run(
    state: Arc<AppState>,
    prompt_run_id: Uuid,
) -> Result<Vec<PromptMemorySource>> {
    Ok(state
        .timeline_reader
        .as_ref()
        .fetch(PromptMemorySourceReadQuery {
            prompt_memory_ids: Vec::new(),
            prompt_memory_id: None,
            prompt_run_id: Some(prompt_run_id.to_string()),
            project: None,
            relation_role: None,
            limit: 50,
        })
        .await?)
}

fn normalize_limit(limit: Option<u64>) -> u64 {
    match limit.unwrap_or(20) {
        0 => 20,
        value => value.min(200),
    }
}

fn normalize_context_limit(limit: Option<u64>) -> u64 {
    match limit.unwrap_or(20) {
        0 => 20,
        value => value.min(100),
    }
}

fn normalize_recent_run_limit(limit: Option<u64>) -> usize {
    match limit.unwrap_or(5) {
        0 => 5,
        value => value.min(10) as usize,
    }
}

fn normalize_cluster_limit(limit: Option<u64>) -> usize {
    match limit.unwrap_or(5) {
        0 => 5,
        value => value.min(8) as usize,
    }
}

fn normalize_result_limit(limit: Option<u64>) -> usize {
    match limit.unwrap_or(5) {
        0 => 5,
        value => value.min(10) as usize,
    }
}

fn prompt_run_list_item(prompt_run: &PromptRun) -> PromptRunListItem {
    PromptRunListItem {
        project: prompt_run.project.clone(),
        id: prompt_run.id,
        created_at: prompt_run.created_at,
        source: prompt_run.source.clone(),
        session_id: prompt_run.session_id.clone(),
        prompt_memory_id: prompt_run.prompt_memory_id,
        outcome: prompt_run.outcome.clone(),
        duration_seconds: prompt_run.duration_seconds.clone(),
        request_summary: summarize_text(&prompt_run.request_text, 120),
        response_summary: prompt_run.response_summary.clone().or_else(|| {
            prompt_run
                .response_text
                .as_deref()
                .map(|text| summarize_text(text, 120))
        }),
        tool_call_count: tool_call_count(&prompt_run.metadata),
    }
}

fn group_source_run_ids_by_memory(sources: &[PromptMemorySource]) -> HashMap<Uuid, Vec<Uuid>> {
    let mut map: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for source in sources {
        let entry = map.entry(source.prompt_memory_id).or_default();
        if !entry.contains(&source.prompt_run_id) {
            entry.push(source.prompt_run_id);
        }
    }
    map
}

fn catalog_topic<'a>(
    memory: &PromptMemory,
    topics_by_id: &'a HashMap<Uuid, MemoryTopic>,
) -> Option<&'a MemoryTopic> {
    let topic = topics_by_id.get(&memory.topic_id?)?;
    memory
        .project
        .as_deref()?
        .eq_ignore_ascii_case(&topic.project)
        .then_some(topic)
}

fn memory_topic_key(
    prompt_memory: &PromptMemory,
    topics_by_id: &HashMap<Uuid, MemoryTopic>,
) -> String {
    catalog_topic(prompt_memory, topics_by_id)
        .map(|topic| topic.topic_key.clone())
        .unwrap_or_else(|| crate::domain::UNCLASSIFIED_TOPIC_KEY.to_owned())
}

fn memory_topic_title(
    prompt_memory: &PromptMemory,
    topics_by_id: &HashMap<Uuid, MemoryTopic>,
    fallback_key: &str,
) -> String {
    catalog_topic(prompt_memory, topics_by_id)
        .map(|topic| topic.title.clone())
        .unwrap_or_else(|| {
            if fallback_key == crate::domain::UNCLASSIFIED_TOPIC_KEY {
                "待归类".to_owned()
            } else {
                fallback_key.to_owned()
            }
        })
}

fn prompt_memory_recall_item_enriched(
    prompt_memory: &PromptMemory,
    topics_by_id: &HashMap<Uuid, MemoryTopic>,
    source_runs_by_memory: &HashMap<Uuid, Vec<Uuid>>,
) -> PromptMemoryRecallItem {
    let topic_key = memory_topic_key(prompt_memory, topics_by_id);
    let topic_title = memory_topic_title(prompt_memory, topics_by_id, &topic_key);
    let source_run_ids = source_runs_by_memory
        .get(&prompt_memory.id)
        .cloned()
        .unwrap_or_default();
    PromptMemoryRecallItem {
        project: prompt_memory.project.clone(),
        id: prompt_memory.id,
        topic_id: prompt_memory.topic_id,
        topic_key: Some(topic_key),
        topic_title: Some(topic_title),
        revision_no: prompt_memory.revision_no,
        status: prompt_memory.status.clone(),
        scope_key: prompt_memory.scope_key.clone(),
        title: prompt_memory.title.clone(),
        prompt: prompt_memory.prompt.clone(),
        prompt_summary: summarize_text(&prompt_memory.prompt, 420),
        updated_at: prompt_memory.updated_at,
        rationale: prompt_memory.rationale.clone(),
        remark: prompt_memory.remark.clone(),
        source_run_ids,
        created_at: prompt_memory.created_at,
    }
}

/// Group complete independent cards by project and topic. Audit history is excluded.
fn build_topic_knowledge_groups(
    all_memories: &[PromptMemory],
    topics_by_id: &HashMap<Uuid, MemoryTopic>,
    source_runs_by_memory: &HashMap<Uuid, Vec<Uuid>>,
    matched_memory_ids: Option<&HashSet<Uuid>>,
) -> Vec<TopicKnowledgeGroup> {
    let mut groups: HashMap<(Option<String>, String), TopicKnowledgeGroup> = HashMap::new();
    for memory in all_memories {
        if matched_memory_ids.is_some_and(|ids| !ids.contains(&memory.id)) {
            continue;
        }
        let key = memory_topic_key(memory, topics_by_id);
        let topic = catalog_topic(memory, topics_by_id);
        groups
            .entry((memory.project.clone(), key.clone()))
            .or_insert_with(|| TopicKnowledgeGroup {
                project: memory.project.clone(),
                topic_id: memory.topic_id,
                topic_title: memory_topic_title(memory, topics_by_id, &key),
                topic_key: key,
                description: topic.and_then(|t| t.description.clone()),
                memories: Vec::new(),
            })
            .memories
            .push(prompt_memory_recall_item_enriched(
                memory,
                topics_by_id,
                source_runs_by_memory,
            ));
    }
    let mut groups: Vec<_> = groups.into_values().collect();
    for group in &mut groups {
        group
            .memories
            .sort_by_key(|m| std::cmp::Reverse((m.updated_at, m.id)));
    }
    groups.sort_by(|a, b| {
        b.memories
            .first()
            .map(|m| m.updated_at)
            .cmp(&a.memories.first().map(|m| m.updated_at))
            .then_with(|| a.project.cmp(&b.project))
            .then_with(|| a.topic_key.cmp(&b.topic_key))
    });
    groups
}

fn summarize_text(text: &str, max_chars: usize) -> String {
    let normalized = text
        .lines()
        .find_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.split_whitespace().collect::<Vec<_>>().join(" "))
            }
        })
        .unwrap_or_default();

    truncate(&normalized, max_chars)
}

fn truncate(text: &str, max_chars: usize) -> String {
    let chars = text.chars().collect::<Vec<_>>();
    if chars.len() <= max_chars {
        return text.to_string();
    }

    let truncated = chars[..max_chars].iter().collect::<String>();
    format!("{truncated}...")
}

fn group_tags_by_prompt_run(
    prompt_runs: &[PromptRun],
    prompt_run_tags: &[PromptRunTag],
) -> HashMap<Uuid, Vec<PromptRunTag>> {
    let projects: HashMap<_, _> = prompt_runs
        .iter()
        .map(|run| (run.id, run.project.as_deref()))
        .collect();
    let mut tags_by_prompt_run = HashMap::<Uuid, Vec<PromptRunTag>>::new();

    for tag in prompt_run_tags {
        let Some(owner) = projects.get(&tag.prompt_run_id) else {
            continue;
        };
        if tag
            .project
            .as_deref()
            .is_some_and(|project| !owner.is_some_and(|p| p.eq_ignore_ascii_case(project)))
        {
            continue;
        }
        tags_by_prompt_run
            .entry(tag.prompt_run_id)
            .or_default()
            .push(tag.clone());
    }

    tags_by_prompt_run
}

fn top_project_tags(
    prompt_runs: &[PromptRun],
    prompt_run_tags: &[PromptRunTag],
    limit: usize,
) -> Vec<ProjectTagSummary> {
    let prompt_run_ids = prompt_runs.iter().map(|run| run.id).collect::<HashSet<_>>();
    let mut counts = HashMap::<String, (String, HashSet<Uuid>)>::new();

    for tag in prompt_run_tags {
        if !prompt_run_ids.contains(&tag.prompt_run_id) {
            continue;
        }

        let key = tag_key(tag);
        let label = tag_label(tag);
        counts
            .entry(key)
            .or_insert_with(|| (label, HashSet::new()))
            .1
            .insert(tag.prompt_run_id);
    }

    let mut tags = counts
        .into_iter()
        .map(|(tag, (label, prompt_run_ids))| ProjectTagSummary {
            tag,
            label,
            run_count: prompt_run_ids.len(),
        })
        .collect::<Vec<_>>();
    tags.sort_by(|left, right| {
        tag_summary_score(right)
            .partial_cmp(&tag_summary_score(left))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.label.cmp(&right.label))
            .then_with(|| left.tag.cmp(&right.tag))
    });
    tags.truncate(limit);
    tags
}

fn activity_topic_clusters(
    prompt_runs: &[PromptRun],
    tags_by_prompt_run: &HashMap<Uuid, Vec<PromptRunTag>>,
    top_tags: &[ProjectTagSummary],
    run_limit: usize,
) -> Vec<ActivityTopicCluster> {
    top_tags
        .iter()
        .map(|top_tag| {
            let representative_runs = prompt_runs
                .iter()
                .filter_map(|prompt_run| {
                    let tags = tags_by_prompt_run
                        .get(&prompt_run.id)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    if tags.iter().any(|tag| tag_key(tag) == top_tag.tag) {
                        Some(activity_run_item(prompt_run, tags))
                    } else {
                        None
                    }
                })
                .take(run_limit)
                .collect::<Vec<_>>();

            ActivityTopicCluster {
                topic: top_tag.tag.clone(),
                label: top_tag.label.clone(),
                run_count: top_tag.run_count,
                representative_runs,
            }
        })
        .collect()
}

fn activity_run_item(prompt_run: &PromptRun, prompt_run_tags: &[PromptRunTag]) -> ActivityRunItem {
    let mut source_tags = prompt_run_tags.iter().map(tag_label).collect::<Vec<_>>();
    source_tags.sort();
    source_tags.dedup();

    ActivityRunItem {
        id: prompt_run.id,
        created_at: prompt_run.created_at,
        run_kind: classify_run_kind(prompt_run, prompt_run_tags),
        request_summary: summarize_text(&prompt_run.request_text, 120),
        response_summary: prompt_run.response_summary.clone().or_else(|| {
            prompt_run
                .response_text
                .as_deref()
                .map(|text| summarize_text(text, 120))
        }),
        source_tags,
        tool_call_count: tool_call_count(&prompt_run.metadata),
    }
}

fn summarize_run_kinds(
    prompt_runs: &[PromptRun],
    tags_by_prompt_run: &HashMap<Uuid, Vec<PromptRunTag>>,
) -> Vec<RunKindSummary> {
    let mut counts = HashMap::<String, usize>::new();

    for prompt_run in prompt_runs {
        let tags = tags_by_prompt_run
            .get(&prompt_run.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        *counts
            .entry(classify_run_kind(prompt_run, tags))
            .or_default() += 1;
    }

    let mut summaries = counts
        .into_iter()
        .map(|(run_kind, run_count)| RunKindSummary {
            run_kind,
            run_count,
        })
        .collect::<Vec<_>>();
    summaries.sort_by(|left, right| {
        run_kind_rank(&left.run_kind)
            .cmp(&run_kind_rank(&right.run_kind))
            .then_with(|| right.run_count.cmp(&left.run_count))
            .then_with(|| left.run_kind.cmp(&right.run_kind))
    });
    summaries
}

fn activity_runs_by_kind(
    prompt_runs: &[PromptRun],
    tags_by_prompt_run: &HashMap<Uuid, Vec<PromptRunTag>>,
    run_kind: &str,
    limit: usize,
) -> Vec<ActivityRunItem> {
    activity_runs_by_predicate(
        prompt_runs,
        tags_by_prompt_run,
        limit,
        |prompt_run, tags| classify_run_kind(prompt_run, tags) == run_kind,
    )
}

fn activity_runs_by_predicate(
    prompt_runs: &[PromptRun],
    tags_by_prompt_run: &HashMap<Uuid, Vec<PromptRunTag>>,
    limit: usize,
    predicate: impl Fn(&PromptRun, &[PromptRunTag]) -> bool,
) -> Vec<ActivityRunItem> {
    prompt_runs
        .iter()
        .filter_map(|prompt_run| {
            let tags = tags_by_prompt_run
                .get(&prompt_run.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if predicate(prompt_run, tags) {
                Some(activity_run_item(prompt_run, tags))
            } else {
                None
            }
        })
        .take(limit)
        .collect()
}

fn is_key_decision_run(prompt_run: &PromptRun, prompt_run_tags: &[PromptRunTag]) -> bool {
    if tag_value_in(prompt_run_tags, "status", &["decision_made"]) {
        return true;
    }

    let text = combined_compact_run_text(prompt_run);
    tag_value_in(
        prompt_run_tags,
        "intent",
        &["design_discussion", "planning"],
    ) && ["确认", "决定", "决策", "建议", "不建议", "应该", "不再"]
        .iter()
        .any(|marker| text.contains(marker))
}

fn summarize_project_activity_focus(
    project: &str,
    prompt_runs: &[PromptRun],
    top_tags: &[ProjectTagSummary],
    run_kind_counts: &[RunKindSummary],
) -> String {
    if prompt_runs.is_empty() {
        return format!("项目 {project} 最近还没有 prompt run 记录。");
    }

    let focus_text = if top_tags.is_empty() {
        "日常开发".to_string()
    } else {
        join_labels(
            &top_tags
                .iter()
                .take(3)
                .map(|tag| tag.label.as_str())
                .collect::<Vec<_>>(),
        )
    };
    let kind_text = run_kind_counts
        .iter()
        .take(3)
        .map(|summary| format!("{} {} 条", summary.run_kind, summary.run_count))
        .collect::<Vec<_>>()
        .join("、");
    let latest_summary = summarize_text(&prompt_runs[0].request_text, 56);

    format!(
        "项目 {project} 最近 {} 条主要围绕 {focus_text} 推进；类型分布以 {kind_text} 为主；最新一条在处理“{latest_summary}”。",
        prompt_runs.len()
    )
}

fn tag_summary_score(tag: &ProjectTagSummary) -> f32 {
    tag.run_count as f32 * project_tag_type_weight(&tag.tag)
}

fn project_tag_type_weight(tag: &str) -> f32 {
    let tag_type = tag
        .split_once('=')
        .map(|(tag_type, _)| tag_type)
        .unwrap_or(tag);
    match tag_type {
        "component" => 1.5,
        "intent" => 1.35,
        "change_type" => 1.2,
        "stage" => 1.0,
        "importance" => 0.8,
        "status" => 0.35,
        _ => 1.0,
    }
}

fn tag_key(tag: &PromptRunTag) -> String {
    format!("{}={}", tag.tag_type, tag.tag_value)
}

fn tag_label(tag: &PromptRunTag) -> String {
    tag.label
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("{}:{}", tag.tag_type, tag.tag_value))
}

fn searchable_tag_text(tag: &PromptRunTag) -> String {
    [
        tag.tag_type.as_str(),
        tag.tag_value.as_str(),
        tag.label.as_deref().unwrap_or_default(),
        tag.evidence.as_deref().unwrap_or_default(),
    ]
    .join(" ")
    .to_lowercase()
}

const HYBRID_RRF_K: f32 = 60.0;
const HYBRID_VECTOR_INCLUDE_THRESHOLD: f32 = 0.08;

fn prompt_run_hybrid_text(prompt_run: &PromptRun, prompt_run_tags: &[PromptRunTag]) -> String {
    // 混合检索优先使用 response_summary，避免完整 response_text 把关键词信号稀释。
    let response_text = prompt_run
        .response_summary
        .as_deref()
        .or(prompt_run.response_text.as_deref())
        .unwrap_or_default();
    let tag_text = prompt_run_tags
        .iter()
        .map(searchable_tag_text)
        .collect::<Vec<_>>()
        .join(" ");

    [
        prompt_run.request_text.as_str(),
        response_text,
        prompt_run.outcome.as_deref().unwrap_or_default(),
        tag_text.as_str(),
    ]
    .join(" ")
    .to_lowercase()
}

fn prompt_memory_hybrid_text(prompt_memory: &PromptMemory, topic: Option<&MemoryTopic>) -> String {
    [
        prompt_memory.scope_key.as_str(),
        prompt_memory.title.as_str(),
        prompt_memory.prompt.as_str(),
        prompt_memory.rationale.as_deref().unwrap_or_default(),
        prompt_memory.remark.as_deref().unwrap_or_default(),
        topic.map_or("", |t| t.topic_key.as_str()),
        topic.map_or("", |t| t.title.as_str()),
    ]
    .join(" ")
    .to_lowercase()
}

/// 本地混合检索兜底：
/// BM25 负责明确关键词，向量分负责语义邻近，最后用 RRF 合并两个排名。
/// 当前不依赖外部向量化服务，向量分来自本地轻量词向量。
fn hybrid_search_scores(
    query: &str,
    documents: &[(String, String)],
) -> HashMap<String, HybridSearchScores> {
    if documents.is_empty() {
        return HashMap::new();
    }

    let query_tokens = hybrid_lexical_tokens(query);
    if query_tokens.is_empty() {
        return HashMap::new();
    }
    let bm25_query_tokens = bm25_query_tokens(query);

    let document_tokens = documents
        .iter()
        .map(|(_, text)| hybrid_lexical_tokens(text))
        .collect::<Vec<_>>();
    let bm25_scores = if bm25_query_tokens.is_empty() {
        vec![0.0; documents.len()]
    } else {
        bm25_scores(&bm25_query_tokens, &document_tokens)
    };

    let query_vector = sparse_vector(&hybrid_vector_terms(query));
    let vector_scores = documents
        .iter()
        .map(|(_, text)| {
            cosine_similarity(&query_vector, &sparse_vector(&hybrid_vector_terms(text)))
        })
        .collect::<Vec<_>>();

    let mut scores = documents
        .iter()
        .enumerate()
        .map(|(index, (id, _))| {
            (
                id.clone(),
                HybridSearchScores {
                    bm25_score: bm25_scores[index],
                    vector_score: vector_scores[index],
                    matched_terms: bm25_query_tokens
                        .iter()
                        .filter(|term| document_tokens[index].contains(term))
                        .cloned()
                        .collect(),
                    ..Default::default()
                },
            )
        })
        .collect::<HashMap<_, _>>();

    let mut bm25_ranking = (0..documents.len())
        .filter(|index| bm25_scores[*index] > 0.0)
        .collect::<Vec<_>>();
    bm25_ranking.sort_by(|left, right| {
        bm25_scores[*right]
            .partial_cmp(&bm25_scores[*left])
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    // RRF 只融合“排名”而不是原始分值，避免 BM25 和轻量向量的尺度差异互相压制。
    apply_rrf_ranking(&mut scores, documents, &bm25_ranking, true);

    let mut vector_ranking = (0..documents.len())
        .filter(|index| vector_scores[*index] >= HYBRID_VECTOR_INCLUDE_THRESHOLD)
        .collect::<Vec<_>>();
    vector_ranking.sort_by(|left, right| {
        vector_scores[*right]
            .partial_cmp(&vector_scores[*left])
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    apply_rrf_ranking(&mut scores, documents, &vector_ranking, false);

    scores
}

fn apply_rrf_ranking(
    scores: &mut HashMap<String, HybridSearchScores>,
    documents: &[(String, String)],
    ranking: &[usize],
    is_bm25: bool,
) {
    let mut previous_score = None;
    let mut rank = 0;
    for (rank_index, document_index) in ranking.iter().enumerate() {
        let id = &documents[*document_index].0;
        if let Some(score) = scores.get_mut(id) {
            let raw_score = if is_bm25 {
                score.bm25_score
            } else {
                score.vector_score
            };
            // Equal relevance must not inherit the candidate query's ordering.
            if previous_score != Some(raw_score) {
                rank = rank_index + 1;
                previous_score = Some(raw_score);
            }
            score.rrf_score += 1.0 / (HYBRID_RRF_K + rank as f32);
            if is_bm25 {
                score.bm25_rank = Some(rank);
            } else {
                score.vector_rank = Some(rank);
            }
        }
    }
}

fn bm25_scores(query_tokens: &[String], document_tokens: &[Vec<String>]) -> Vec<f32> {
    if document_tokens.is_empty() {
        return Vec::new();
    }

    let query_terms = query_tokens.iter().collect::<HashSet<_>>();
    let document_count = document_tokens.len() as f32;
    let average_document_len = document_tokens
        .iter()
        .map(|tokens| tokens.len() as f32)
        .sum::<f32>()
        / document_count.max(1.0);
    let mut document_frequency = HashMap::<&String, usize>::new();

    for term in &query_terms {
        let count = document_tokens
            .iter()
            .filter(|tokens| tokens.iter().any(|token| token == *term))
            .count();
        document_frequency.insert(*term, count);
    }

    document_tokens
        .iter()
        .map(|tokens| {
            let mut term_counts = HashMap::<&String, usize>::new();
            for token in tokens {
                *term_counts.entry(token).or_default() += 1;
            }

            let document_len = tokens.len() as f32;
            query_terms
                .iter()
                .filter_map(|term| {
                    let term_frequency = *term_counts.get(*term)? as f32;
                    let doc_frequency = *document_frequency.get(*term)? as f32;
                    if doc_frequency <= 0.0 {
                        return None;
                    }

                    let idf =
                        ((document_count - doc_frequency + 0.5) / (doc_frequency + 0.5) + 1.0).ln();
                    let k1 = 1.5;
                    let b = 0.75;
                    let denominator = term_frequency
                        + k1 * (1.0 - b + b * document_len / average_document_len.max(1.0));
                    Some(
                        idf * (term_frequency * (k1 + 1.0)) / denominator
                            * retrieval_term_weight(term),
                    )
                })
                .sum::<f32>()
        })
        .collect()
}

fn bm25_query_tokens(query: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    hybrid_lexical_tokens(query)
        .into_iter()
        .filter(|token| !is_low_signal_recall_term(token))
        .filter(|token| !is_low_signal_identifier_phrase(token))
        .filter(|token| seen.insert(token.clone()))
        .collect()
}

fn hybrid_vector_terms(text: &str) -> Vec<String> {
    let tokens = hybrid_lexical_tokens(text);
    let mut terms = Vec::with_capacity(tokens.len() * 2);
    for token in tokens {
        terms.push(token.clone());
        terms.extend(
            semantic_aliases(&token)
                .iter()
                .map(|alias| (*alias).to_string()),
        );
    }
    terms
}

fn sparse_vector(tokens: &[String]) -> HashMap<String, f32> {
    let mut vector = HashMap::new();
    for token in tokens {
        let weight = if is_low_signal_recall_term(token) {
            0.18
        } else if is_generic_tech_term(token) {
            0.55
        } else {
            1.0
        };
        *vector.entry(token.clone()).or_default() += weight;
    }
    vector
}

fn cosine_similarity(left: &HashMap<String, f32>, right: &HashMap<String, f32>) -> f32 {
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }

    let dot = left
        .iter()
        .filter_map(|(term, left_weight)| {
            right
                .get(term)
                .map(|right_weight| left_weight * right_weight)
        })
        .sum::<f32>();
    let left_norm = left.values().map(|value| value * value).sum::<f32>().sqrt();
    let right_norm = right
        .values()
        .map(|value| value * value)
        .sum::<f32>()
        .sqrt();
    if left_norm <= f32::EPSILON || right_norm <= f32::EPSILON {
        0.0
    } else {
        dot / (left_norm * right_norm)
    }
}

fn semantic_aliases(term: &str) -> &'static [&'static str] {
    match term {
        "召回" | "检索" => &["search", "retrieval", "查询"],
        "search" | "retrieval" => &["召回", "检索"],
        "向量" | "语义" => &["vector", "semantic", "相似"],
        "vector" | "semantic" => &["向量", "语义"],
        "混合" | "hybrid" => &["hybrid", "混合"],
        "融合" | "rrf" => &["rrf", "fusion", "合并"],
        "记忆" | "memory" | "memories" => &["memory", "prompt_memory", "长期记忆"],
        "归纳" | "总结" | "汇总" => &["summary", "summarize", "extract", "提取"],
        "summary" | "summarize" | "extract" => &["归纳", "总结", "提取"],
        "标签" | "tag" | "tags" => &["tag", "tags", "分类"],
        "配置" | "config" | "env" => &["config", "配置", "环境变量"],
        "报错" | "错误" | "failed" | "error" => &["error", "failed", "报错", "错误"],
        "接口" | "api" | "endpoint" => &["api", "endpoint", "接口"],
        "部署" | "docker" | "nginx" => &["deploy", "docker", "nginx", "部署"],
        _ => &[],
    }
}

fn hybrid_lexical_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut current_kind = CharKind::Other;

    for ch in text.chars() {
        let kind = if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '/' | ':' | '.') {
            CharKind::AsciiAlphaNum
        } else {
            classify_char(ch)
        };

        if matches!(kind, CharKind::Other) {
            push_hybrid_segment(&mut current, current_kind, &mut tokens);
            current_kind = CharKind::Other;
            continue;
        }

        if !current.is_empty() && kind != current_kind {
            push_hybrid_segment(&mut current, current_kind, &mut tokens);
        }

        current_kind = kind;
        current.push(ch.to_ascii_lowercase());
    }
    push_hybrid_segment(&mut current, current_kind, &mut tokens);
    tokens.extend(diagnostic_search_terms(text));
    tokens
}

fn push_hybrid_segment(current: &mut String, kind: CharKind, tokens: &mut Vec<String>) {
    let segment = current
        .trim_matches(|ch: char| matches!(ch, '_' | '-' | '/' | ':' | '.'))
        .to_lowercase();
    current.clear();

    if segment.chars().count() < 2 || is_stop_term(&segment) {
        return;
    }

    match kind {
        CharKind::AsciiAlphaNum => {
            tokens.push(segment.clone());
            if is_identifier_like(&segment) {
                tokens.extend(
                    segment
                        .split(|ch: char| matches!(ch, '_' | '-' | '/' | ':' | '.'))
                        .filter(|part| part.chars().count() >= 2 && !is_stop_term(part))
                        .map(ToString::to_string),
                );
            }
        }
        CharKind::Cjk => {
            if segment.chars().count() <= 12 {
                tokens.push(segment.clone());
            }
            push_cjk_ngrams(&segment, 2, tokens);
            push_cjk_ngrams(&segment, 3, tokens);
        }
        CharKind::Other => {}
    }
}

fn push_cjk_ngrams(segment: &str, size: usize, tokens: &mut Vec<String>) {
    let chars = segment.chars().collect::<Vec<_>>();
    if chars.len() < size {
        return;
    }

    for window in chars.windows(size) {
        let token = window.iter().collect::<String>();
        if !is_stop_term(&token) {
            tokens.push(token);
        }
    }
}

/// 把 request / response 压成适合做检索的短文本。
///
/// 这里只保留首个有效内容行，并去掉“工具调用 xx 次”这类尾巴，
/// 目的是减少 stop hook 摘要里的噪音词对检索排序的干扰。
fn compact_search_text(text: &str, max_chars: usize) -> String {
    let first_line = text
        .lines()
        .find_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        })
        .unwrap_or_default();

    let concise = first_line
        .split("工具调用")
        .next()
        .unwrap_or(first_line)
        .split("Tools called")
        .next()
        .unwrap_or(first_line)
        .trim();

    truncate(&concise.to_lowercase(), max_chars)
}

/// 构造召回评分用的文本。
///
/// 展示摘要可以只取首行，相关性评分必须包含后续正文。
/// 对超出字符预算的错误日志，另外保留少量诊断标识符。
fn scoring_search_text(text: &str, max_chars: usize) -> String {
    let compact = truncate(&text.to_lowercase(), max_chars);
    let diagnostic_terms = diagnostic_search_terms(text);

    if diagnostic_terms.is_empty() {
        compact
    } else if compact.is_empty() {
        diagnostic_terms.join(" ")
    } else {
        format!("{compact} {}", diagnostic_terms.join(" "))
    }
}

fn diagnostic_search_terms(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut terms = Vec::new();
    let mut current = String::new();

    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '/' | ':') {
            current.push(ch.to_ascii_lowercase());
        } else {
            push_diagnostic_term(&mut current, &mut seen, &mut terms);
        }
    }
    push_diagnostic_term(&mut current, &mut seen, &mut terms);

    terms
}

fn push_diagnostic_term(current: &mut String, seen: &mut HashSet<String>, terms: &mut Vec<String>) {
    let candidate = current
        .trim_matches(|ch: char| matches!(ch, '_' | '-' | '/' | ':'))
        .to_lowercase();
    current.clear();

    if terms.len() >= 48 || !is_diagnostic_search_term(&candidate) {
        return;
    }

    if seen.insert(candidate.clone()) {
        terms.push(candidate);
    }
}

fn is_diagnostic_search_term(term: &str) -> bool {
    if term.chars().count() < 3 {
        return false;
    }

    if is_low_signal_identifier_phrase(term) {
        return false;
    }

    is_error_code_term(term)
        || is_hard_signal_term(term)
        || is_identifier_like(term)
        || matches!(
            term,
            "failed"
                | "error"
                | "errors"
                | "mysql"
                | "rbatis"
                | "mapper"
                | "xml"
                | "json"
                | "sql"
                | "ddl"
                | "index"
                | "constraint"
                | "foreign"
                | "primary"
                | "duplicate"
                | "syntax"
                | "claim"
                | "claimed"
                | "claiming"
        )
}

/// 把自然语言查询切成较稳的检索词。
///
/// 这里不追求 NLP 级别分词，只做一个足够实用的混合切分：
/// 保留代码标识符；中文按连接词和问句边界切开，过滤语气词。
/// 未识别的复合词仍由混合检索的中文字片段兜底，不需要外部模型。
fn search_terms(query: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut terms = Vec::new();

    let mut current = String::new();
    let mut current_kind = CharKind::Other;

    for ch in query.chars() {
        let kind = if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '/' | ':' | '.') {
            CharKind::AsciiAlphaNum
        } else {
            classify_char(ch)
        };
        if matches!(kind, CharKind::Other) {
            push_term(&mut current, &mut seen, &mut terms);
            current_kind = CharKind::Other;
            continue;
        }

        if !current.is_empty() && kind != current_kind {
            push_term(&mut current, &mut seen, &mut terms);
        }

        current_kind = kind;
        current.push(ch.to_ascii_lowercase());
    }
    push_term(&mut current, &mut seen, &mut terms);

    terms
}

fn memory_recall_terms(query: &str, terms: &[String]) -> Vec<String> {
    let full_query = query.trim().to_lowercase();
    let split = full_query.replace(['和', '与', '及'], " ");
    let mut phrases = search_terms(&split);
    // Keep an identifier intact even when its separators split ordinary terms.
    phrases.extend(diagnostic_search_terms(&split));
    phrases.sort_by(|a, b| term_weight(b).total_cmp(&term_weight(a)));
    let mut selected = Vec::new();
    let mut add = |term: &str| {
        let literal: String = term.chars().take(128).collect();
        if selected.len() < 16 && literal.chars().count() >= 2 && !selected.contains(&literal) {
            selected.push(literal);
        }
    };
    add(&full_query);
    for term in &phrases {
        add(term);
    }
    for term in terms {
        add(term);
    }
    // Round-robin bigrams give every Chinese phrase a bounded fallback, instead
    // of spending the whole SQL budget on the first long clause.
    let grams: Vec<Vec<String>> = phrases
        .iter()
        .filter(|s| s.chars().all(is_cjk))
        .map(|s| {
            let mut v = Vec::new();
            push_cjk_ngrams(&s.chars().take(128).collect::<String>(), 2, &mut v);
            v
        })
        .collect();
    for i in 0..grams.iter().map(Vec::len).max().unwrap_or(0) {
        for phrase in &grams {
            if let Some(term) = phrase.get(i) {
                add(term);
            }
        }
    }
    selected
}

fn search_phrases(query: &str, query_terms: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut phrases = Vec::new();
    let tokens = query
        .split_whitespace()
        .map(normalize_phrase_token)
        .filter(|token| token.chars().count() >= 2)
        .collect::<Vec<_>>();

    for token in &tokens {
        if is_strong_phrase(token) && seen.insert(token.clone()) {
            phrases.push(token.clone());
        }
    }

    for window_size in [2_usize, 3] {
        for window in tokens.windows(window_size) {
            let phrase = window.join(" ");
            if is_strong_phrase(&phrase) && seen.insert(phrase.clone()) {
                phrases.push(phrase);
            }

            let identifier_phrase = window.join("_");
            if is_strong_phrase(&identifier_phrase) && seen.insert(identifier_phrase.clone()) {
                phrases.push(identifier_phrase);
            }
        }
    }

    for term in query_terms {
        if is_strong_phrase(term) && seen.insert(term.clone()) {
            phrases.push(term.clone());
        }
    }

    phrases
}

fn normalize_phrase_token(token: &str) -> String {
    token
        .trim_matches(|ch: char| {
            !(ch.is_ascii_alphanumeric() || is_cjk(ch) || matches!(ch, '_' | '-' | '/'))
        })
        .to_lowercase()
}

fn is_strong_phrase(phrase: &str) -> bool {
    let normalized = phrase.trim();
    if normalized.chars().count() < 4 {
        return false;
    }

    normalized.contains('_')
        || normalized.contains('-')
        || normalized.contains('/')
        || normalized.contains(' ')
        || normalized.chars().any(is_cjk)
}

fn push_term(current: &mut String, seen: &mut HashSet<String>, terms: &mut Vec<String>) {
    let candidate = current
        .trim_matches(|ch: char| ch.is_whitespace() || matches!(ch, '_' | '-' | '/' | ':' | '.'))
        .to_lowercase();
    current.clear();

    let mut split = candidate.clone();
    if candidate.chars().all(is_cjk) {
        // Split grammar, not domain-specific words: the same rules apply to every project.
        for boundary in [
            "的时候",
            "为什么",
            "怎么",
            "如何",
            "是否",
            "哪些",
            "什么",
            "以及",
            "还有",
            "导致",
            "和",
            "与",
            "及",
            "是",
        ] {
            split = split.replace(boundary, " ");
        }
    }
    let parts = split.split_whitespace().flat_map(|part| {
        // A possessive boundary such as 工作台的课堂启动 separates two subjects;
        // do not split short words such as 目的 or 的确.
        let words: Vec<_> = part.split('的').collect();
        if words.len() > 1 && words.iter().all(|word| word.chars().count() >= 2) {
            words
        } else {
            vec![part]
        }
    });
    for part in parts {
        let part = part.trim_end_matches(['吗', '呢', '吧']);
        let part = if part.chars().count() > 2 {
            part.trim_matches('的')
        } else {
            part
        };
        if part.chars().count() >= 2 && !is_stop_term(part) && seen.insert(part.to_owned()) {
            terms.push(part.to_owned());
        }
    }
}

fn is_stop_term(term: &str) -> bool {
    matches!(
        term,
        "这个"
            | "那个"
            | "一下"
            | "看看"
            | "怎么"
            | "现在"
            | "当前"
            | "一个"
            | "一些"
            | "项目"
            | "工作"
            | "处理"
            | "进行"
            | "我们"
            | "你们"
            | "可以"
            | "需要"
            | "如何"
            | "是否"
            | "哪些"
            | "什么"
    )
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum CharKind {
    AsciiAlphaNum,
    Cjk,
    Other,
}

fn classify_char(ch: char) -> CharKind {
    if ch.is_ascii_alphanumeric() {
        CharKind::AsciiAlphaNum
    } else if is_cjk(ch) {
        CharKind::Cjk
    } else {
        CharKind::Other
    }
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF
            | 0x3400..=0x4DBF
            | 0x20000..=0x2A6DF
            | 0x2A700..=0x2B73F
            | 0x2B740..=0x2B81F
            | 0x2B820..=0x2CEAF
            | 0xF900..=0xFAFF
    )
}

/// 对“当前问题”和历史 run 做一轮轻量相似度打分。
///
/// 当前策略偏实用：
/// 1. request 文本命中优先于 response 命中
/// 2. 命中 prompt_run_tags 里的结构化标签会加分
/// 3. 最近的 run 给一点轻微时间加权
/// 目标不是语义最优，而是先把“像以前哪次实现/讨论”排到前面。
fn score_similar_work(
    prompt_run: &PromptRun,
    prompt_run_tags: &[PromptRunTag],
    query: &str,
    query_terms: &[String],
    query_phrases: &[String],
    recency_index: usize,
    hybrid_scores: HybridSearchScores,
) -> Option<SimilarWorkMatch> {
    let request_text = scoring_search_text(&prompt_run.request_text, 16_000);
    let response_text = prompt_run
        .response_summary
        .as_deref()
        .map(|text| scoring_search_text(text, 16_000))
        .or_else(|| {
            prompt_run
                .response_text
                .as_deref()
                .map(|text| scoring_search_text(text, 16_000))
        })
        .unwrap_or_default();
    let normalized_query = query.trim().to_lowercase();
    let mut score = 0.0_f32;
    let mut matched_terms = Vec::new();
    let mut matched_tags = Vec::new();
    let mut match_reasons = Vec::new();
    let mut text_score = 0.0_f32;
    let mut phrase_match_count = 0_usize;
    let mut hard_signal_match_count = 0_usize;

    if normalized_query.chars().count() >= 2 && request_text.contains(&normalized_query) {
        let added_score = 8.0;
        score += added_score;
        text_score += added_score;
        matched_terms.push(normalized_query.clone());
        match_reasons.push("请求文本命中了完整查询短语".to_string());
    } else if normalized_query.chars().count() >= 2 && response_text.contains(&normalized_query) {
        let added_score = 4.0;
        score += added_score;
        text_score += added_score;
        matched_terms.push(normalized_query.clone());
        match_reasons.push("响应摘要命中了完整查询短语".to_string());
    }

    for phrase in query_phrases {
        if matched_terms.contains(phrase) {
            continue;
        }

        if request_text.contains(phrase) {
            let added_score = phrase_weight(phrase) * 2.2;
            score += added_score;
            text_score += added_score;
            phrase_match_count += 1;
            if is_hard_signal_phrase(phrase) {
                hard_signal_match_count += 1;
            }
            matched_terms.push(phrase.clone());
        } else if response_text.contains(phrase) {
            let added_score = phrase_weight(phrase) * 1.2;
            score += added_score;
            text_score += added_score;
            phrase_match_count += 1;
            if is_hard_signal_phrase(phrase) {
                hard_signal_match_count += 1;
            }
            matched_terms.push(phrase.clone());
        }
    }
    if phrase_match_count > 0 {
        match_reasons.push(format!("命中了 {phrase_match_count} 个精确短语"));
    }

    for term in query_terms {
        if request_text.contains(term) && !matched_terms.contains(term) {
            let added_score = term_weight(term) * 1.8;
            score += added_score;
            text_score += added_score;
            if is_hard_signal_term(term) {
                hard_signal_match_count += 1;
            }
            matched_terms.push(term.clone());
        } else if response_text.contains(term) && !matched_terms.contains(term) {
            let added_score = term_weight(term);
            score += added_score;
            text_score += added_score;
            if is_hard_signal_term(term) {
                hard_signal_match_count += 1;
            }
            matched_terms.push(term.clone());
        }
    }
    if !matched_terms.is_empty() && !match_reasons.iter().any(|reason| reason.contains("关键词"))
    {
        match_reasons.push(format!("命中了 {} 个查询关键词", matched_terms.len()));
    }
    if hard_signal_match_count >= 2 {
        let added_score = (hard_signal_match_count as f32 * 3.0).min(18.0);
        score += added_score;
        text_score += added_score;
        match_reasons.push(format!(
            "命中了 {hard_signal_match_count} 个错误/代码硬线索"
        ));
    }

    for tag in prompt_run_tags {
        let tag_match_score = score_prompt_run_tag_match(tag, &normalized_query, query_terms);
        if tag_match_score > 0.0 {
            score += tag_match_score;
            matched_tags.push(tag_label(tag));
        }
    }
    matched_tags.sort();
    matched_tags.dedup();
    if !matched_tags.is_empty() {
        match_reasons.push(format!(
            "命中结构化标签：{}",
            join_labels(
                &matched_tags
                    .iter()
                    .map(|tag| tag.as_str())
                    .collect::<Vec<_>>()
            )
        ));
    }

    if let Some(prompt_memory_id) = prompt_run.prompt_memory_id {
        if normalized_query.contains(&prompt_memory_id.to_string()) {
            score += 4.0;
            match_reasons.push("查询里显式命中了 prompt_memory_id".to_string());
        }
    }

    if prompt_run_tags.is_empty() && text_score >= 10.0 {
        score += 8.0;
        match_reasons.push("文本强相关，且这条 run 暂无结构化标签".to_string());
    }

    if is_verification_prompt_run(prompt_run, &request_text, &response_text) {
        score *= 0.72;
        match_reasons.push("验证类 run 已降权".to_string());
    }

    add_hybrid_match_signals(
        &mut score,
        &mut matched_terms,
        &mut match_reasons,
        &hybrid_scores,
    );

    let headline = request_text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default();
    relevance::adjust(
        query,
        query_terms,
        headline,
        &format!("{request_text}\n\n{response_text}"),
        &mut score,
        &mut match_reasons,
    );
    if score > 0.0 {
        score += recency_bonus(recency_index);
    }

    if score <= 0.0 {
        return None;
    }

    let hybrid_scores = hybrid_score_explanation(&hybrid_scores);
    let explanation = build_match_explanation(
        "历史 run 命中原因",
        &matched_terms,
        &matched_tags,
        &match_reasons,
        &hybrid_scores,
    );

    Some(SimilarWorkMatch {
        prompt_run: prompt_run_list_item(prompt_run),
        similarity_score: (score * 100.0).round() / 100.0,
        run_kind: classify_run_kind(prompt_run, prompt_run_tags),
        explanation,
        matched_terms,
        matched_tags,
        match_reasons,
        hybrid_scores,
    })
}

/// Chinese compounds can differ by an inserted qualifier (数据库超时 / 数据库读取超时).
/// Count distinct overlapping bigrams only as a discounted partial match, never as
/// multiple independent query words. Exact phrases and code identifiers stay exact.
fn memory_term_match(term: &str, text: &str) -> (f32, Vec<String>) {
    if text.contains(term) {
        return (1.0, vec![term.to_owned()]);
    }
    if term.chars().count() < 4 || !term.chars().all(is_cjk) {
        return (0.0, Vec::new());
    }
    let mut grams = Vec::new();
    push_cjk_ngrams(term, 2, &mut grams);
    let mut seen = HashSet::new();
    grams.retain(|gram| seen.insert(gram.clone()));
    let matched: Vec<_> = grams
        .iter()
        .filter(|gram| text.contains(gram.as_str()))
        .cloned()
        .collect();
    if matched.len() < 2 || matched.len() * 2 < grams.len() {
        return (0.0, Vec::new());
    }
    let coverage = 0.5 * matched.len() as f32 / grams.len() as f32;
    // Report readable original spans, e.g. 编译失败 instead of 编译 / 译失 / 失败.
    let mut spans: Vec<String> = Vec::new();
    for gram in matched {
        if let Some(last) = spans.last_mut() {
            let mut chars = gram.chars();
            if last.ends_with(chars.next().unwrap()) {
                let joined = format!("{last}{}", chars.collect::<String>());
                if term.contains(&joined) && text.contains(&joined) {
                    *last = joined;
                    continue;
                }
            }
        }
        spans.push(gram);
    }
    (coverage, spans)
}

fn score_similar_prompt_memory(
    prompt_memory: &PromptMemory,
    topics_by_id: &HashMap<Uuid, MemoryTopic>,
    source_runs_by_memory: &HashMap<Uuid, Vec<Uuid>>,
    query: &str,
    query_terms: &[String],
    query_phrases: &[String],
    hybrid_scores: &HybridSearchScores,
) -> Option<SimilarPromptMemoryMatch> {
    let topic_key = memory_topic_key(prompt_memory, topics_by_id);
    let topic_title = memory_topic_title(prompt_memory, topics_by_id, &topic_key);
    // Score the full card. A Markdown heading must not hide the rest of the body.
    // Topic/scope/remarks remain searchable, but cannot carry the same weight as
    // the card's own title and content (topics can lag behind a card update).
    let title = prompt_memory.title.to_lowercase();
    let body = prompt_memory.prompt.to_lowercase();
    let context = [
        topic_key.as_str(),
        topic_title.as_str(),
        prompt_memory.scope_key.as_str(),
        prompt_memory.rationale.as_deref().unwrap_or_default(),
        prompt_memory.remark.as_deref().unwrap_or_default(),
    ]
    .join(" ")
    .to_lowercase();
    let field_weight = |term: &str| {
        if title.contains(term) {
            2.0
        } else if body.contains(term) {
            1.0
        } else if context.contains(term) {
            0.25
        } else {
            0.0
        }
    };
    let normalized_query = query.trim().to_lowercase();
    let mut score = 0.0_f32;
    let mut matched_terms = Vec::new();
    let mut match_reasons = Vec::new();
    let mut phrase_match_count = 0_usize;

    if normalized_query.chars().count() >= 2 && field_weight(&normalized_query) > 0.0 {
        score += 12.0 * field_weight(&normalized_query);
        matched_terms.push(normalized_query.clone());
        match_reasons.push("归纳记忆命中了完整查询短语".to_string());
    }

    for phrase in query_phrases {
        if matched_terms.contains(phrase) {
            continue;
        }

        let weight = field_weight(phrase);
        if weight > 0.0 {
            score += phrase_weight(phrase) * 2.6 * weight;
            phrase_match_count += 1;
            matched_terms.push(phrase.clone());
        }
    }
    if phrase_match_count > 0 {
        match_reasons.push(format!("归纳记忆命中了 {phrase_match_count} 个精确短语"));
    }

    let mut covered_weight = 0.0;
    for term in query_terms {
        let title_match = memory_term_match(term, &title);
        let body_match = memory_term_match(term, &body);
        let context_match = memory_term_match(term, &context);
        covered_weight += term_weight(term) * title_match.0.max(body_match.0);
        let (weight, words) = [
            (title_match.0 * 2.0, title_match.1),
            body_match,
            (context_match.0 * 0.25, context_match.1),
        ]
        .into_iter()
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .unwrap();
        if weight > 0.0 && !matched_terms.contains(term) {
            score += term_weight(term) * 2.0 * weight;
            for word in words {
                if !matched_terms.contains(&word) {
                    matched_terms.push(word);
                }
            }
        }
    }
    if !matched_terms.is_empty() && !match_reasons.iter().any(|reason| reason.contains("关键词"))
    {
        match_reasons.push(format!(
            "归纳记忆命中了 {} 个查询关键词",
            matched_terms.len()
        ));
    }

    // Reward coverage of distinct query concepts, not repeated mentions of one
    // ambiguous word. Topic-only matches do not satisfy this content coverage.
    let total_weight: f32 = query_terms.iter().map(|term| term_weight(term)).sum();
    if total_weight > 0.0 && covered_weight > 0.0 {
        let coverage = covered_weight / total_weight;
        score += 20.0 * coverage;
        match_reasons.push(format!(
            "标题与正文覆盖 {:.0}% 的查询词权重",
            coverage * 100.0
        ));
    }

    // An explicit whole topic name is a navigation query, not incidental topic
    // overlap. Preserve that intent even when many newer titles match one word.
    if normalized_query == topic_key.trim().to_lowercase()
        || normalized_query == topic_title.trim().to_lowercase()
    {
        score += 24.0;
        match_reasons.push("查询精确匹配完整话题名称".to_string());
    }

    if normalized_query.contains(&prompt_memory.id.to_string()) {
        score += 8.0;
        match_reasons.push("查询里显式命中了 prompt_memory_id".to_string());
    }
    if !prompt_memory.scope_key.is_empty()
        && normalized_query.contains(&prompt_memory.scope_key.to_lowercase())
    {
        score += 6.0;
        match_reasons.push("查询里显式命中了 scope_key".to_string());
    }

    add_hybrid_match_signals(
        &mut score,
        &mut matched_terms,
        &mut match_reasons,
        hybrid_scores,
    );

    if normalized_query != topic_key.trim().to_lowercase()
        && normalized_query != topic_title.trim().to_lowercase()
    {
        relevance::adjust(
            query,
            query_terms,
            &title,
            &body,
            &mut score,
            &mut match_reasons,
        );
    }

    if score <= 0.0 {
        return None;
    }

    let hybrid_scores = hybrid_score_explanation(hybrid_scores);
    let explanation = build_match_explanation(
        "长期记忆命中原因",
        &matched_terms,
        &[],
        &match_reasons,
        &hybrid_scores,
    );

    Some(SimilarPromptMemoryMatch {
        prompt_memory: prompt_memory_recall_item_enriched(
            prompt_memory,
            topics_by_id,
            source_runs_by_memory,
        ),
        similarity_score: (score * 100.0).round() / 100.0,
        explanation,
        matched_terms,
        match_reasons,
        hybrid_scores,
    })
}

fn build_recall_explanation(query_terms: &[String], query_phrases: &[String]) -> RecallExplanation {
    RecallExplanation {
        strategy: "近期、历史关键词与记忆来源候选合并去重；优先标题/请求直接涉及的问题及同段落多线索覆盖，结合 BM25 与词向量 RRF 排名，过滤弱相关尾部。"
            .to_string(),
        query_terms: query_terms.iter().take(12).cloned().collect(),
        query_phrases: query_phrases.iter().take(8).cloned().collect(),
        ranking_signals: vec![
            "matched_terms：查询词或短语命中 request/summary/memory 文本".to_string(),
            "matched_tags：查询命中 prompt_run_tags 的类型、值、展示名或 evidence".to_string(),
            "hybrid_scores.bm25_*：关键词召回分和排名".to_string(),
            "hybrid_scores.vector_*：本地词频与同义词扩展的相似度和排名，不是大模型 embedding".to_string(),
            "hybrid_scores.rrf_score：融合 BM25 与词向量排名，不再重复叠加原始分值".to_string(),
            "完整卡片：标题优先、全文匹配、查询词覆盖率加分；话题等信息降权辅助，完整话题名精确查询仍优先".to_string(),
            "复杂问题：同段落覆盖及所问动作/状态优先；单一通用词命中降权，不据此认定任务已完成".to_string(),
            "match_reasons：人工可读的主要加分或降权原因".to_string(),
        ],
    }
}

fn hybrid_score_explanation(hybrid_scores: &HybridSearchScores) -> HybridScoreExplanation {
    HybridScoreExplanation {
        bm25_score: round_recall_score(hybrid_scores.bm25_score),
        vector_score: round_recall_score(hybrid_scores.vector_score),
        rrf_score: round_recall_score(hybrid_scores.rrf_score),
        bm25_rank: hybrid_scores.bm25_rank,
        vector_rank: hybrid_scores.vector_rank,
    }
}

fn build_match_explanation(
    title: &str,
    matched_terms: &[String],
    matched_tags: &[String],
    match_reasons: &[String],
    hybrid_scores: &HybridScoreExplanation,
) -> String {
    let mut parts = Vec::new();
    if !match_reasons.is_empty() {
        parts.push(match_reasons.join("；"));
    }
    if !matched_terms.is_empty() {
        parts.push(format!(
            "命中词：{}",
            join_labels(
                &matched_terms
                    .iter()
                    .take(8)
                    .map(|term| term.as_str())
                    .collect::<Vec<_>>()
            )
        ));
    }
    if !matched_tags.is_empty() {
        parts.push(format!(
            "命中标签：{}",
            join_labels(
                &matched_tags
                    .iter()
                    .take(6)
                    .map(|tag| tag.as_str())
                    .collect::<Vec<_>>()
            )
        ));
    }
    if hybrid_scores.bm25_rank.is_some()
        || hybrid_scores.vector_rank.is_some()
        || hybrid_scores.rrf_score > 0.0
    {
        parts.push(format!(
            "混合检索：BM25排名={:?}，向量排名={:?}，RRF={:.4}",
            hybrid_scores.bm25_rank, hybrid_scores.vector_rank, hybrid_scores.rrf_score
        ));
    }

    if parts.is_empty() {
        format!("{title}：轻量混合召回认为该结果与查询相关。")
    } else {
        format!("{title}：{}。", parts.join("；"))
    }
}

fn round_recall_score(score: f32) -> f32 {
    (score * 10000.0).round() / 10000.0
}

fn add_hybrid_match_signals(
    score: &mut f32,
    matched_terms: &mut Vec<String>,
    match_reasons: &mut Vec<String>,
    hybrid_scores: &HybridSearchScores,
) {
    // Fuse ranks only. Adding raw BM25 again would double count lexical matches
    // and overwhelm the bounded vector score; raw scores stay in the explanation.
    if hybrid_scores.bm25_score > 0.0 {
        if let Some(rank) = hybrid_scores.bm25_rank {
            match_reasons.push(format!("Hybrid Search: BM25 关键词召回第 {rank} 名"));
        }
    }

    if hybrid_scores.vector_score >= HYBRID_VECTOR_INCLUDE_THRESHOLD {
        if let Some(rank) = hybrid_scores.vector_rank {
            match_reasons.push(format!("Hybrid Search: 向量语义召回第 {rank} 名"));
        }
    }

    if hybrid_scores.rrf_score > 0.0 {
        *score += hybrid_scores.rrf_score * 600.0;
        match_reasons.push(format!(
            "Hybrid Search: RRF 融合分 {:.4}",
            hybrid_scores.rrf_score
        ));
    }

    if (hybrid_scores.bm25_score > 0.0
        || hybrid_scores.vector_score >= HYBRID_VECTOR_INCLUDE_THRESHOLD)
        && matched_terms.is_empty()
    {
        // A synonym/vector hit is not proof that every query word occurs in the card.
        matched_terms.extend(hybrid_scores.matched_terms.iter().take(8).cloned());
    }
}

fn is_verification_prompt_run(
    prompt_run: &PromptRun,
    request_text: &str,
    response_text: &str,
) -> bool {
    let session_id = prompt_run.session_id.as_deref().unwrap_or_default();
    if session_id.starts_with("verify-") || session_id.contains("-verify-") {
        return true;
    }

    if [
        "验证",
        "复测",
        "测试部署",
        "部署后",
        "是否已经启用",
        "是否会自动",
    ]
    .iter()
    .any(|marker| request_text.contains(marker))
    {
        return true;
    }

    [
        "复测",
        "实测",
        "验证 MCP",
        "验证部署",
        "验证线上",
        "部署验证",
    ]
    .iter()
    .any(|marker| response_text.contains(marker))
}

fn classify_run_kind(prompt_run: &PromptRun, prompt_run_tags: &[PromptRunTag]) -> String {
    let request_text = compact_search_text(&prompt_run.request_text, 180);
    let response_text = prompt_run
        .response_summary
        .as_deref()
        .map(|text| compact_search_text(text, 180))
        .or_else(|| {
            prompt_run
                .response_text
                .as_deref()
                .map(|text| compact_search_text(text, 180))
        })
        .unwrap_or_default();
    let combined_text = format!("{request_text} {response_text}");

    if is_verification_prompt_run(prompt_run, &request_text, &response_text)
        || tag_value_in(prompt_run_tags, "intent", &["verification"])
        || tag_type_in(
            prompt_run_tags,
            &["verification_status", "verification_target"],
        )
    {
        return "verification".to_string();
    }

    if tag_value_in(prompt_run_tags, "intent", &["debugging"])
        || ["报错", "错误", "失败", "排查", "定位", "upsert", "failed"]
            .iter()
            .any(|marker| combined_text.contains(marker))
    {
        return "debugging".to_string();
    }

    if tag_value_in(prompt_run_tags, "intent", &["implementation", "refactor"])
        || tag_value_in(prompt_run_tags, "stage", &["implementation"])
        || tag_value_in(
            prompt_run_tags,
            "change_type",
            &["api", "behavior", "config", "logging", "schema"],
        )
        || ["补", "改", "删除", "加上", "接入", "实现"]
            .iter()
            .any(|marker| request_text.contains(marker))
    {
        return "implementation".to_string();
    }

    if tag_value_in(prompt_run_tags, "activity_type", &["status_review"])
        || ["总结", "汇总", "分析", "拉取", "展示"]
            .iter()
            .any(|marker| request_text.contains(marker))
    {
        return "summary".to_string();
    }

    if tag_value_in(
        prompt_run_tags,
        "intent",
        &["design_discussion", "planning"],
    ) || tag_value_in(
        prompt_run_tags,
        "stage",
        &["design", "planning", "exploration"],
    ) || tag_value_in(prompt_run_tags, "status", &["decision_made"])
    {
        return "design".to_string();
    }

    if tag_value_in(prompt_run_tags, "intent", &["explanation"])
        || ["是什么", "什么意思", "为什么", "咋样"]
            .iter()
            .any(|marker| request_text.contains(marker))
    {
        return "explanation".to_string();
    }

    "other".to_string()
}

fn combined_compact_run_text(prompt_run: &PromptRun) -> String {
    let request_text = compact_search_text(&prompt_run.request_text, 180);
    let response_text = prompt_run
        .response_summary
        .as_deref()
        .map(|text| compact_search_text(text, 180))
        .or_else(|| {
            prompt_run
                .response_text
                .as_deref()
                .map(|text| compact_search_text(text, 180))
        })
        .unwrap_or_default();

    format!("{request_text} {response_text}")
}

fn tag_value_in(prompt_run_tags: &[PromptRunTag], tag_type: &str, values: &[&str]) -> bool {
    prompt_run_tags.iter().any(|tag| {
        tag.tag_type == tag_type
            && values
                .iter()
                .any(|value| tag.tag_value.eq_ignore_ascii_case(value))
    })
}

fn tag_type_in(prompt_run_tags: &[PromptRunTag], tag_types: &[&str]) -> bool {
    prompt_run_tags.iter().any(|tag| {
        tag_types
            .iter()
            .any(|tag_type| tag.tag_type.eq_ignore_ascii_case(tag_type))
    })
}

fn run_kind_rank(run_kind: &str) -> u8 {
    match run_kind {
        "implementation" => 0,
        "debugging" => 1,
        "design" => 2,
        "summary" => 3,
        "explanation" => 4,
        "verification" => 5,
        _ => 9,
    }
}

fn score_prompt_run_tag_match(
    tag: &PromptRunTag,
    normalized_query: &str,
    query_terms: &[String],
) -> f32 {
    let tag_text = searchable_tag_text(tag);
    let mut score = 0.0_f32;

    if normalized_query.chars().count() >= 2 {
        let tag_value = tag.tag_value.to_lowercase();
        let label = tag
            .label
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .to_lowercase();

        if !tag_value.is_empty()
            && (normalized_query.contains(&tag_value) || tag_text.contains(normalized_query))
        {
            score += tag_type_weight(&tag.tag_type) * 2.0;
        }
        if !label.is_empty()
            && (normalized_query.contains(&label) || tag_text.contains(normalized_query))
        {
            score += tag_type_weight(&tag.tag_type) * 1.6;
        }
    }

    for term in query_terms {
        if is_generic_tech_term(term) {
            continue;
        }

        if tag_text.contains(term) {
            score += tag_type_weight(&tag.tag_type) * term_weight(term);
        }
    }

    score
}

fn tag_type_weight(tag_type: &str) -> f32 {
    match tag_type {
        "intent" => 1.8,
        "component" => 1.6,
        "change_type" => 1.3,
        "stage" => 1.1,
        "status" => 0.45,
        _ => 1.0,
    }
}

/// 给关键词一个粗粒度权重。
///
/// 更具体、更长的词权重大一点；像 “mcp / 工具 / 接口” 这种泛技术词先降权，
/// 避免它们把排序带偏成“什么都像”。
fn term_weight(term: &str) -> f32 {
    if is_hard_signal_term(term) {
        return 4.2;
    }

    if is_low_signal_recall_term(term) {
        return 0.18;
    }

    if is_generic_tech_term(term) {
        return 0.35;
    }

    match term.chars().count() {
        0..=2 => 1.0,
        3..=4 => 1.75,
        5..=8 => 2.5,
        _ => 3.0,
    }
}

fn phrase_weight(phrase: &str) -> f32 {
    let base = match phrase.chars().count() {
        0..=4 => 2.0,
        5..=8 => 3.0,
        9..=16 => 4.0,
        _ => 4.8,
    };

    if is_hard_signal_phrase(phrase) {
        base + 4.0
    } else if is_low_signal_identifier_phrase(phrase) {
        base * 0.25
    } else if is_generic_identifier_phrase(phrase) {
        base * 0.55
    } else if phrase.contains('_') || phrase.contains('-') || phrase.contains('/') {
        base + 1.0
    } else {
        base
    }
}

fn is_hard_signal_phrase(phrase: &str) -> bool {
    let normalized = phrase.trim().to_lowercase();
    if normalized.is_empty() {
        return false;
    }

    is_error_code_term(&normalized)
        || (!is_generic_identifier_phrase(&normalized) && is_identifier_like(&normalized))
        || normalized
            .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
            .any(is_hard_signal_term)
}

fn is_generic_identifier_phrase(phrase: &str) -> bool {
    if !is_identifier_like(phrase) {
        return false;
    }

    let parts = phrase
        .split(|ch: char| matches!(ch, '_' | '-' | '/' | ' '))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();

    parts.len() >= 2 && parts.iter().all(|part| is_generic_tech_term(part))
}

fn is_low_signal_identifier_phrase(phrase: &str) -> bool {
    if !is_identifier_like(phrase) {
        return false;
    }

    let parts = phrase
        .split(|ch: char| matches!(ch, '_' | '-' | '/' | ' '))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();

    parts.len() >= 2 && parts.iter().all(|part| is_low_signal_recall_term(part))
}

fn is_identifier_like(term: &str) -> bool {
    term.contains('_') || term.contains('-') || term.contains('/') || term.contains("::")
}

fn is_error_code_term(term: &str) -> bool {
    term.chars().count() >= 3 && term.chars().all(|ch| ch.is_ascii_digit())
}

fn is_hard_signal_term(term: &str) -> bool {
    is_error_code_term(term)
        || matches!(
            term,
            "rbatis"
                | "mysql"
                | "sql"
                | "ddl"
                | "xml"
                | "json"
                | "mapper"
                | "constraint"
                | "index"
                | "syntax"
                | "prepare"
                | "duplicate"
                | "claim_due"
                | "claim"
                | "claimed"
                | "failed"
        )
}

fn retrieval_term_weight(term: &str) -> f32 {
    if is_hard_signal_term(term) {
        1.8
    } else if is_low_signal_recall_term(term) {
        0.12
    } else if is_generic_tech_term(term) {
        0.35
    } else {
        1.0
    }
}

fn is_low_signal_recall_term(term: &str) -> bool {
    matches!(
        term,
        "api"
            | "v1"
            | "v2"
            | "url"
            | "uri"
            | "base"
            | "base_url"
            | "http"
            | "https"
            | "rest"
            | "endpoint"
    )
}

fn is_generic_tech_term(term: &str) -> bool {
    matches!(
        term,
        "mcp"
            | "工具"
            | "高层"
            | "查询"
            | "接口"
            | "项目"
            | "当前"
            | "功能"
            | "实现"
            | "prompt"
            | "run"
            | "runs"
            | "tag"
            | "tags"
            | "memory"
            | "digest"
            | "backend"
            | "job"
            | "jobs"
            | "llm"
            | "codex"
            | "api"
            | "v1"
            | "v2"
            | "url"
            | "uri"
            | "base"
            | "base_url"
            | "http"
            | "https"
            | "rest"
            | "endpoint"
    )
}

fn recency_bonus(index: usize) -> f32 {
    match index {
        0..=2 => 1.5,
        3..=5 => 1.0,
        6..=10 => 0.6,
        11..=20 => 0.3,
        _ => 0.1,
    }
}

fn summarize_outcomes(prompt_runs: &[PromptRun]) -> Vec<OutcomeSummary> {
    let mut counts = HashMap::<String, usize>::new();

    for prompt_run in prompt_runs {
        let outcome = prompt_run
            .outcome
            .clone()
            .unwrap_or_else(|| "unknown".to_string());
        *counts.entry(outcome).or_default() += 1;
    }

    let mut outcomes = counts
        .into_iter()
        .map(|(outcome, run_count)| OutcomeSummary { outcome, run_count })
        .collect::<Vec<_>>();
    outcomes.sort_by(|left, right| {
        right
            .run_count
            .cmp(&left.run_count)
            .then_with(|| left.outcome.cmp(&right.outcome))
    });
    outcomes
}

fn summarize_project_focus(
    project: &str,
    prompt_runs: &[PromptRun],
    current_prompt_memory: Option<&PromptMemoryContext>,
    active_prompt_memories: &[PromptMemoryRecallItem],
    top_tags: &[ProjectTagSummary],
) -> String {
    if prompt_runs.is_empty() {
        if active_prompt_memories.is_empty() {
            return format!("项目 {project} 当前还没有 prompt run 记录。");
        }
        return format!(
            "项目 {project} 当前已有 {} 条 active prompt memories，可优先按长期记忆召回。",
            active_prompt_memories.len()
        );
    }

    let latest_run = &prompt_runs[0];
    // 项目主线摘要优先基于最新 request 来写。
    // 这样比直接拼长 response_summary 更短，也更接近“当前正在做什么”。
    let latest_summary = summarize_text(&latest_run.request_text, 48);
    let focus_text = if top_tags.is_empty() {
        "最近主要围绕日常开发推进".to_string()
    } else {
        format!(
            "最近主要围绕 {} 推进",
            join_labels(
                &top_tags
                    .iter()
                    .take(3)
                    .map(|tag| tag.label.as_str())
                    .collect::<Vec<_>>()
            )
        )
    };
    let prompt_memory_text = current_prompt_memory
        .map(|prompt_memory| format!("当前 prompt memory 是“{}”。", prompt_memory.title))
        .unwrap_or_else(|| {
            if active_prompt_memories.is_empty() {
                "当前还没有稳定的 prompt memory 绑定。".to_string()
            } else {
                let memory_titles = join_labels(
                    &active_prompt_memories
                        .iter()
                        .take(3)
                        .map(|memory| memory.title.as_str())
                        .collect::<Vec<_>>(),
                );
                format!(
                    "当前已有 {} 条 active prompt memories，优先参考“{}”。",
                    active_prompt_memories.len(),
                    memory_titles
                )
            }
        });

    format!("{focus_text} 最新一条 run 在处理“{latest_summary}”。{prompt_memory_text}")
}

fn join_labels(labels: &[&str]) -> String {
    match labels {
        [] => String::new(),
        [label] => (*label).to_string(),
        [left, right] => format!("{left} 和 {right}"),
        _ => {
            let mut combined = labels[..labels.len() - 1].join("、");
            combined.push_str(" 和 ");
            combined.push_str(labels[labels.len() - 1]);
            combined
        }
    }
}

fn tool_calls(metadata: &Value) -> Vec<Value> {
    metadata
        .get("tool_calls")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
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

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use chrono::Utc;
    use serde_json::json;
    use uuid::Uuid;

    use crate::domain::{PromptMemory, PromptRun, PromptRunTag};

    use super::{
        build_prompt_run_detail, classify_run_kind, compact_search_text, group_tags_by_prompt_run,
        hybrid_search_scores, normalize_context_limit, prompt_run_hybrid_text,
        prompt_run_page_cursor, score_similar_prompt_memory, score_similar_work, search_phrases,
        search_terms, summarize_project_focus, summarize_run_kinds, summarize_text,
        tool_call_count, top_project_tags, HybridSearchScores, PromptMemoryContext,
        PromptMemoryRecallItem, PromptRunPageCursor,
    };

    #[test]
    fn recall_tools_advertise_optional_project_and_nullable_response_scope() {
        use super::{FindSimilarWorkTool, GetTopicKnowledgeTool, McpTool};
        for (tool, required) in [
            (FindSimilarWorkTool.definition(), json!(["query"])),
            (GetTopicKnowledgeTool.definition(), json!([])),
        ] {
            assert_eq!(tool.input_schema["required"], required);
            assert!(tool.input_schema["properties"]["project"]["description"]
                .as_str()
                .unwrap()
                .contains("跨全部项目"));
            assert_eq!(
                tool.output_schema.unwrap()["properties"]["project"]["type"],
                json!(["string", "null"])
            );
        }
    }

    #[test]
    fn history_terms_deduplicate_the_full_query_and_bound_count_and_unicode_length() {
        let select = |q: &str| super::memory_recall_terms(q, &search_terms(q));
        assert!(select("  长期主义  ").contains(&"长期主义".into()));
        assert_eq!(select("MiXeD"), ["mixed"]);
        let query = "alpha beta gamma delta epsilon zeta theta iota kappa alpha";
        let terms = select(query);
        assert!(terms.len() <= 16);
        assert_eq!(terms[0], query);
        assert_eq!(terms.iter().collect::<HashSet<_>>().len(), terms.len());
        assert_eq!(select(&"忆".repeat(160))[0], "忆".repeat(128));
        assert!(select(&"忆".repeat(160))
            .iter()
            .all(|s| s.chars().count() <= 128));
    }

    #[test]
    fn history_terms_split_chinese_conjunctions_and_keep_mixed_identifiers() {
        let select = |q: &str| super::memory_recall_terms(q, &search_terms(q));
        for (query, expected) in [
            (
                "事务重算、成本和价格精度",
                vec!["事务重算", "成本", "价格精度", "重算", "价格"],
            ),
            (
                "取消与异步生命周期、RequestExecutor",
                vec!["取消", "异步生命周期", "requestexecutor", "异步", "生命"],
            ),
            (
                "交易过滤与代币审计、cancel_request",
                vec!["交易过滤", "代币审计", "cancel_request"],
            ),
        ] {
            let terms = select(query);
            for term in expected {
                assert!(terms.contains(&term.to_owned()), "{term}: {terms:?}");
            }
            assert!(terms.len() <= 16);
        }
    }

    #[test]
    fn summarizes_first_meaningful_line() {
        let summary = summarize_text("\n  第一行内容  \n第二行内容", 20);
        assert_eq!(summary, "第一行内容");
    }

    #[test]
    fn counts_tool_calls_from_metadata() {
        let count = tool_call_count(&json!({
            "tool_calls": [{ "tool_name": "exec_command" }, { "tool_name": "write_stdin" }]
        }));

        assert_eq!(count, 2);
    }

    #[test]
    fn tool_call_count_prefers_recorded_total_when_tool_calls_are_truncated() {
        let saved_calls = (0..64)
            .map(|idx| json!({ "tool_name": format!("tool_{idx}") }))
            .collect::<Vec<_>>();
        let metadata = json!({
            "tool_call_count": 237,
            "tool_calls": saved_calls
        });

        assert_eq!(tool_call_count(&metadata), 237);

        let mut run = build_prompt_run("inspect truncated tool calls", Some("summary"));
        run.metadata = metadata;
        let detail = build_prompt_run_detail(run, None, Vec::new(), Vec::new());

        assert_eq!(detail.tool_call_count, 237);
        assert_eq!(detail.tool_call_saved_count, 64);
        assert_eq!(detail.tool_calls.len(), 64);

        let encoded = serde_json::to_value(&detail).expect("serialize PromptRunDetail");
        assert_eq!(encoded["tool_call_count"], json!(237));
        assert_eq!(encoded["tool_call_saved_count"], json!(64));
    }

    #[test]
    fn tool_call_count_falls_back_to_saved_len_when_missing_or_smaller() {
        let metadata_missing = json!({
            "tool_calls": [
                { "tool_name": "exec_command" },
                { "tool_name": "read_file" },
                { "tool_name": "write_file" }
            ]
        });
        assert_eq!(tool_call_count(&metadata_missing), 3);

        let metadata_smaller = json!({
            "tool_call_count": 1,
            "tool_calls": [
                { "tool_name": "exec_command" },
                { "tool_name": "read_file" },
                { "tool_name": "write_file" }
            ]
        });
        assert_eq!(tool_call_count(&metadata_smaller), 3);

        let metadata_only_total = json!({
            "tool_call_count": 42
        });
        assert_eq!(tool_call_count(&metadata_only_total), 42);
    }

    #[test]
    fn extracts_top_project_tags_from_recent_runs() {
        let prompt_runs = vec![
            build_prompt_run(
                "补一下 MCP 查询工具",
                Some("增加 memory_get_current_project_context"),
            ),
            build_prompt_run("修一下 DDL 和 mapper 的主键", Some("补 schema 相关缺口")),
        ];
        let prompt_run_tags = vec![
            build_prompt_run_tag(prompt_runs[0].id, "component", "mcp", "MCP"),
            build_prompt_run_tag(prompt_runs[1].id, "change_type", "schema", "Schema"),
        ];
        let tags = top_project_tags(&prompt_runs, &prompt_run_tags, 5);

        let names = tags.into_iter().map(|tag| tag.tag).collect::<Vec<_>>();
        assert!(names.contains(&"component=mcp".to_string()));
        assert!(names.contains(&"change_type=schema".to_string()));
    }

    #[test]
    fn top_project_tags_prioritizes_topic_tags_over_status() {
        let prompt_runs = (0..8)
            .map(|_| build_prompt_run("持续开发", Some("已完成")))
            .collect::<Vec<_>>();
        let mut prompt_run_tags = prompt_runs
            .iter()
            .map(|run| build_prompt_run_tag(run.id, "status", "success", "已完成"))
            .collect::<Vec<_>>();
        for run in prompt_runs.iter().take(3) {
            prompt_run_tags.push(build_prompt_run_tag(run.id, "component", "mcp", "MCP 工具"));
        }

        let tags = top_project_tags(&prompt_runs, &prompt_run_tags, 2);

        assert_eq!(tags[0].tag, "component=mcp");
        assert_eq!(tags[1].tag, "status=success");
    }

    #[test]
    fn summarizes_project_focus_from_recent_runs() {
        let prompt_run = build_prompt_run("最近这个项目的 runs", Some("先补两个高层 MCP 读工具"));
        let prompt_run_tags = vec![build_prompt_run_tag(
            prompt_run.id,
            "component",
            "mcp",
            "MCP",
        )];
        let top_tags = top_project_tags(std::slice::from_ref(&prompt_run), &prompt_run_tags, 3);
        let summary = summarize_project_focus(
            "shrimp-memory",
            &[prompt_run],
            Some(&PromptMemoryContext {
                id: Uuid::new_v4(),
                scope_key: "project/shrimp-memory/dev/default".to_string(),
                title: "shrimp-memory 持续开发".to_string(),
                rationale: None,
            }),
            &[],
            &top_tags,
        );

        assert!(summary.contains("MCP"));
        assert!(summary.contains("shrimp-memory 持续开发"));
    }

    #[test]
    fn extracts_search_terms_for_mixed_query() {
        let terms = search_terms("获取 map 的函数");
        assert!(terms.contains(&"获取".to_string()));
        assert!(terms.contains(&"map".to_string()));
        assert!(terms.contains(&"函数".to_string()));
    }

    #[test]
    fn hybrid_search_scores_merge_bm25_and_vector_ranks() {
        let documents = vec![
            (
                "keyword".to_string(),
                "实现 Hybrid search 的 BM25 keyword matching 和 RRF 融合".to_string(),
            ),
            (
                "vector".to_string(),
                "接入向量语义召回和本地检索".to_string(),
            ),
            ("noise".to_string(), "无关的部署日志".to_string()),
        ];

        let scores = hybrid_search_scores("Hybrid search 向量召回 RRF", &documents);

        let keyword = scores.get("keyword").expect("keyword score");
        let vector = scores.get("vector").expect("vector score");
        let noise = scores.get("noise").expect("noise score");
        assert!(keyword.bm25_score > 0.0);
        assert!(vector.vector_score >= super::HYBRID_VECTOR_INCLUDE_THRESHOLD);
        assert!(keyword.rrf_score > noise.rrf_score);
        assert!(vector.rrf_score > noise.rrf_score);
    }

    #[test]
    fn similar_work_downweights_low_signal_url_terms() {
        let dns_run = build_prompt_run(
            "shrimp-memory 部署在 Docker 容器里，host.docker.internal DNS 解析失败",
            Some("建议改用容器服务名或 nginx 暴露地址。"),
        );
        let generic_url_run = build_prompt_run(
            "配置 SHRIMP_MEMORY_BASE_URL，检查 /api/v1、MCP、base url 和 endpoint",
            Some("确认 nginx 代理和 API 地址配置。"),
        );
        let query = "host.docker.internal nginx /api/v1 MCP base url DNS 解析失败";
        let query_terms = search_terms(query);
        let query_phrases = search_phrases(query, &query_terms);
        let documents = vec![
            (
                dns_run.id.to_string(),
                prompt_run_hybrid_text(&dns_run, &[]),
            ),
            (
                generic_url_run.id.to_string(),
                prompt_run_hybrid_text(&generic_url_run, &[]),
            ),
        ];
        let hybrid_scores = hybrid_search_scores(query, &documents);

        let dns_score = score_similar_work(
            &dns_run,
            &[],
            query,
            &query_terms,
            &query_phrases,
            3,
            hybrid_scores
                .get(&dns_run.id.to_string())
                .cloned()
                .unwrap_or_default(),
        )
        .expect("dns run should score");
        let dns_hybrid_score = hybrid_scores
            .get(&dns_run.id.to_string())
            .cloned()
            .unwrap_or_default();
        let generic_hybrid_score = hybrid_scores
            .get(&generic_url_run.id.to_string())
            .cloned()
            .unwrap_or_default();
        let generic_score = score_similar_work(
            &generic_url_run,
            &[],
            query,
            &query_terms,
            &query_phrases,
            3,
            generic_hybrid_score.clone(),
        )
        .expect("generic url run should score");

        assert!(
            dns_score.similarity_score > generic_score.similarity_score,
            "{} should outrank {}",
            dns_score.similarity_score,
            generic_score.similarity_score
        );
        assert!(dns_score
            .matched_terms
            .iter()
            .any(|term| term == "解析失败"));
        assert_eq!(dns_hybrid_score.bm25_rank, Some(1));
        assert_ne!(generic_hybrid_score.bm25_rank, Some(1));
    }

    #[test]
    fn scores_similar_work_with_matched_terms_and_tags() {
        let prompt_run = build_prompt_run(
            "补一下 MCP 查询工具",
            Some("增加 memory_get_current_project_context"),
        );
        let prompt_run_tags = vec![build_prompt_run_tag(
            prompt_run.id,
            "component",
            "mcp",
            "MCP",
        )];

        let result = score_similar_work(
            &prompt_run,
            &prompt_run_tags,
            "再补一个高层 MCP 工具",
            &search_terms("再补一个高层 MCP 工具"),
            &search_phrases(
                "再补一个高层 MCP 工具",
                &search_terms("再补一个高层 MCP 工具"),
            ),
            0,
            HybridSearchScores::default(),
        )
        .expect("should match similar work");

        assert!(result.similarity_score > 0.0);
        assert_eq!(result.run_kind, "implementation");
        assert!(result.matched_tags.contains(&"MCP".to_string()));
    }

    #[test]
    fn project_focus_summary_stays_concise() {
        let summary = summarize_project_focus(
            "shrimp-memory",
            &[build_prompt_run(
                "你去mcp 分批捞一下最近的200条数据，再分析一下要怎么搞好一点",
                Some("很长很长的响应。工具调用13次：curl ..."),
            )],
            None,
            &[],
            &[],
        );

        assert!(summary.contains("你去mcp 分批捞一下最近的200条数据"));
        assert!(!summary.contains("工具调用"));
    }

    #[test]
    fn context_limit_allows_more_than_default_memory_window() {
        assert_eq!(normalize_context_limit(Some(16)), 16);
        assert_eq!(normalize_context_limit(Some(200)), 100);
    }

    #[test]
    fn project_focus_mentions_active_prompt_memories_when_unbound() {
        let summary = summarize_project_focus(
            "shrimp-memory",
            &[build_prompt_run(
                "继续优化召回层",
                Some("接入 prompt_memories"),
            )],
            None,
            &[PromptMemoryRecallItem {
                project: Some("shrimp-memory".into()),
                id: Uuid::new_v4(),
                topic_id: None,
                topic_key: Some("memory".to_string()),
                topic_title: Some("记忆召回".to_string()),
                revision_no: 1,
                status: "active".to_string(),
                scope_key: "project/shrimp-memory/memory/recall".to_string(),
                title: "召回层优先使用归纳记忆".to_string(),
                prompt: "完整记忆".into(),
                prompt_summary: "召回时先看 prompt_memories，再看原始 runs。".to_string(),
                rationale: None,
                remark: None,
                source_run_ids: Vec::new(),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            }],
            &[],
        );

        assert!(summary.contains("active prompt memories"));
        assert!(summary.contains("召回层优先使用归纳记忆"));
    }

    #[test]
    fn similar_work_prefers_request_match_over_response_only_match() {
        let request_match = build_prompt_run("补一个 map 查询工具", Some("已经补好了"));
        let response_only_match = build_prompt_run(
            "做数据分析",
            Some("这里提到了 map 查询工具，但是它只在响应里出现"),
        );

        let request_score = score_similar_work(
            &request_match,
            &[],
            "补一个 map 查询工具",
            &search_terms("补一个 map 查询工具"),
            &search_phrases("补一个 map 查询工具", &search_terms("补一个 map 查询工具")),
            1,
            HybridSearchScores::default(),
        )
        .expect("request match should score");
        let response_score = score_similar_work(
            &response_only_match,
            &[],
            "补一个 map 查询工具",
            &search_terms("补一个 map 查询工具"),
            &search_phrases("补一个 map 查询工具", &search_terms("补一个 map 查询工具")),
            1,
            HybridSearchScores::default(),
        )
        .expect("response match should score");

        assert!(request_score.similarity_score > response_score.similarity_score);
    }

    #[test]
    fn similar_work_keeps_strong_untagged_text_and_drops_unrelated_recent_tag_noise() {
        let strong_untagged = build_prompt_run(
            "那就是可以将 prompt_memory 接入到im ，然后通过task ，然后对接llm ，im 里面去人工确认用那个，是不是这个流程就闭环了",
            Some("确认 prompt_memory 候选、LLM 归纳、IM 人工确认这条长期记忆闭环。"),
        );
        let generic_tagged = build_prompt_run(
            "bin 没必要 搞 memory_record_prompt_turn了，先记录 memory_record_prompt_run吧",
            Some("移除 bin 中 memory_record_prompt_turn 逻辑，仅保留 memory_record_prompt_run 并通过测试"),
        );
        let generic_tags = vec![
            build_prompt_run_tag(generic_tagged.id, "component", "hook", "Hook"),
            build_prompt_run_tag(generic_tagged.id, "intent", "refactor", "重构"),
            build_prompt_run_tag(generic_tagged.id, "change_type", "behavior", "行为变更"),
            build_prompt_run_tag(generic_tagged.id, "status", "success", "成功"),
        ];
        let query = "prompt_memory 候选 LLM 归纳 IM 人工确认 长期记忆 闭环";
        let query_terms = search_terms(query);
        let query_phrases = search_phrases(query, &query_terms);

        let strong_score = score_similar_work(
            &strong_untagged,
            &[],
            query,
            &query_terms,
            &query_phrases,
            3,
            HybridSearchScores::default(),
        )
        .expect("strong text match should score");
        let generic_score = score_similar_work(
            &generic_tagged,
            &generic_tags,
            query,
            &query_terms,
            &query_phrases,
            3,
            HybridSearchScores::default(),
        );

        assert!(strong_score.similarity_score > 0.0);
        assert!(
            generic_score.is_none(),
            "recency and unrelated tags must not turn an unmatched run into a result"
        );
        assert!(strong_score
            .match_reasons
            .iter()
            .any(|reason| reason.contains("文本强相关")));
    }

    #[test]
    fn scores_similar_prompt_memory_from_summary_text() {
        let prompt_memory = build_prompt_memory(
            "project/shrimp-memory/memory/recall",
            "召回层接入 prompt_memories",
            "召回时优先返回 active prompt_memories 作为长期归纳，再返回原始 prompt_runs 作为证据。",
        );
        let query = "召回层 prompt_memories 长期归纳";
        let query_terms = search_terms(query);
        let query_phrases = search_phrases(query, &query_terms);

        let result = score_similar_prompt_memory(
            &prompt_memory,
            &HashMap::new(),
            &HashMap::new(),
            query,
            &query_terms,
            &query_phrases,
            &HybridSearchScores::default(),
        )
        .expect("prompt memory should match query");

        assert!(result.similarity_score > 0.0);
        assert_eq!(result.prompt_memory.title, "召回层接入 prompt_memories");
        assert!(result
            .match_reasons
            .iter()
            .any(|reason| reason.contains("归纳记忆")));
    }

    #[test]
    fn similar_work_demotes_verification_runs() {
        let implementation_run = build_prompt_run(
            "是不是 run的时候 自动管理 prompt_run_tags 好点吧",
            Some("实现 memory_record_prompt_run 写入后自动维护 prompt_run_tags。"),
        );
        let mut verification_run = build_prompt_run(
            "验证部署后 prompt_run 写入时自动生成 prompt_run_tags",
            Some("验证 MCP 写入 run 并自动维护 prompt_run_tags。"),
        );
        verification_run.session_id = Some("verify-auto-tags-2026-04-22".to_string());
        let query = "prompt_run_tags 自动维护";
        let query_terms = search_terms(query);
        let query_phrases = search_phrases(query, &query_terms);

        let implementation_score = score_similar_work(
            &implementation_run,
            &[],
            query,
            &query_terms,
            &query_phrases,
            3,
            HybridSearchScores::default(),
        )
        .expect("implementation run should score");
        let verification_score = score_similar_work(
            &verification_run,
            &[],
            query,
            &query_terms,
            &query_phrases,
            3,
            HybridSearchScores::default(),
        )
        .expect("verification run should still score");

        assert!(
            implementation_score.similarity_score > verification_score.similarity_score,
            "{} should outrank {}",
            implementation_score.similarity_score,
            verification_score.similarity_score
        );
        assert!(verification_score
            .match_reasons
            .iter()
            .any(|reason| reason.contains("验证类 run 已降权")));
    }

    #[test]
    fn similar_work_prioritizes_error_identifiers_over_generic_digest_mentions() {
        let exact_error_run = build_prompt_run(
            "我部署上去了，仍然报错\nERROR failed to claim prompt run digest jobs: 1064 (42000): near '; j.max_attempts' in claim_due mapper SQL",
            Some("修复 claim_due 的 rbatis XML 小于号转义导致 MySQL 1064。"),
        );
        let generic_digest_run = build_prompt_run(
            "PROMPT_RUN_DIGEST_BACKEND=disabled 改成什么的时候会自动生成",
            Some("解释 prompt_run_digest backend 配置以及 LLM 参数。"),
        );
        let query = "prompt_run_digest_jobs 兜底 打标签 failed to claim prompt run digest jobs 1064 rbatis XML lt claim_due";
        let query_terms = search_terms(query);
        let query_phrases = search_phrases(query, &query_terms);

        let exact_score = score_similar_work(
            &exact_error_run,
            &[],
            query,
            &query_terms,
            &query_phrases,
            5,
            HybridSearchScores::default(),
        )
        .expect("exact error run should score");
        let generic_score = score_similar_work(
            &generic_digest_run,
            &[],
            query,
            &query_terms,
            &query_phrases,
            0,
            HybridSearchScores::default(),
        )
        .expect("generic digest run should still score");

        assert!(
            exact_score.similarity_score > generic_score.similarity_score,
            "{} should outrank {}",
            exact_score.similarity_score,
            generic_score.similarity_score
        );
        assert!(exact_score
            .matched_terms
            .iter()
            .any(|term| term == "claim_due"));
        assert!(exact_score.matched_terms.iter().any(|term| term == "1064"));
        assert!(exact_score
            .match_reasons
            .iter()
            .any(|reason| reason.contains("错误/代码硬线索")));
    }

    #[test]
    fn run_kind_does_not_treat_implementation_validation_summary_as_verification() {
        let implementation_run =
            build_prompt_run("那小优化一下吧", Some("优化召回评分并验证通过。"));
        let tags = vec![build_prompt_run_tag(
            implementation_run.id,
            "intent",
            "implementation",
            "功能实现",
        )];

        assert_eq!(
            classify_run_kind(&implementation_run, &tags),
            "implementation"
        );
    }

    #[test]
    fn summarizes_run_kinds_from_recent_runs_and_tags() {
        let implementation_run = build_prompt_run("补一个 MCP 召回工具", Some("实现完成"));
        let design_run = build_prompt_run(
            "memory 要基于tag 去通过llm自动生成，然后人工确认吗？",
            Some("确认长期记忆生成策略"),
        );
        let verification_run = build_prompt_run(
            "验证部署后 prompt_run 写入时自动生成 prompt_run_tags",
            Some("验证 MCP 写入 run 并自动维护 prompt_run_tags。"),
        );
        let prompt_runs = vec![
            implementation_run.clone(),
            design_run.clone(),
            verification_run,
        ];
        let prompt_run_tags = vec![
            build_prompt_run_tag(
                implementation_run.id,
                "intent",
                "implementation",
                "功能实现",
            ),
            build_prompt_run_tag(design_run.id, "intent", "design_discussion", "设计讨论"),
        ];
        let tags_by_prompt_run = group_tags_by_prompt_run(&prompt_runs, &prompt_run_tags);

        let summaries = summarize_run_kinds(&prompt_runs, &tags_by_prompt_run);
        let kinds = summaries
            .into_iter()
            .map(|summary| (summary.run_kind, summary.run_count))
            .collect::<Vec<_>>();

        assert!(kinds.contains(&("implementation".to_string(), 1)));
        assert!(kinds.contains(&("design".to_string(), 1)));
        assert!(kinds.contains(&("verification".to_string(), 1)));
    }

    #[test]
    fn compact_search_text_drops_tool_call_tail() {
        let compact = compact_search_text("已经补好了。工具调用13次：curl ...", 120);
        assert_eq!(compact, "已经补好了。");
    }

    #[test]
    fn prompt_run_page_cursor_round_trips_for_next_request() {
        let mut prompt_run = build_prompt_run("分页拉项目历史", Some("返回 next_cursor"));
        prompt_run.id =
            Uuid::parse_str("11111111-2222-3333-4444-555555555555").expect("valid uuid");
        prompt_run.created_at = chrono::DateTime::parse_from_rfc3339("2026-07-08T01:02:03.123456Z")
            .expect("valid datetime")
            .with_timezone(&Utc);

        let cursor = prompt_run_page_cursor(&prompt_run);

        assert_eq!(cursor.before_created_at, "2026-07-08 09:02:03.123456");
        assert_eq!(cursor.before_id, prompt_run.id);

        let encoded = serde_json::to_value(&cursor).expect("serialize cursor");
        let decoded: PromptRunPageCursor =
            serde_json::from_value(encoded).expect("deserialize cursor");
        assert_eq!(decoded.before_created_at, cursor.before_created_at);
        assert_eq!(decoded.before_id, cursor.before_id);
    }

    fn build_prompt_run(request_text: &str, response_summary: Option<&str>) -> PromptRun {
        PromptRun {
            id: Uuid::new_v4(),
            prompt_memory_id: None,
            source: "codex".to_string(),
            session_id: Some("session-1".to_string()),
            project: Some("shrimp-memory".to_string()),
            request_text: request_text.to_string(),
            response_text: None,
            response_summary: response_summary.map(ToString::to_string),
            feedback: None,
            outcome: Some("success".to_string()),
            duration_seconds: None,
            metadata: json!({}),
            memory_extracted_at: None,
            created_at: Utc::now(),
        }
    }

    fn build_prompt_memory(scope_key: &str, title: &str, prompt: &str) -> PromptMemory {
        let id = Uuid::new_v4();
        PromptMemory {
            id,
            topic_id: None,
            revision_no: 1,
            scope_key: scope_key.to_string(),
            project: Some("shrimp-memory".to_string()),
            title: title.to_string(),
            prompt: prompt.to_string(),
            rationale: Some("测试用长期归纳".to_string()),
            remark: None,
            status: "active".to_string(),
            invalid_at: None,
            superseded_by: None,
            metadata: json!({}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn build_prompt_run_tag(
        prompt_run_id: Uuid,
        tag_type: &str,
        tag_value: &str,
        label: &str,
    ) -> PromptRunTag {
        PromptRunTag {
            id: Uuid::new_v4(),
            prompt_run_id,
            prompt_memory_id: None,
            project: Some("shrimp-memory".to_string()),
            tag_type: tag_type.to_string(),
            tag_value: tag_value.to_string(),
            label: Some(label.to_string()),
            source: "llm".to_string(),
            confidence: Some(0.9),
            evidence: Some(format!("{label} evidence")),
            status: "active".to_string(),
            metadata: json!({}),
            created_at: Utc::now(),
        }
    }
}
