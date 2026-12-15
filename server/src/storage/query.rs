use anyhow::{anyhow, Result};
use serde::Serialize;
use uuid::Uuid;

use crate::domain::{MemoryTopic, PromptMemory, PromptMemorySource, PromptRun, PromptRunTag};

use crate::domain::project_tree::{ProjectStats, ProjectTree};

pub const PROMPT_RUN_ORDER_LATEST: &str = "latest";

// Keep full reads within the signed range accepted by MySQL prepared LIMITs
// and SQLite. u64::MAX causes MySQL error 1690 with the current driver.
pub(crate) const UNBOUNDED_SQL_LIMIT: u64 = i64::MAX as u64;

#[derive(Clone, Debug)]
pub enum TimelineReadQuery {
    DatabaseProbe,
    RecallMemories(RecallMemoryQuery),
    RecallTopicMemories(PromptMemoryReadQuery),
    RecallRuns(PromptRunReadQuery),
    RecallRunSearch(RecallRunSearchQuery),
    RecallRunContext(RecallRunContextQuery),
    ProjectStats,
    ProjectTree {
        project: String,
        include_inactive: bool,
        q: String,
    },
    MemoryTopics(MemoryTopicReadQuery),
    PromptMemories(PromptMemoryReadQuery),
    PromptMemorySources(PromptMemorySourceReadQuery),
    PromptRuns(PromptRunReadQuery),
    PromptRunTags(PromptRunTagReadQuery),
}

#[derive(Clone, Debug)]
pub enum TimelineReadResult {
    DatabaseReady,
    RecallMemories(Vec<PromptMemory>),
    ProjectStats(Vec<ProjectStats>),
    ProjectTree(ProjectTree),
    MemoryTopics(Vec<MemoryTopic>),
    PromptMemories(Vec<PromptMemory>),
    PromptMemorySources(Vec<PromptMemorySource>),
    PromptRuns(Vec<PromptRun>),
    PromptRunTags(Vec<PromptRunTag>),
}

pub(crate) trait TypedTimelineQuery {
    type Output;

    fn into_query(self) -> TimelineReadQuery;
    fn decode_result(result: TimelineReadResult) -> Result<Self::Output>;
}

impl TimelineReadResult {
    pub fn into_memory_topics(self) -> Result<Vec<MemoryTopic>> {
        match self {
            Self::MemoryTopics(topics) => Ok(topics),
            _ => Err(anyhow!("timeline read result is not memory topics")),
        }
    }

    pub fn into_prompt_memories(self) -> Result<Vec<PromptMemory>> {
        match self {
            Self::PromptMemories(prompt_memories) => Ok(prompt_memories),
            _ => Err(anyhow!("timeline read result is not prompt memories")),
        }
    }

    pub fn into_prompt_memory_sources(self) -> Result<Vec<PromptMemorySource>> {
        match self {
            Self::PromptMemorySources(sources) => Ok(sources),
            _ => Err(anyhow!("timeline read result is not prompt memory sources")),
        }
    }

    pub fn into_prompt_runs(self) -> Result<Vec<PromptRun>> {
        match self {
            Self::PromptRuns(prompt_runs) => Ok(prompt_runs),
            _ => Err(anyhow!("timeline read result is not prompt runs")),
        }
    }

    pub fn into_prompt_run_tags(self) -> Result<Vec<PromptRunTag>> {
        match self {
            Self::PromptRunTags(tags) => Ok(tags),
            _ => Err(anyhow!("timeline read result is not prompt run tags")),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct RecallMemoryQuery {
    pub memory_id: Option<String>,
    pub project: Option<String>,
    /// Literal keywords in priority order, starting with the complete query.
    pub search_terms: Vec<String>,
    pub limit: u64,
    pub context_order: bool,
}

impl RecallMemoryQuery {
    pub(crate) fn keyword_limit(&self) -> u64 {
        self.limit.clamp(100, 200)
    }
}

/// Recall projections omit revision snapshots and tool payloads in SQL. Full
/// detail reads retain their original projections.
pub(crate) struct RecallTopicMemoryQuery(pub PromptMemoryReadQuery);

impl TypedTimelineQuery for RecallTopicMemoryQuery {
    type Output = Vec<PromptMemory>;
    fn into_query(self) -> TimelineReadQuery {
        TimelineReadQuery::RecallTopicMemories(self.0)
    }
    fn decode_result(result: TimelineReadResult) -> Result<Self::Output> {
        result.into_prompt_memories()
    }
}

pub(crate) struct RecallRunQuery(pub PromptRunReadQuery);

/// Bounded lightweight candidates. An empty keyword list reads recent/source
/// rows; otherwise rank literal request/summary matches across the scoped history.
#[derive(Clone, Debug, Serialize)]
pub struct RecallRunSearchQuery {
    pub runs: PromptRunReadQuery,
    pub search_terms: Vec<String>,
}

impl TypedTimelineQuery for RecallRunSearchQuery {
    type Output = Vec<PromptRun>;
    fn into_query(self) -> TimelineReadQuery {
        TimelineReadQuery::RecallRunSearch(self)
    }
    fn decode_result(result: TimelineReadResult) -> Result<Self::Output> {
        result.into_prompt_runs()
    }
}

/// Bounded source/follow-up lookup for MCP background context. Search terms are
/// literal substrings, not SQL patterns. Dates use the existing UTC+8 SQL format.
#[derive(Clone, Debug, Serialize)]
pub struct RecallRunContextQuery {
    pub runs: PromptRunReadQuery,
    pub after_created_at: Option<String>,
    pub search_terms: Vec<String>,
    pub original_text: bool,
}

impl TypedTimelineQuery for RecallRunContextQuery {
    type Output = Vec<PromptRun>;
    fn into_query(self) -> TimelineReadQuery {
        TimelineReadQuery::RecallRunContext(self)
    }
    fn decode_result(result: TimelineReadResult) -> Result<Self::Output> {
        result.into_prompt_runs()
    }
}

impl TypedTimelineQuery for RecallRunQuery {
    type Output = Vec<PromptRun>;
    fn into_query(self) -> TimelineReadQuery {
        TimelineReadQuery::RecallRuns(self.0)
    }
    fn decode_result(result: TimelineReadResult) -> Result<Self::Output> {
        result.into_prompt_runs()
    }
}

impl TypedTimelineQuery for RecallMemoryQuery {
    type Output = Vec<PromptMemory>;
    fn into_query(self) -> TimelineReadQuery {
        TimelineReadQuery::RecallMemories(self)
    }
    fn decode_result(result: TimelineReadResult) -> Result<Self::Output> {
        match result {
            TimelineReadResult::RecallMemories(rows) => Ok(rows),
            _ => Err(anyhow!("expected ranked active memories")),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct MemoryTopicReadQuery {
    pub ids: Vec<String>,
    pub id: Option<String>,
    pub project: Option<String>,
    pub topic_key: Option<String>,
    pub status: Option<String>,
    pub limit: u64,
}

impl MemoryTopicReadQuery {
    /// Identity resolution needs the complete catalog, including merge aliases.
    pub(crate) fn for_project_catalog(project: &str) -> Self {
        Self {
            ids: Vec::new(),
            id: None,
            project: Some(project.to_owned()),
            topic_key: None,
            status: None,
            limit: i64::MAX as u64,
        }
    }
}

impl TypedTimelineQuery for MemoryTopicReadQuery {
    type Output = Vec<MemoryTopic>;

    fn into_query(self) -> TimelineReadQuery {
        TimelineReadQuery::MemoryTopics(self)
    }

    fn decode_result(result: TimelineReadResult) -> Result<Self::Output> {
        result.into_memory_topics()
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct PromptMemoryReadQuery {
    pub topic_key: Option<String>,
    pub id: Option<String>,
    pub topic_id: Option<String>,
    pub scope_key: Option<String>,
    pub project: Option<String>,
    pub status: Option<String>,
    pub include_inactive: bool,
    pub limit: u64,
}

impl PromptMemoryReadQuery {
    #[allow(dead_code)]
    pub fn by_id(id: impl Into<String>) -> Self {
        Self {
            topic_key: None,
            id: Some(id.into()),
            topic_id: None,
            scope_key: None,
            project: None,
            status: None,
            include_inactive: true,
            limit: 1,
        }
    }
}

impl TypedTimelineQuery for PromptMemoryReadQuery {
    type Output = Vec<PromptMemory>;

    fn into_query(self) -> TimelineReadQuery {
        TimelineReadQuery::PromptMemories(self)
    }

    fn decode_result(result: TimelineReadResult) -> Result<Self::Output> {
        result.into_prompt_memories()
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct PromptMemorySourceReadQuery {
    pub prompt_memory_ids: Vec<String>,
    pub prompt_memory_id: Option<String>,
    pub prompt_run_id: Option<String>,
    pub project: Option<String>,
    pub relation_role: Option<String>,
    pub limit: u64,
}

impl TypedTimelineQuery for PromptMemorySourceReadQuery {
    type Output = Vec<PromptMemorySource>;

    fn into_query(self) -> TimelineReadQuery {
        TimelineReadQuery::PromptMemorySources(self)
    }

    fn decode_result(result: TimelineReadResult) -> Result<Self::Output> {
        result.into_prompt_memory_sources()
    }
}

/// Extraction keeps original text but only reads the metadata summary fields.
/// Full detail/digest reads and recall retain their own projections.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PromptRunProjection {
    Full,
    Recall,
    /// Candidate request/summary only; original responses are loaded after ranking.
    Search,
    Extraction,
    /// Request/response originals without large metadata/tool payloads.
    Original,
}

#[derive(Clone, Debug, Serialize)]
pub struct PromptRunReadQuery {
    pub ids: Vec<String>,
    pub id: Option<String>,
    pub prompt_memory_id: Option<String>,
    pub session_id: Option<String>,
    pub project: Option<String>,
    pub source: Option<String>,
    pub outcome: Option<String>,
    pub before_created_at: Option<String>,
    pub before_id: Option<String>,
    pub order: String,
    pub limit: u64,
}

impl PromptRunReadQuery {
    pub fn by_ids_oldest(ids: &[Uuid]) -> Self {
        Self {
            ids: ids.iter().map(Uuid::to_string).collect(),
            id: None,
            order: "oldest".into(),
            limit: ids.len() as u64,
            ..Self::by_id("")
        }
    }

    #[allow(dead_code)]
    pub fn by_id(id: impl Into<String>) -> Self {
        Self {
            ids: Vec::new(),
            id: Some(id.into()),
            prompt_memory_id: None,
            session_id: None,
            project: None,
            source: None,
            outcome: None,
            before_created_at: None,
            before_id: None,
            order: PROMPT_RUN_ORDER_LATEST.to_string(),
            limit: 1,
        }
    }

    #[allow(dead_code)]
    pub fn by_prompt_memory(prompt_memory_id: impl Into<String>, limit: u64) -> Self {
        Self {
            ids: Vec::new(),
            id: None,
            prompt_memory_id: Some(prompt_memory_id.into()),
            session_id: None,
            project: None,
            source: None,
            outcome: None,
            before_created_at: None,
            before_id: None,
            order: PROMPT_RUN_ORDER_LATEST.to_string(),
            limit: normalize_limit(limit),
        }
    }

    #[allow(dead_code)]
    pub fn by_session(session_id: impl Into<String>, limit: u64) -> Self {
        Self {
            ids: Vec::new(),
            id: None,
            prompt_memory_id: None,
            session_id: Some(session_id.into()),
            project: None,
            source: None,
            outcome: None,
            before_created_at: None,
            before_id: None,
            order: PROMPT_RUN_ORDER_LATEST.to_string(),
            limit: normalize_limit(limit),
        }
    }
}

impl TypedTimelineQuery for PromptRunReadQuery {
    type Output = Vec<PromptRun>;

    fn into_query(self) -> TimelineReadQuery {
        TimelineReadQuery::PromptRuns(self)
    }

    fn decode_result(result: TimelineReadResult) -> Result<Self::Output> {
        result.into_prompt_runs()
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct PromptRunTagReadQuery {
    pub prompt_run_ids: Vec<String>,
    pub id: Option<String>,
    pub prompt_run_id: Option<String>,
    pub prompt_memory_id: Option<String>,
    pub project: Option<String>,
    pub tag_type: Option<String>,
    pub tag_value: Option<String>,
    pub source: Option<String>,
    pub status: Option<String>,
    pub limit: u64,
}

impl PromptRunTagReadQuery {
    pub fn by_prompt_run(prompt_run_id: impl Into<String>, limit: u64) -> Self {
        Self {
            limit: normalize_limit(limit),
            ..Self::all_by_prompt_run(prompt_run_id)
        }
    }

    pub(crate) fn all_by_prompt_run(prompt_run_id: impl Into<String>) -> Self {
        Self {
            prompt_run_ids: Vec::new(),
            id: None,
            prompt_run_id: Some(prompt_run_id.into()),
            prompt_memory_id: None,
            project: None,
            tag_type: None,
            tag_value: None,
            source: None,
            status: None,
            limit: UNBOUNDED_SQL_LIMIT,
        }
    }
}

impl TypedTimelineQuery for PromptRunTagReadQuery {
    type Output = Vec<PromptRunTag>;

    fn into_query(self) -> TimelineReadQuery {
        TimelineReadQuery::PromptRunTags(self)
    }

    fn decode_result(result: TimelineReadResult) -> Result<Self::Output> {
        result.into_prompt_run_tags()
    }
}

fn normalize_limit(limit: u64) -> u64 {
    match limit {
        0 => 20,
        value => value.min(200),
    }
}
