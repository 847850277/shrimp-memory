use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use anyhow::{bail, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::{
    config::StorageConfig,
    domain::{
        MemoryTopic, PromptMemory, PromptMemoryCandidate, PromptMemoryExtractJob,
        PromptMemorySource, PromptRun, PromptRunDigestJob, PromptRunTag,
    },
};

// `storage/` 负责主线存储抽象以及具体后端实现。
// 当前维护 memory_topics / prompt_memories / prompt_memory_sources / prompt_runs / prompt_run_tags 以及后台 job 表。
pub(crate) mod mapper;
pub(crate) mod model;
mod mysql;
pub(crate) mod schema;
pub mod query;
pub(crate) mod topic_consolidate;
pub use topic_consolidate::{TopicConsolidation, TopicSnapshot};
pub(crate) mod sqlite;

use crate::domain::governance::{CurateMemory, MergeTopics, TopicMergeResult};
use mysql::MysqlStore;

/// Shared deadline for database reads, connection acquisition/checks and lock waits.
/// LLM budgets and connection retirement are separate policies.
pub(crate) const DB_OPERATION_TIMEOUT: Duration = Duration::from_secs(120);
/// Health samples have a separate budget so a stuck pool cannot stall monitoring.
pub(crate) const DB_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
#[allow(unused_imports)]
pub use query::PromptRunReadQuery;
pub(crate) use query::TypedTimelineQuery;
pub use query::{
    MemoryTopicReadQuery, PromptMemoryReadQuery, PromptMemorySourceReadQuery,
    PromptRunTagReadQuery, TimelineReadQuery, TimelineReadResult, PROMPT_RUN_ORDER_LATEST,
};

#[derive(Clone, Debug)]
pub enum PromptRunInsertOutcome {
    Inserted,
    AlreadyExists(Box<PromptRun>),
}

/// Index-only extraction window entry; large run bodies are loaded after claiming.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptRunPoolRef {
    pub id: Uuid,
    pub created_at: DateTime<Utc>,
}

impl From<&PromptRun> for PromptRunPoolRef {
    fn from(run: &PromptRun) -> Self {
        Self {
            id: run.id,
            created_at: run.created_at,
        }
    }
}

/// A classification decision is applied only while the same card revision is unclassified.
#[derive(Clone, Debug)]
pub struct PromptMemoryTopicAssignment {
    pub memory_id: Uuid,
    pub expected_revision_no: u32,
    pub topic: MemoryTopic,
}

#[async_trait]
pub trait TimelineWriteStore: Send + Sync {
    async fn bootstrap(&self) -> Result<()>;
    async fn curate_prompt_memory(&self, id: Uuid, patch: &CurateMemory) -> Result<PromptMemory>;
    async fn merge_topics(&self, request: &MergeTopics) -> Result<TopicMergeResult>;
    async fn upsert_memory_topic(&self, topic: &MemoryTopic) -> Result<()>;
    #[cfg(test)]
    async fn find_memory_topics_by_project(
        &self,
        project: &str,
        limit: u64,
    ) -> Result<Vec<MemoryTopic>>;
    /// Complete project catalog, including archived aliases needed to resolve merges.
    /// Unlike the display list, this must not truncate redirect chains.
    async fn find_memory_topics_for_project(&self, project: &str) -> Result<Vec<MemoryTopic>>;
    async fn find_topic_consolidation_projects(&self) -> Result<Vec<String>> {
        anyhow::bail!("topic consolidation is unsupported by this store")
    }
    async fn load_topic_snapshot(&self, _project: &str) -> Result<TopicSnapshot> {
        anyhow::bail!("topic consolidation is unsupported by this store")
    }
    async fn apply_topic_consolidation(&self, _plan: &TopicConsolidation) -> Result<()> {
        anyhow::bail!("topic consolidation is unsupported by this store")
    }
    async fn find_unclassified_memory_projects(&self) -> Result<Vec<String>>;
    async fn find_unclassified_prompt_memories(
        &self,
        project: &str,
        limit: u64,
    ) -> Result<Vec<PromptMemory>>;
    async fn find_memory_topic_counts(&self, project: &str) -> Result<HashMap<Uuid, u64>>;
    /// Returns actual persisted topic IDs. Does not change card content, revision or activity time.
    async fn bind_prompt_memory_topics(
        &self,
        project: &str,
        assignments: &[PromptMemoryTopicAssignment],
    ) -> Result<Vec<(Uuid, Uuid)>>;
    async fn get_prompt_memory(&self, id: Uuid) -> Result<Option<PromptMemory>>;
    async fn insert_prompt_memory(&self, prompt_memory: &PromptMemory) -> Result<Option<Uuid>>;
    /// CAS the complete card and bind evidence/runs/tags in one transaction.
    async fn update_prompt_memory_in_place(
        &self,
        expected: &PromptMemory,
        candidate: Option<&PromptMemoryCandidate>,
        run_ids: &[Uuid],
        tag_ids: &[Uuid],
    ) -> Result<PromptMemory>;
    async fn update_prompt_memory_lifecycle(
        &self,
        prompt_memory_id: Uuid,
        status: &str,
        invalid_at: DateTime<Utc>,
        superseded_by: Option<Uuid>,
    ) -> Result<()>;
    async fn upsert_prompt_memory_sources(&self, sources: &[PromptMemorySource]) -> Result<usize>;
    async fn insert_prompt_run(&self, prompt_run: &PromptRun) -> Result<PromptRunInsertOutcome>;
    async fn update_prompt_run_digest(&self, prompt_run: &PromptRun) -> Result<()>;
    async fn bind_prompt_runs_to_prompt_memory(
        &self,
        prompt_memory_id: Uuid,
        prompt_run_ids: &[Uuid],
    ) -> Result<usize>;
    async fn mark_prompt_runs_memory_extracted(
        &self,
        prompt_run_ids: &[Uuid],
        extracted_at: DateTime<Utc>,
    ) -> Result<usize>;
    async fn upsert_prompt_run_tag(&self, tag: &PromptRunTag) -> Result<()>;
    async fn bind_prompt_run_tags_to_prompt_memory(
        &self,
        prompt_memory_id: Uuid,
        prompt_run_tag_ids: &[Uuid],
    ) -> Result<usize>;
    async fn upsert_prompt_memory_extract_job(&self, job: &PromptMemoryExtractJob) -> Result<()>;
    async fn find_terminal_prompt_memory_extract_pool_fingerprints_by_project(
        &self,
        project: &str,
    ) -> Result<HashSet<String>>;
    async fn claim_prompt_memory_extract_job(
        &self,
        pool_fingerprint: &str,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
        locked_by: &str,
    ) -> Result<Option<PromptMemoryExtractJob>>;
    async fn mark_prompt_memory_extract_job_succeeded(
        &self,
        job_id: Uuid,
        result_type: &str,
        result_prompt_memory_id: Option<Uuid>,
        selected_run_ids: &[Uuid],
    ) -> Result<()>;
    async fn mark_prompt_memory_extract_job_skipped(
        &self,
        job_id: Uuid,
        result_type: &str,
        skip_reason: &str,
        next_retry_at: DateTime<Utc>,
    ) -> Result<()>;
    async fn mark_prompt_memory_extract_job_failed(
        &self,
        job_id: Uuid,
        error: &str,
        next_retry_at: DateTime<Utc>,
    ) -> Result<()>;
    async fn upsert_prompt_run_digest_job(&self, job: &PromptRunDigestJob) -> Result<()>;
    async fn start_prompt_run_digest_job(
        &self,
        job_id: Uuid,
        locked_at: DateTime<Utc>,
        locked_by: &str,
    ) -> Result<()>;
    async fn claim_prompt_run_digest_jobs(
        &self,
        limit: u64,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
        locked_by: &str,
    ) -> Result<Vec<PromptRunDigestJob>>;
    async fn mark_prompt_run_digest_job_succeeded(&self, job_id: Uuid) -> Result<()>;
    async fn mark_prompt_run_digest_job_failed(
        &self,
        job_id: Uuid,
        error: &str,
        next_retry_at: DateTime<Utc>,
    ) -> Result<()>;
    async fn get_prompt_run(&self, prompt_run_id: Uuid) -> Result<Option<PromptRun>>;
    /// Load exactly these IDs, ordered by created_at ASC, id ASC.
    /// Extraction-only read: complete original text with just the metadata summary fields.
    /// Detail reads and digest generation must use the full run read APIs instead.
    async fn get_prompt_runs_by_ids(&self, prompt_run_ids: &[Uuid]) -> Result<Vec<PromptRun>>;
    async fn find_prompt_runs_without_active_tags(
        &self,
        cutoff_created_at: DateTime<Utc>,
        limit: u64,
    ) -> Result<Vec<PromptRun>>;
    async fn find_prompt_run_projects_without_prompt_memory(
        &self,
        min_selected_runs: usize,
        project_filter: Option<&str>,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<String>>;
    async fn find_oldest_prompt_runs_without_prompt_memory_by_project(
        &self,
        project: &str,
        after: Option<(DateTime<Utc>, Uuid)>,
        limit: u64,
    ) -> Result<Vec<PromptRun>>;
    async fn find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project(
        &self,
        project: &str,
        after: Option<(DateTime<Utc>, Uuid)>,
        limit: u64,
    ) -> Result<Vec<PromptRunPoolRef>>;
    async fn find_active_prompt_memories_by_project(
        &self,
        project: &str,
        limit: u64,
    ) -> Result<Vec<PromptMemory>>;
    async fn find_prompt_memory_projects_with_active_memories(
        &self,
        limit: u64,
    ) -> Result<Vec<String>>;
    async fn find_active_prompt_run_tags_for_runs(
        &self,
        prompt_run_ids: &[Uuid],
        limit_per_run: u64,
    ) -> Result<Vec<PromptRunTag>>;
}

#[async_trait]
pub trait TimelineReadStore: Send + Sync {
    async fn query(&self, query: TimelineReadQuery) -> Result<TimelineReadResult>;
}

#[async_trait]
pub(crate) trait TimelineReadStoreExt: TimelineReadStore {
    async fn fetch<Q>(&self, query: Q) -> Result<Q::Output>
    where
        Q: TypedTimelineQuery + Send,
    {
        let result = self.query(query.into_query()).await?;
        Q::decode_result(result)
    }
}

impl<T> TimelineReadStoreExt for T where T: TimelineReadStore + ?Sized {}

pub struct TimelineStores {
    pub reader: Arc<dyn TimelineReadStore>,
    pub writer: Arc<dyn TimelineWriteStore>,
}

pub async fn build_timeline_stores(config: &StorageConfig) -> Result<TimelineStores> {
    match config {
        StorageConfig::Sqlite(sqlite) => {
            let store = Arc::new(sqlite::SqliteStore::open(&sqlite.path).await?);
            Ok(TimelineStores {
                reader: store.clone(),
                writer: store,
            })
        }
        StorageConfig::Mysql(mysql) => {
            let store = Arc::new(MysqlStore::connect(mysql).await?);
            let reader: Arc<dyn TimelineReadStore> = store.clone();
            let writer: Arc<dyn TimelineWriteStore> = store;
            Ok(TimelineStores { reader, writer })
        }
        StorageConfig::Postgres(postgres) => {
            let _ = &postgres.url;
            bail!("postgres timeline store is not implemented yet")
        }
    }
}
