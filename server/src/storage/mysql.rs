mod console;
mod governance;
mod schema;
mod topic_refine;
use crate::domain::governance::{CurateMemory, MergeTopics, TopicMergeResult};
use std::{collections::HashSet, future::Future, time::Duration};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rbatis::{
    executor::{Executor, RBatisConnExecutor},
    rbdc::db::ConnectOptions,
    DefaultPool, RBatis,
};
use rbdc_mysql::{options::MySqlConnectOptions, MysqlDriver};
use rbs::Value;
use schema::SchemaBootstrap;
use serde::Deserialize;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::{
    config::MysqlConfig,
    domain::{
        MemoryTopic, PromptMemory, PromptMemoryExtractJob, PromptMemorySource, PromptRun,
        PromptRunDigestJob, PromptRunTag,
    },
    logging::storage as storage_log,
};

use super::mapper::{
    MemoryTopicMapper, PromptMemoryExtractClusterFreezeMapper, PromptMemoryExtractJobMapper,
    PromptMemoryMapper, PromptMemorySourceMapper, PromptRunDigestJobMapper, PromptRunMapper,
    PromptRunTagMapper,
};
use super::model::{
    MemoryTopicUpsertModel, PromptMemoryActiveProjectScanModel, PromptMemoryExtractJobClaimModel,
    PromptMemoryExtractJobCompleteModel, PromptMemoryExtractJobFailModel,
    PromptMemoryExtractJobInsertModel, PromptMemoryExtractJobSkipModel, PromptMemoryInsertModel,
    PromptMemoryLifecycleUpdateModel, PromptMemorySourceUpsertModel, PromptRunDigestJobClaimModel,
    PromptRunDigestJobCompleteModel, PromptRunDigestJobFailModel, PromptRunDigestJobInsertModel,
    PromptRunDigestJobStartModel, PromptRunDigestMissingTagScanModel, PromptRunDigestUpdateModel,
    PromptRunInsertModel, PromptRunMemoryBindingModel, PromptRunMemoryExtractedModel,
    PromptRunTagInsertModel, PromptRunTagMemoryBindingModel, PromptRunUnboundPoolModel,
    PromptRunUnboundProjectScanModel,
};
use super::{
    query::{MemoryTopicReadQuery, PromptMemoryReadQuery, PromptRunReadQuery, TimelineReadQuery},
    PromptRunInsertOutcome, PromptRunPoolRef, TimelineReadResult, TimelineReadStore,
    TimelineReadStoreExt, TimelineWriteStore,
};

/// MySQL 时间线存储实现。
///
/// 基于 rbatis 封装建表、写入和查询逻辑，当前是项目里唯一落地的时间线存储后端。
#[derive(Clone)]
pub struct MysqlStore {
    rb: RBatis,
    options: MySqlConnectOptions,
}

const MYSQL_MAX_OPEN_CONNS: u64 = 8;
const MYSQL_MAX_IDLE_CONNS: u64 = 4;
// Retire old sessions on checkout before reusing connections past wait_timeout=300s.
const MYSQL_CONN_MAX_LIFETIME: Duration = Duration::from_secs(180);
const MYSQL_POOL_TIMEOUT: Duration = Duration::from_secs(15);

impl MysqlStore {
    /// 初始化驱动和连接池；实际连接在首次获取时建立。
    pub async fn connect(config: &MysqlConfig) -> Result<Self> {
        let rb = RBatis::new();
        let options = config
            .url
            .parse::<MySqlConnectOptions>()
            .context("invalid MySQL connection options")?
            .charset("utf8mb4")
            .collation("utf8mb4_unicode_ci");
        rb.init_option::<_, _, DefaultPool>(MysqlDriver {}, options.clone())
            .context("failed to initialize MySQL pool")?;
        let store = Self { rb, options };
        // Configure before exposing the store: fast_pool only timestamps new
        // connections when a lifetime policy is already enabled.
        store.configure_pool().await?;
        storage_log::mysql_connected();
        Ok(store)
    }

    async fn configure_pool(&self) -> Result<()> {
        let pool = self.rb.get_pool()?;
        pool.set_max_open_conns(MYSQL_MAX_OPEN_CONNS).await;
        pool.set_max_idle_conns(MYSQL_MAX_IDLE_CONNS).await;
        pool.set_conn_max_lifetime(Some(MYSQL_CONN_MAX_LIFETIME))
            .await;
        pool.set_timeout(Some(MYSQL_POOL_TIMEOUT)).await;
        // rbdc-mysql 4.9.2 exposes no TCP connect/read/write timeout options.
        // Pool acquisition is bounded here; worker deadlines also bound SQL I/O.
        info!(
            max_open = MYSQL_MAX_OPEN_CONNS,
            max_idle = MYSQL_MAX_IDLE_CONNS,
            conn_max_lifetime_seconds = MYSQL_CONN_MAX_LIFETIME.as_secs(),
            pool_timeout_seconds = MYSQL_POOL_TIMEOUT.as_secs(),
            "MySQL connection pool configured"
        );
        Ok(())
    }
}

async fn insert_prompt_run(
    executor: &dyn Executor,
    prompt_run: &PromptRun,
) -> Result<PromptRunInsertOutcome> {
    let args = PromptRunInsertModel::from_domain(prompt_run)?;
    let duplicate_error = match PromptRunMapper::insert(executor, &args).await {
        Ok(result) => {
            anyhow::ensure!(
                result.rows_affected == 1,
                "expected one inserted row for prompt run {}, got {}",
                prompt_run.id,
                result.rows_affected
            );
            storage_log::prompt_run_inserted(prompt_run.id);
            return Ok(PromptRunInsertOutcome::Inserted);
        }
        Err(error) if is_mysql_duplicate_key_error(&error) => error,
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to insert prompt run {}", prompt_run.id));
        }
    };

    let query = PromptRunReadQuery::by_id(prompt_run.id.to_string());
    let existing = PromptRunMapper::query(executor, &query)
        .await
        .with_context(|| format!("failed to query existing prompt run {}", prompt_run.id))?
        .into_iter()
        .next()
        .map(|row| row.into_domain())
        .transpose()?;
    match existing {
        Some(existing) => Ok(PromptRunInsertOutcome::AlreadyExists(Box::new(existing))),
        None => Err(duplicate_error).with_context(|| {
            format!(
                "duplicate key for prompt run {} but no existing row with that id was found",
                prompt_run.id
            )
        }),
    }
}

fn is_mysql_duplicate_key_error(error: &rbatis::Error) -> bool {
    // rbdc-mysql 4.9.2 converts MySqlDatabaseError into a string, retaining
    // only the leading numeric code and optional SQLSTATE. Do not match
    // message substrings: other errors may mention duplicate values too.
    let message = error.to_string();
    message.starts_with("1062 (23000): ") || message.starts_with("1062: ")
}

async fn retry_idempotent_write<T, F>(mut write: impl FnMut() -> F) -> Result<T, rbatis::Error>
where
    F: Future<Output = Result<T, rbatis::Error>>,
{
    match write().await {
        Err(error) if is_transient_connection_error(&error) => {
            warn!(%error, "retrying MySQL write after a transient connection error");
            tokio::time::sleep(Duration::from_millis(250)).await;
            write().await
        }
        result => result,
    }
}

fn is_transient_connection_error(error: &rbatis::Error) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    [
        "get_timeout",
        "connection reset",
        "connection abort",
        "connection closed",
        "broken pipe",
        "lost connection",
        "server has gone away",
        "disconnected by the server because of inactivity",
        "unexpected eof",
    ]
    .iter()
    .any(|fragment| message.contains(fragment))
}

impl MysqlStore {
    async fn bootstrap_schema(db: &dyn Executor) -> Result<()> {
        let mut schema = SchemaBootstrap::new(db);
        let existing = schema.existing_tables().await?;
        if !existing.contains("memory_topics") {
            MemoryTopicMapper::bootstrap(db)
                .await
                .context("failed to bootstrap memory_topics table")?;
        }
        schema
            .ensure_primary_key_exists(
                "memory_topics",
                "ALTER TABLE memory_topics ADD PRIMARY KEY (id)",
            )
            .await
            .context("failed to ensure memory_topics primary key")?;
        schema.ensure_index_exists(
            "memory_topics",
            "uk_memory_topics_project_key",
            "ALTER TABLE memory_topics ADD UNIQUE INDEX uk_memory_topics_project_key (project, topic_key)",
        )
        .await
        .context("failed to ensure memory_topics unique index")?;
        schema.ensure_index_exists(
            "memory_topics",
            "idx_memory_topics_project_updated",
            "ALTER TABLE memory_topics ADD INDEX idx_memory_topics_project_updated (project, updated_at)",
        )
        .await
        .context("failed to ensure memory_topics project updated index")?;
        if !existing.contains("prompt_memories") {
            PromptMemoryMapper::bootstrap(db)
                .await
                .context("failed to bootstrap prompt_memories table")?;
        }
        schema
            .ensure_primary_key_exists(
                "prompt_memories",
                "ALTER TABLE prompt_memories ADD PRIMARY KEY (id)",
            )
            .await
            .context("failed to ensure prompt_memories primary key")?;
        schema.ensure_column_exists(
            "prompt_memories",
            "topic_id",
            "ALTER TABLE prompt_memories ADD COLUMN topic_id VARCHAR(36) CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci NULL COMMENT '归属话题主键（memory_topics.id）' AFTER id",
        )
        .await
        .context("failed to ensure prompt_memories.topic_id column")?;
        schema.ensure_column_exists(
            "prompt_memories", "revision_no",
            "ALTER TABLE prompt_memories ADD COLUMN revision_no INT UNSIGNED NOT NULL DEFAULT 1",
        ).await?;
        schema.ensure_column_exists(
            "prompt_memories", "updated_at",
            "ALTER TABLE prompt_memories ADD COLUMN updated_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6) ON UPDATE CURRENT_TIMESTAMP(6)",
        ).await?;
        schema.ensure_column_exists(
            "prompt_memories",
            "environment",
            "ALTER TABLE prompt_memories ADD COLUMN environment VARCHAR(64) CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci NULL COMMENT '适用环境：local/staging/production/ci/general/unknown' AFTER topic_id",
        )
        .await
        .context("failed to ensure prompt_memories.environment column")?;
        schema.ensure_column_exists(
            "prompt_memories",
            "fact_time",
            "ALTER TABLE prompt_memories ADD COLUMN fact_time DATETIME(6) NULL COMMENT '事实发生时间' AFTER environment",
        )
        .await
        .context("failed to ensure prompt_memories.fact_time column")?;
        schema.ensure_column_exists(
            "prompt_memories",
            "verification_status",
            "ALTER TABLE prompt_memories ADD COLUMN verification_status VARCHAR(32) CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci NOT NULL DEFAULT 'unknown' COMMENT '验证状态' AFTER fact_time",
        )
        .await
        .context("failed to ensure prompt_memories.verification_status column")?;
        schema.ensure_column_exists(
            "prompt_memories",
            "remark",
            "ALTER TABLE prompt_memories ADD COLUMN remark TEXT CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci NULL COMMENT '备注' AFTER rationale",
        )
        .await
        .context("failed to ensure prompt_memories.remark column")?;
        schema.ensure_column_exists(
            "prompt_memories",
            "status",
            "ALTER TABLE prompt_memories ADD COLUMN status VARCHAR(32) CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci NOT NULL DEFAULT 'active' COMMENT '生命周期状态：active/deprecated/superseded/rejected' AFTER remark",
        )
        .await
        .context("failed to ensure prompt_memories.status column")?;
        schema.ensure_column_exists(
            "prompt_memories",
            "invalid_at",
            "ALTER TABLE prompt_memories ADD COLUMN invalid_at DATETIME(6) NULL COMMENT '失效时间；为空表示当前仍有效' AFTER status",
        )
        .await
        .context("failed to ensure prompt_memories.invalid_at column")?;
        schema.ensure_column_exists(
            "prompt_memories",
            "superseded_by",
            "ALTER TABLE prompt_memories ADD COLUMN superseded_by VARCHAR(36) CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci NULL COMMENT '替代它的新提示记忆主键' AFTER invalid_at",
        )
        .await
        .context("failed to ensure prompt_memories.superseded_by column")?;
        schema.ensure_index_exists(
            "prompt_memories",
            "idx_prompt_memories_project_status_updated_at",
            "ALTER TABLE prompt_memories ADD INDEX idx_prompt_memories_project_status_updated_at (project, status, updated_at)",
        )
        .await
        .context("failed to ensure prompt_memories project status index")?;
        schema.ensure_index_exists(
            "prompt_memories",
            "idx_prompt_memories_project_topic_updated",
            "ALTER TABLE prompt_memories ADD INDEX idx_prompt_memories_project_topic_updated (project, topic_id, updated_at)",
        )
        .await
        .context("failed to ensure prompt_memories project topic index")?;
        if !existing.contains("prompt_memory_sources") {
            PromptMemorySourceMapper::bootstrap(db)
                .await
                .context("failed to bootstrap prompt_memory_sources table")?;
        }
        schema
            .ensure_primary_key_exists(
                "prompt_memory_sources",
                "ALTER TABLE prompt_memory_sources ADD PRIMARY KEY (id)",
            )
            .await
            .context("failed to ensure prompt_memory_sources primary key")?;
        schema.ensure_index_exists(
            "prompt_memory_sources",
            "uk_prompt_memory_sources_memory_run",
            "ALTER TABLE prompt_memory_sources ADD UNIQUE INDEX uk_prompt_memory_sources_memory_run (prompt_memory_id, prompt_run_id)",
        )
        .await
        .context("failed to ensure prompt_memory_sources unique index")?;
        schema.ensure_index_exists(
            "prompt_memory_sources",
            "idx_prompt_memory_sources_run",
            "ALTER TABLE prompt_memory_sources ADD INDEX idx_prompt_memory_sources_run (prompt_run_id)",
        )
        .await
        .context("failed to ensure prompt_memory_sources run index")?;
        schema.ensure_index_exists(
            "prompt_memory_sources",
            "idx_prompt_memory_sources_project_memory",
            "ALTER TABLE prompt_memory_sources ADD INDEX idx_prompt_memory_sources_project_memory (project, prompt_memory_id)",
        )
        .await
        .context("failed to ensure prompt_memory_sources project memory index")?;
        if !existing.contains("prompt_runs") {
            PromptRunMapper::bootstrap(db)
                .await
                .context("failed to bootstrap prompt_runs table")?;
        }
        schema
            .ensure_primary_key_exists(
                "prompt_runs",
                "ALTER TABLE prompt_runs ADD PRIMARY KEY (id)",
            )
            .await
            .context("failed to ensure prompt_runs primary key")?;
        schema.ensure_column_exists(
            "prompt_runs",
            "prompt_memory_id",
            "ALTER TABLE prompt_runs ADD COLUMN prompt_memory_id VARCHAR(36) CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci NULL COMMENT '关联的提示记忆主键' AFTER id",
        )
        .await
        .context("failed to ensure prompt_runs.prompt_memory_id column")?;
        schema.ensure_column_exists(
            "prompt_runs",
            "duration_seconds",
            "ALTER TABLE prompt_runs ADD COLUMN duration_seconds DECIMAL(12,3) NULL COMMENT '本轮请求开始到最终响应完成的总耗时，单位秒，精确到毫秒，包含工具执行和等待' AFTER outcome",
        )
        .await
        .context("failed to ensure prompt_runs.duration_seconds column")?;
        schema.ensure_column_exists(
            "prompt_runs",
            "memory_extracted_at",
            "ALTER TABLE prompt_runs ADD COLUMN memory_extracted_at DATETIME(6) NULL COMMENT '首次绑定知识点证据的时间' AFTER metadata",
        )
        .await
        .context("failed to ensure prompt_runs.memory_extracted_at column")?;
        schema.ensure_index_exists(
            "prompt_runs",
            "idx_prompt_runs_project_extracted_created_at",
            "ALTER TABLE prompt_runs ADD INDEX idx_prompt_runs_project_extracted_created_at (project, memory_extracted_at, created_at)",
        )
        .await
        .context("failed to ensure prompt_runs project extracted index")?;
        schema.ensure_index_exists(
            "prompt_runs",
            "idx_prompt_runs_prompt_memory_created_at",
            "ALTER TABLE prompt_runs ADD INDEX idx_prompt_runs_prompt_memory_created_at (prompt_memory_id, created_at)",
        )
        .await
        .context("failed to ensure prompt_runs prompt memory index")?;
        schema.ensure_index_exists(
            "prompt_runs",
            "idx_prompt_runs_session_created_at",
            "ALTER TABLE prompt_runs ADD INDEX idx_prompt_runs_session_created_at (session_id, created_at)",
        )
        .await
        .context("failed to ensure prompt_runs session index")?;
        schema.ensure_index_exists(
            "prompt_runs",
            "idx_prompt_runs_prompt_memory_project_created_at",
            "ALTER TABLE prompt_runs ADD INDEX idx_prompt_runs_prompt_memory_project_created_at (prompt_memory_id, project, created_at)",
        )
        .await
        .context("failed to ensure prompt_runs prompt memory project index")?;
        if !existing.contains("prompt_run_tags") {
            PromptRunTagMapper::bootstrap(db)
                .await
                .context("failed to bootstrap prompt_run_tags table")?;
        }
        schema
            .ensure_primary_key_exists(
                "prompt_run_tags",
                "ALTER TABLE prompt_run_tags ADD PRIMARY KEY (id)",
            )
            .await
            .context("failed to ensure prompt_run_tags primary key")?;
        schema.ensure_index_exists(
            "prompt_run_tags",
            "idx_prompt_run_tags_run_type",
            "ALTER TABLE prompt_run_tags ADD INDEX idx_prompt_run_tags_run_type (prompt_run_id, tag_type)",
        )
        .await
        .context("failed to ensure prompt_run_tags run type index")?;
        schema.ensure_index_exists(
            "prompt_run_tags",
            "idx_prompt_run_tags_project_type_value",
            "ALTER TABLE prompt_run_tags ADD INDEX idx_prompt_run_tags_project_type_value (project, tag_type, tag_value, created_at)",
        )
        .await
        .context("failed to ensure prompt_run_tags project type value index")?;
        schema.ensure_index_exists(
            "prompt_run_tags",
            "idx_prompt_run_tags_memory_type_value",
            "ALTER TABLE prompt_run_tags ADD INDEX idx_prompt_run_tags_memory_type_value (prompt_memory_id, tag_type, tag_value, created_at)",
        )
        .await
        .context("failed to ensure prompt_run_tags memory type value index")?;
        schema.ensure_index_exists(
            "prompt_run_tags",
            "idx_prompt_run_tags_type_value_created_at",
            "ALTER TABLE prompt_run_tags ADD INDEX idx_prompt_run_tags_type_value_created_at (tag_type, tag_value, created_at)",
        )
        .await
        .context("failed to ensure prompt_run_tags type value index")?;
        if !existing.contains("prompt_memory_extract_cluster_freezes") {
            PromptMemoryExtractClusterFreezeMapper::bootstrap(db)
                .await
                .context("failed to bootstrap prompt_memory_extract_cluster_freezes table")?;
        }
        schema
            .ensure_primary_key_exists(
                "prompt_memory_extract_cluster_freezes",
                "ALTER TABLE prompt_memory_extract_cluster_freezes ADD PRIMARY KEY (id)",
            )
            .await
            .context("failed to ensure prompt_memory_extract_cluster_freezes primary key")?;
        schema.ensure_index_exists(
            "prompt_memory_extract_cluster_freezes",
            "idx_prompt_memory_extract_cluster_freezes_fingerprint",
            "ALTER TABLE prompt_memory_extract_cluster_freezes ADD INDEX idx_prompt_memory_extract_cluster_freezes_fingerprint (cluster_fingerprint)",
        )
        .await
        .context("failed to ensure prompt_memory_extract_cluster_freezes fingerprint index")?;
        schema.ensure_index_exists(
            "prompt_memory_extract_cluster_freezes",
            "idx_prompt_memory_extract_cluster_freezes_project_retry",
            "ALTER TABLE prompt_memory_extract_cluster_freezes ADD INDEX idx_prompt_memory_extract_cluster_freezes_project_retry (project, status, next_retry_at, created_at)",
        )
        .await
        .context("failed to ensure prompt_memory_extract_cluster_freezes project retry index")?;
        if !existing.contains("prompt_memory_extract_jobs") {
            PromptMemoryExtractJobMapper::bootstrap(db)
                .await
                .context("failed to bootstrap prompt_memory_extract_jobs table")?;
        }
        schema
            .ensure_primary_key_exists(
                "prompt_memory_extract_jobs",
                "ALTER TABLE prompt_memory_extract_jobs ADD PRIMARY KEY (id)",
            )
            .await
            .context("failed to ensure prompt_memory_extract_jobs primary key")?;
        schema.ensure_index_exists(
            "prompt_memory_extract_jobs",
            "idx_prompt_memory_extract_jobs_fingerprint",
            "ALTER TABLE prompt_memory_extract_jobs ADD INDEX idx_prompt_memory_extract_jobs_fingerprint (pool_fingerprint)",
        )
        .await
        .context("failed to ensure prompt_memory_extract_jobs fingerprint index")?;
        schema.ensure_index_exists(
            "prompt_memory_extract_jobs",
            "idx_prompt_memory_extract_jobs_status_retry",
            "ALTER TABLE prompt_memory_extract_jobs ADD INDEX idx_prompt_memory_extract_jobs_status_retry (status, next_retry_at, created_at)",
        )
        .await
        .context("failed to ensure prompt_memory_extract_jobs status retry index")?;
        schema.ensure_index_exists(
            "prompt_memory_extract_jobs",
            "idx_prompt_memory_extract_jobs_project_status",
            "ALTER TABLE prompt_memory_extract_jobs ADD INDEX idx_prompt_memory_extract_jobs_project_status (project, status, created_at)",
        )
        .await
        .context("failed to ensure prompt_memory_extract_jobs project status index")?;
        if !existing.contains("prompt_run_digest_jobs") {
            PromptRunDigestJobMapper::bootstrap(db)
                .await
                .context("failed to bootstrap prompt_run_digest_jobs table")?;
        }
        schema
            .ensure_primary_key_exists(
                "prompt_run_digest_jobs",
                "ALTER TABLE prompt_run_digest_jobs ADD PRIMARY KEY (id)",
            )
            .await
            .context("failed to ensure prompt_run_digest_jobs primary key")?;
        schema.ensure_index_exists(
            "prompt_run_digest_jobs",
            "idx_prompt_run_digest_jobs_status_retry",
            "ALTER TABLE prompt_run_digest_jobs ADD INDEX idx_prompt_run_digest_jobs_status_retry (status, next_retry_at, created_at)",
        )
        .await
        .context("failed to ensure prompt_run_digest_jobs status retry index")?;
        schema.ensure_index_exists(
            "prompt_run_digest_jobs",
            "idx_prompt_run_digest_jobs_prompt_run",
            "ALTER TABLE prompt_run_digest_jobs ADD INDEX idx_prompt_run_digest_jobs_prompt_run (prompt_run_id)",
        )
        .await
        .context("failed to ensure prompt_run_digest_jobs prompt run index")?;
        schema.ensure_index_exists(
            "prompt_run_digest_jobs",
            "idx_prompt_run_digest_jobs_project_status",
            "ALTER TABLE prompt_run_digest_jobs ADD INDEX idx_prompt_run_digest_jobs_project_status (project, status, next_retry_at)",
        )
        .await
        .context("failed to ensure prompt_run_digest_jobs project status index")?;
        schema.drop_legacy_foreign_keys_and_align_charsets().await?;
        storage_log::timeline_bootstrap_completed();
        Ok(())
    }
}

#[async_trait::async_trait]
impl TimelineWriteStore for MysqlStore {
    async fn curate_prompt_memory(&self, id: Uuid, patch: &CurateMemory) -> Result<PromptMemory> {
        self.curate(id, patch).await
    }
    async fn merge_topics(&self, request: &MergeTopics) -> Result<TopicMergeResult> {
        self.merge(request).await
    }

    /// 初始化八张业务表，清理 prompt_runs 的历史外键并对齐字符集。
    async fn bootstrap(&self) -> Result<()> {
        // A physical session owns any migration lock. Closing it also releases
        // the lock on error or cancellation, without returning it to the pool.
        let connection = self
            .options
            .connect()
            .await
            .context("failed to open MySQL bootstrap session")?;
        let db = RBatisConnExecutor::new(
            self.rb.task_id_generator.generate(),
            connection,
            self.rb.clone(),
        );
        Self::bootstrap_schema(&db).await
    }

    /// 幂等写入或刷新一条记忆话题。
    async fn upsert_memory_topic(&self, topic: &MemoryTopic) -> Result<()> {
        let args = MemoryTopicUpsertModel::from_domain(topic)?;
        retry_idempotent_write(|| MemoryTopicMapper::upsert(&self.rb, &args))
            .await
            .with_context(|| {
                format!(
                    "failed to upsert memory topic {} ({}/{})",
                    topic.id, topic.project, topic.topic_key
                )
            })?;
        Ok(())
    }

    /// 按项目读取活跃话题列表，供归纳与召回阶段复用。
    #[cfg(test)]
    async fn find_memory_topics_by_project(
        &self,
        project: &str,
        limit: u64,
    ) -> Result<Vec<MemoryTopic>> {
        let topics = MemoryTopicMapper::query(
            &self.rb,
            &MemoryTopicReadQuery {
                ids: Vec::new(),
                id: None,
                project: Some(project.to_string()),
                topic_key: None,
                status: Some("active".to_string()),
                limit: limit.clamp(1, 300),
            },
        )
        .await
        .with_context(|| format!("failed to find memory topics; project={project}, limit={limit}"))?
        .into_iter()
        .map(|row| row.into_domain())
        .collect::<Result<Vec<_>>>()?;
        Ok(topics)
    }

    async fn find_memory_topics_for_project(&self, project: &str) -> Result<Vec<MemoryTopic>> {
        self.fetch(MemoryTopicReadQuery::for_project_catalog(project))
            .await
    }

    async fn find_unclassified_memory_projects(&self) -> Result<Vec<String>> {
        topic_refine::projects(&self.rb).await
    }
    async fn find_unclassified_prompt_memories(
        &self,
        project: &str,
        limit: u64,
    ) -> Result<Vec<PromptMemory>> {
        PromptMemoryMapper::unclassified(&self.rb, project, limit.clamp(1, 100))
            .await?
            .into_iter()
            .map(|row| row.into_domain())
            .collect()
    }
    async fn find_memory_topic_counts(
        &self,
        project: &str,
    ) -> Result<std::collections::HashMap<Uuid, u64>> {
        topic_refine::counts(&self.rb, project).await
    }
    async fn bind_prompt_memory_topics(
        &self,
        project: &str,
        assignments: &[super::PromptMemoryTopicAssignment],
    ) -> Result<Vec<(Uuid, Uuid)>> {
        let tx = self.transaction().await?;
        let result = topic_refine::bind(&tx, project, assignments).await?;
        tx.commit().await?;
        Ok(result)
    }

    async fn get_prompt_memory(&self, id: Uuid) -> Result<Option<PromptMemory>> {
        Ok(self
            .fetch(PromptMemoryReadQuery::by_id(id.to_string()))
            .await?
            .pop())
    }

    /// 写入一条提示记忆。
    async fn insert_prompt_memory(&self, prompt_memory: &PromptMemory) -> Result<Option<Uuid>> {
        let topic_id = retry_idempotent_write(|| self.insert_with_current_topic(prompt_memory))
            .await
            .with_context(|| format!("failed to insert prompt memory {}", prompt_memory.id))?;
        storage_log::prompt_memory_inserted(prompt_memory.id);
        Ok(topic_id)
    }

    /// 更新提示记忆生命周期状态。
    async fn update_prompt_memory_in_place(
        &self,
        expected: &PromptMemory,
        candidate: Option<&crate::domain::PromptMemoryCandidate>,
        run_ids: &[Uuid],
        tag_ids: &[Uuid],
    ) -> Result<PromptMemory> {
        let tx = self.transaction().await?;
        let current = PromptMemoryMapper::lock_card(&tx, &expected.id.to_string())
            .await?
            .pop()
            .context("target memory missing")?
            .into_domain()?;
        anyhow::ensure!(
            current.revision_no == expected.revision_no && current.project == expected.project,
            "revision conflict or project changed"
        );
        // Classification never invalidates content CAS and must survive the replacement.
        let next = current.next_revision(candidate)?;
        governance::update_card(&tx, expected, &next, run_ids, tag_ids, candidate.is_some())
            .await?;
        tx.commit().await?;
        Ok(next)
    }

    async fn update_prompt_memory_lifecycle(
        &self,
        prompt_memory_id: Uuid,
        status: &str,
        invalid_at: DateTime<Utc>,
        superseded_by: Option<Uuid>,
    ) -> Result<()> {
        let args = PromptMemoryLifecycleUpdateModel::new(
            prompt_memory_id,
            status,
            invalid_at,
            superseded_by,
        );
        PromptMemoryMapper::update_lifecycle(&self.rb, &args)
            .await
            .with_context(|| {
                format!(
                    "failed to update prompt memory lifecycle {}; status={}, superseded_by={}",
                    prompt_memory_id,
                    status,
                    superseded_by
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "NULL".to_string())
                )
            })?;
        Ok(())
    }

    /// 幂等写入多对多知识点来源关联。
    async fn upsert_prompt_memory_sources(&self, sources: &[PromptMemorySource]) -> Result<usize> {
        for source in sources {
            let args = PromptMemorySourceUpsertModel::from_domain(source);
            retry_idempotent_write(|| PromptMemorySourceMapper::upsert(&self.rb, &args))
                .await
                .with_context(|| {
                    format!(
                        "failed to upsert prompt memory source {} -> {}",
                        source.prompt_memory_id, source.prompt_run_id
                    )
                })?;
        }
        Ok(sources.len())
    }

    /// 幂等写入一条提示词执行记录。
    async fn insert_prompt_run(&self, prompt_run: &PromptRun) -> Result<PromptRunInsertOutcome> {
        insert_prompt_run(&self.rb, prompt_run).await
    }

    /// 补写 prompt_run 的 LLM digest 摘要和 metadata。
    async fn update_prompt_run_digest(&self, prompt_run: &PromptRun) -> Result<()> {
        let args = PromptRunDigestUpdateModel::from_domain(prompt_run)?;
        PromptRunMapper::update_digest(&self.rb, &args)
            .await
            .with_context(|| format!("failed to update prompt run digest {}", prompt_run.id))?;
        storage_log::prompt_run_digest_updated(prompt_run.id);
        Ok(())
    }

    /// 把一组 prompt_runs 回填绑定到正式提示记忆（兼容字段，不覆盖已有值）。
    async fn bind_prompt_runs_to_prompt_memory(
        &self,
        prompt_memory_id: Uuid,
        prompt_run_ids: &[Uuid],
    ) -> Result<usize> {
        for prompt_run_id in prompt_run_ids {
            let args = PromptRunMemoryBindingModel::new(*prompt_run_id, prompt_memory_id);
            retry_idempotent_write(|| PromptRunMapper::bind_prompt_memory(&self.rb, &args))
                .await
                .with_context(|| {
                    format!(
                        "failed to bind prompt run {} to prompt memory {}",
                        prompt_run_id, prompt_memory_id
                    )
                })?;
        }
        Ok(prompt_run_ids.len())
    }

    /// 标记一组 prompt_runs 已完成记忆提取扫描。
    async fn mark_prompt_runs_memory_extracted(
        &self,
        prompt_run_ids: &[Uuid],
        extracted_at: DateTime<Utc>,
    ) -> Result<usize> {
        for ids in prompt_run_ids.chunks(200) {
            let args = PromptRunMemoryExtractedModel::new(ids, extracted_at);
            retry_idempotent_write(|| PromptRunMapper::mark_memory_extracted(&self.rb, &args))
                .await
                .context("failed to mark prompt runs memory extracted")?;
        }
        Ok(prompt_run_ids.len())
    }

    /// 幂等写入一条提示词执行记录分类标签。
    async fn upsert_prompt_run_tag(&self, tag: &PromptRunTag) -> Result<()> {
        let args = PromptRunTagInsertModel::from_domain(tag)?;
        PromptRunTagMapper::upsert(&self.rb, &args)
            .await
            .with_context(|| {
                format!(
                    "failed to upsert prompt run tag {} {}={}",
                    tag.prompt_run_id, tag.tag_type, tag.tag_value
                )
            })?;
        storage_log::prompt_run_tag_upserted(tag.id);
        Ok(())
    }

    /// 把一组 prompt_run_tags 回填绑定到正式提示记忆。
    async fn bind_prompt_run_tags_to_prompt_memory(
        &self,
        prompt_memory_id: Uuid,
        prompt_run_tag_ids: &[Uuid],
    ) -> Result<usize> {
        for prompt_run_tag_id in prompt_run_tag_ids {
            let args = PromptRunTagMemoryBindingModel::new(*prompt_run_tag_id, prompt_memory_id);
            PromptRunTagMapper::bind_prompt_memory(&self.rb, &args)
                .await
                .with_context(|| {
                    format!(
                        "failed to bind prompt run tag {} to prompt memory {}",
                        prompt_run_tag_id, prompt_memory_id
                    )
                })?;
        }
        Ok(prompt_run_tag_ids.len())
    }

    /// 幂等登记一条 prompt_memory 候选池归纳任务。
    async fn upsert_prompt_memory_extract_job(&self, job: &PromptMemoryExtractJob) -> Result<()> {
        let args = PromptMemoryExtractJobInsertModel::from_domain(job)?;
        retry_idempotent_write(|| PromptMemoryExtractJobMapper::upsert(&self.rb, &args))
            .await
            .with_context(|| {
                format!(
                    "failed to upsert prompt memory extract job {}; fingerprint={}",
                    job.id, job.pool_fingerprint
                )
            })?;
        Ok(())
    }

    /// 只读取本项目已终态窗口的指纹；后端停用的跳过任务仍可重试。
    async fn find_terminal_prompt_memory_extract_pool_fingerprints_by_project(
        &self,
        project: &str,
    ) -> Result<HashSet<String>> {
        Ok(
            PromptMemoryExtractJobMapper::find_terminal_pool_fingerprints_by_project(
                &self.rb, project,
            )
            .await
            .with_context(|| format!("failed to find terminal extract pools; project={project}"))?
            .into_iter()
            .map(|row| row.pool_fingerprint)
            .collect(),
        )
    }

    /// 认领候选池；模型跳过的窗口不可重试，backend_disabled 在 TTL 后可重试。
    async fn claim_prompt_memory_extract_job(
        &self,
        pool_fingerprint: &str,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
        locked_by: &str,
    ) -> Result<Option<PromptMemoryExtractJob>> {
        let args = PromptMemoryExtractJobClaimModel::new(
            pool_fingerprint.to_string(),
            now,
            stale_before,
            locked_by,
        );
        let claim = PromptMemoryExtractJobMapper::claim(&self.rb, &args)
            .await
            .with_context(|| {
                format!("failed to claim prompt memory extract job; fingerprint={pool_fingerprint}")
            })?;
        if claim.rows_affected == 0 {
            return Ok(None);
        }
        let job = PromptMemoryExtractJobMapper::query_claimed(&self.rb, &args)
            .await
            .with_context(|| {
                format!(
                    "failed to query claimed prompt memory extract job; fingerprint={pool_fingerprint}"
                )
            })?
            .into_iter()
            .next()
            .map(|row| row.into_domain())
            .transpose()?;
        Ok(job)
    }

    /// 标记候选池归纳任务成功。
    async fn mark_prompt_memory_extract_job_succeeded(
        &self,
        job_id: Uuid,
        result_type: &str,
        result_prompt_memory_id: Option<Uuid>,
    ) -> Result<()> {
        let args =
            PromptMemoryExtractJobCompleteModel::new(job_id, result_type, result_prompt_memory_id);
        retry_idempotent_write(|| PromptMemoryExtractJobMapper::mark_succeeded(&self.rb, &args))
            .await
            .with_context(|| {
                format!("failed to mark prompt memory extract job {job_id} succeeded")
            })?;
        Ok(())
    }

    /// 标记候选池归纳任务跳过。
    async fn mark_prompt_memory_extract_job_skipped(
        &self,
        job_id: Uuid,
        result_type: &str,
        skip_reason: &str,
        next_retry_at: DateTime<Utc>,
    ) -> Result<()> {
        let args = PromptMemoryExtractJobSkipModel::new(
            job_id,
            result_type,
            truncate_for_column(skip_reason, 4000),
            next_retry_at,
        );
        retry_idempotent_write(|| PromptMemoryExtractJobMapper::mark_skipped(&self.rb, &args))
            .await
            .with_context(|| {
                format!("failed to mark prompt memory extract job {job_id} skipped")
            })?;
        Ok(())
    }

    /// 标记候选池归纳任务失败，并安排下次重试。
    async fn mark_prompt_memory_extract_job_failed(
        &self,
        job_id: Uuid,
        error: &str,
        next_retry_at: DateTime<Utc>,
    ) -> Result<()> {
        let args = PromptMemoryExtractJobFailModel::new(
            job_id,
            truncate_for_column(error, 4000),
            next_retry_at,
        );
        retry_idempotent_write(|| PromptMemoryExtractJobMapper::mark_failed(&self.rb, &args))
            .await
            .with_context(|| format!("failed to mark prompt memory extract job {job_id} failed"))?;
        Ok(())
    }

    /// 幂等登记一条 prompt_run digest/tag 生成任务。
    async fn upsert_prompt_run_digest_job(&self, job: &PromptRunDigestJob) -> Result<()> {
        let args = PromptRunDigestJobInsertModel::from_domain(job)?;
        PromptRunDigestJobMapper::upsert(&self.rb, &args)
            .await
            .with_context(|| {
                format!(
                    "failed to upsert prompt run digest job {} for prompt run {}",
                    job.id, job.prompt_run_id
                )
            })?;
        Ok(())
    }

    /// 标记单条 digest job 进入 running，并递增尝试次数。
    async fn start_prompt_run_digest_job(
        &self,
        job_id: Uuid,
        locked_at: DateTime<Utc>,
        locked_by: &str,
    ) -> Result<()> {
        let args = PromptRunDigestJobStartModel::new(job_id, locked_at, locked_by);
        PromptRunDigestJobMapper::start(&self.rb, &args)
            .await
            .with_context(|| format!("failed to start prompt run digest job {job_id}"))?;
        Ok(())
    }

    /// 批量认领到期的 digest job。
    async fn claim_prompt_run_digest_jobs(
        &self,
        limit: u64,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
        locked_by: &str,
    ) -> Result<Vec<PromptRunDigestJob>> {
        let args = PromptRunDigestJobClaimModel::new(limit, now, stale_before, locked_by);
        PromptRunDigestJobMapper::claim_due(&self.rb, &args)
            .await
            .context("failed to claim prompt run digest jobs")?;
        let jobs = PromptRunDigestJobMapper::query_claimed(&self.rb, &args)
            .await
            .context("failed to query claimed prompt run digest jobs")?
            .into_iter()
            .map(|row| row.into_domain())
            .collect::<Result<Vec<_>>>()?;
        Ok(jobs)
    }

    /// 标记 digest job 成功完成。
    async fn mark_prompt_run_digest_job_succeeded(&self, job_id: Uuid) -> Result<()> {
        let args = PromptRunDigestJobCompleteModel::new(job_id);
        PromptRunDigestJobMapper::mark_succeeded(&self.rb, &args)
            .await
            .with_context(|| format!("failed to mark prompt run digest job {job_id} succeeded"))?;
        Ok(())
    }

    /// 标记 digest job 失败，并安排下次重试时间。
    async fn mark_prompt_run_digest_job_failed(
        &self,
        job_id: Uuid,
        error: &str,
        next_retry_at: DateTime<Utc>,
    ) -> Result<()> {
        let args = PromptRunDigestJobFailModel::new(
            job_id,
            truncate_for_column(error, 4000),
            next_retry_at,
        );
        PromptRunDigestJobMapper::mark_failed(&self.rb, &args)
            .await
            .with_context(|| format!("failed to mark prompt run digest job {job_id} failed"))?;
        Ok(())
    }

    /// 按认领窗口的 ID 一次读取正文，保持时间与 ID 的升序。
    async fn get_prompt_runs_by_ids(&self, prompt_run_ids: &[Uuid]) -> Result<Vec<PromptRun>> {
        if prompt_run_ids.is_empty() {
            return Ok(Vec::new());
        }
        self.fetch(PromptRunReadQuery::by_ids_oldest(prompt_run_ids))
            .await
    }

    /// 读取单条 prompt_run，供兜底 job 处理时恢复原始上下文。
    async fn get_prompt_run(&self, prompt_run_id: Uuid) -> Result<Option<PromptRun>> {
        let query = PromptRunReadQuery::by_id(prompt_run_id.to_string());
        let prompt_run = PromptRunMapper::query(&self.rb, &query)
            .await
            .with_context(|| format!("failed to query prompt run {prompt_run_id}"))?
            .into_iter()
            .next()
            .map(|row| row.into_domain())
            .transpose()?;
        Ok(prompt_run)
    }

    /// 扫描超过冷却时间仍没有 active tag 的 prompt_runs。
    async fn find_prompt_runs_without_active_tags(
        &self,
        cutoff_created_at: DateTime<Utc>,
        limit: u64,
    ) -> Result<Vec<PromptRun>> {
        let args = PromptRunDigestMissingTagScanModel::new(cutoff_created_at, limit);
        let cutoff_created_at_for_log = args.cutoff_created_at.clone();
        let prompt_runs =
            PromptRunDigestJobMapper::find_prompt_runs_without_active_tags(&self.rb, &args)
                .await
                .with_context(|| {
                    format!(
                "failed to find prompt runs without active tags; cutoff_created_at={}, limit={}",
                cutoff_created_at_for_log, limit
            )
                })?
                .into_iter()
                .map(|row| row.into_domain())
                .collect::<Result<Vec<_>>>()?;
        Ok(prompt_runs)
    }

    /// 找出待提取 run 数量达到归纳门槛的项目，供自动归纳 worker 按项目隔离扫描。
    async fn find_prompt_run_projects_without_prompt_memory(
        &self,
        min_selected_runs: usize,
        project_filter: Option<&str>,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<String>> {
        let args =
            PromptRunUnboundProjectScanModel::new(min_selected_runs, project_filter, limit, offset);
        let rows = PromptRunMapper::find_unbound_projects(&self.rb, &args)
            .await
            .with_context(|| {
                format!("failed to find projects with unextracted prompt runs; limit={limit}")
            })?;
        let row_count = rows.len();
        let projects = rows
            .into_iter()
            .filter_map(|row| row.into_project())
            .collect::<Vec<_>>();
        debug!(
            min_selected_runs,
            project_filter,
            limit,
            row_count,
            project_count = projects.len(),
            projects = ?projects,
            "prompt memory extract project scan completed"
        );
        Ok(projects)
    }

    /// 按项目读取最早尚未完成记忆提取的 prompt_runs，供自动归纳 worker 组成候选池。
    async fn find_oldest_prompt_runs_without_prompt_memory_by_project(
        &self,
        project: &str,
        after: Option<(DateTime<Utc>, Uuid)>,
        limit: u64,
    ) -> Result<Vec<PromptRun>> {
        let args = PromptRunUnboundPoolModel::for_project(project, after, limit);
        let prompt_runs = PromptRunMapper::find_unbound_oldest_by_project(&self.rb, &args)
            .await
            .with_context(|| {
                format!(
                    "failed to find oldest unextracted prompt runs; project={project}, limit={limit}"
                )
            })?
            .into_iter()
            .map(|row| row.into_domain())
            .collect::<Result<Vec<_>>>()?;
        Ok(prompt_runs)
    }

    async fn find_oldest_prompt_run_pool_refs_without_prompt_memory_by_project(
        &self,
        project: &str,
        after: Option<(DateTime<Utc>, Uuid)>,
        limit: u64,
    ) -> Result<Vec<PromptRunPoolRef>> {
        let args = PromptRunUnboundPoolModel::for_project(project, after, limit);
        PromptRunMapper::find_unbound_oldest_pool_refs_by_project(&self.rb, &args)
            .await
            .with_context(|| format!("failed to find oldest unextracted pool references; project={project}, limit={limit}"))?
            .into_iter()
            .map(|row| row.into_domain())
            .collect()
    }

    /// 按项目读取 active prompt_memories，供自动归纳 worker 做去重与完整卡片原地更新判断。
    async fn find_active_prompt_memories_by_project(
        &self,
        project: &str,
        limit: u64,
    ) -> Result<Vec<PromptMemory>> {
        let prompt_memories = PromptMemoryMapper::query(
            &self.rb,
            &PromptMemoryReadQuery {
                topic_key: None,
                id: None,
                topic_id: None,
                scope_key: None,
                project: Some(project.to_string()),
                status: Some("active".to_string()),
                include_inactive: false,
                limit: limit.max(1),
            },
        )
        .await
        .with_context(|| {
            format!("failed to find active prompt memories; project={project}, limit={limit}")
        })?
        .into_iter()
        .map(|row| row.into_domain())
        .collect::<Result<Vec<_>>>()?;
        Ok(prompt_memories)
    }

    /// 找出存在 active prompt_memories 的项目，供生命周期治理 worker 扫描。
    async fn find_prompt_memory_projects_with_active_memories(
        &self,
        limit: u64,
    ) -> Result<Vec<String>> {
        let args = PromptMemoryActiveProjectScanModel::new(limit);
        let rows = PromptMemoryMapper::find_active_projects(&self.rb, &args)
            .await
            .with_context(|| {
                format!("failed to find projects with active prompt memories; limit={limit}")
            })?;
        let row_count = rows.len();
        let projects = rows
            .into_iter()
            .filter_map(|row| row.into_project())
            .collect::<Vec<_>>();
        debug!(
            limit,
            row_count,
            project_count = projects.len(),
            projects = ?projects,
            "prompt memory lifecycle active project scan completed"
        );
        Ok(projects)
    }

    /// 按 run_id 精确读取 active tags，避免按项目最近窗口漏掉旧 run 的标签。
    async fn find_active_prompt_run_tags_for_runs(
        &self,
        prompt_run_ids: &[Uuid],
        limit_per_run: u64,
    ) -> Result<Vec<PromptRunTag>> {
        let mut tags = Vec::new();
        for prompt_run_id in prompt_run_ids {
            let mut run_tags = PromptRunTagMapper::query(
                &self.rb,
                &crate::storage::query::PromptRunTagReadQuery {
                    prompt_run_ids: Vec::new(),
                    id: None,
                    prompt_run_id: Some(prompt_run_id.to_string()),
                    prompt_memory_id: None,
                    project: None,
                    tag_type: None,
                    tag_value: None,
                    source: None,
                    status: Some("active".to_string()),
                    limit: limit_per_run.clamp(1, 100),
                },
            )
            .await
            .with_context(|| format!("failed to query active tags for prompt run {prompt_run_id}"))?
            .into_iter()
            .map(|row| row.into_domain())
            .collect::<Result<Vec<_>>>()?;
            tags.append(&mut run_tags);
        }
        Ok(tags)
    }
}

fn truncate_for_column(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    value.chars().take(max_chars).collect()
}

async fn read_prompt_memories(
    db: &dyn Executor,
    query: &PromptMemoryReadQuery,
) -> Result<Vec<PromptMemory>> {
    let Some(key) = query.topic_key.as_deref() else {
        return PromptMemoryMapper::query(db, query)
            .await?
            .into_iter()
            .map(|row| row.into_domain())
            .collect();
    };
    // Registered topics are filtered in SQL. Legacy metadata and scope keys use
    // the same normalizer as ingestion and are checked before counting a match.
    let page_size = query.limit.clamp(32, 100);
    let mut matches = Vec::new();
    let mut cursor: Option<(String, String)> = None;
    while (matches.len() as u64) < query.limit {
        let page = PromptMemoryMapper::topic_key_page(
            db,
            query,
            cursor.as_ref().map(|c| c.0.as_str()),
            cursor.as_ref().map(|c| c.1.as_str()),
            page_size,
        )
        .await?;
        let full = page.len() == page_size as usize;
        cursor = page.last().map(|row| row.read_cursor());
        for row in page {
            let in_catalog = row.catalog_key.is_some();
            let memory = row.into_domain()?;
            let selected = if key == crate::domain::UNCLASSIFIED_TOPIC_KEY {
                memory.topic_id.is_none()
            } else {
                in_catalog
                    || crate::domain::fallback_topic_key(
                        memory.metadata["topic_key"].as_str(),
                        &memory.scope_key,
                    ) == key
            };
            if selected {
                matches.push(memory);
                if matches.len() as u64 == query.limit {
                    return Ok(matches);
                }
            }
        }
        if !full {
            break;
        }
    }
    Ok(matches)
}

#[async_trait::async_trait]
impl TimelineReadStore for MysqlStore {
    /// 执行统一的时间线查询，并解码为对应领域对象列表。
    async fn query(&self, query: TimelineReadQuery) -> Result<TimelineReadResult> {
        match query {
            TimelineReadQuery::RecallMemories(query) => {
                let rows = PromptMemoryMapper::recall_candidates(&self.rb, &query)
                    .await?
                    .into_iter()
                    .map(|row| row.into_domain())
                    .collect::<Result<Vec<_>>>()?;
                Ok(TimelineReadResult::RecallMemories(rows))
            }
            TimelineReadQuery::ProjectStats => Ok(TimelineReadResult::ProjectStats(
                self.project_stats().await?,
            )),
            TimelineReadQuery::ProjectTree {
                project,
                include_inactive,
                q,
            } => Ok(TimelineReadResult::ProjectTree(
                self.project_tree(&project, include_inactive, &q).await?,
            )),
            TimelineReadQuery::MemoryTopics(query) => {
                let rows = MemoryTopicMapper::query(&self.rb, &query)
                    .await
                    .context("failed to query memory topics")?;
                storage_log::read_query_completed("memory_topics", rows.len());
                let topics = rows
                    .into_iter()
                    .map(|row| row.into_domain())
                    .collect::<Result<Vec<_>>>()?;
                Ok(TimelineReadResult::MemoryTopics(topics))
            }
            TimelineReadQuery::PromptMemories(query) => {
                let prompt_memories = read_prompt_memories(&self.rb, &query)
                    .await
                    .context("failed to query prompt memories")?;
                storage_log::read_query_completed("prompt_memories", prompt_memories.len());
                Ok(TimelineReadResult::PromptMemories(prompt_memories))
            }
            TimelineReadQuery::PromptMemorySources(query) => {
                let rows = PromptMemorySourceMapper::query(&self.rb, &query)
                    .await
                    .context("failed to query prompt memory sources")?;
                storage_log::read_query_completed("prompt_memory_sources", rows.len());
                let sources = rows
                    .into_iter()
                    .map(|row| row.into_domain())
                    .collect::<Result<Vec<_>>>()?;
                Ok(TimelineReadResult::PromptMemorySources(sources))
            }
            TimelineReadQuery::PromptRuns(query) => {
                let rows = PromptRunMapper::query(&self.rb, &query)
                    .await
                    .context("failed to query prompt runs")?;
                storage_log::read_query_completed("prompt_runs", rows.len());
                let prompt_runs = rows
                    .into_iter()
                    .map(|row| row.into_domain())
                    .collect::<Result<Vec<_>>>()?;
                Ok(TimelineReadResult::PromptRuns(prompt_runs))
            }
            TimelineReadQuery::PromptRunTags(query) => {
                let rows = PromptRunTagMapper::query(&self.rb, &query)
                    .await
                    .context("failed to query prompt run tags")?;
                storage_log::read_query_completed("prompt_run_tags", rows.len());
                let tags = rows
                    .into_iter()
                    .map(|row| row.into_domain())
                    .collect::<Result<Vec<_>>>()?;
                Ok(TimelineReadResult::PromptRunTags(tags))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{future::Future, pin::Pin, sync::Mutex};

    use rbatis::{executor::RBatisRef, rbdc::db::ExecResult};

    use super::*;

    type DbFuture<'a, T> =
        Pin<Box<dyn Future<Output = std::result::Result<T, rbatis::Error>> + Send + 'a>>;

    struct RecordingExecutor {
        rb: RBatis,
        insert_result: std::result::Result<u64, rbatis::Error>,
        rows: Value,
        replies: Mutex<std::collections::VecDeque<Value>>,
        statements: Mutex<Vec<(String, Vec<Value>)>>,
    }

    impl RecordingExecutor {
        fn new(
            insert_result: std::result::Result<u64, rbatis::Error>,
            existing: Option<&PromptRun>,
        ) -> Self {
            let rb = RBatis::new();
            // init is lazy; the mapper only reads the driver name. All SQL is
            // handled by this executor without acquiring a real connection.
            rb.init(MysqlDriver {}, "mysql://test:test@127.0.0.1:1/test")
                .unwrap();
            let rows = existing
                .map(|run| rbs::to_value(PromptRunInsertModel::from_domain(run).unwrap()).unwrap())
                .into_iter()
                .collect();
            Self {
                rb,
                insert_result,
                rows: Value::Array(rows),
                replies: Mutex::default(),
                statements: Mutex::new(Vec::new()),
            }
        }
    }

    impl RBatisRef for RecordingExecutor {
        fn rb_ref(&self) -> &RBatis {
            &self.rb
        }
    }

    impl Executor for RecordingExecutor {
        fn id(&self) -> i64 {
            1
        }

        fn exec(&self, sql: &str, args: Vec<Value>) -> DbFuture<'_, ExecResult> {
            self.statements
                .lock()
                .unwrap()
                .push((sql.to_string(), args));
            Box::pin(async {
                self.insert_result.clone().map(|rows_affected| ExecResult {
                    rows_affected,
                    last_insert_id: Value::Null,
                })
            })
        }

        fn query(&self, sql: &str, args: Vec<Value>) -> DbFuture<'_, Value> {
            self.statements
                .lock()
                .unwrap()
                .push((sql.to_string(), args));
            Box::pin(async {
                Ok(self
                    .replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| self.rows.clone()))
            })
        }
    }

    mod extraction_pool;
    mod governance_sql;
    mod memory_insert;
    mod schema_charset;

    #[tokio::test]
    async fn pool_limits_are_applied_before_any_connection_is_opened() {
        let config = MysqlConfig {
            url: "mysql://test:test@127.0.0.1:1/test".into(),
        };
        // Initialization is lazy. Neither this test nor configure_pool acquires
        // a connection or runs bootstrap SQL.
        let store = MysqlStore::connect(&config).await.unwrap();
        let state = store.rb.get_pool().unwrap().state().await;
        assert_eq!(state["max_open"].as_u64(), Some(8));
        assert_eq!(state["connections"].as_u64(), Some(0));

        // Keep a typed clone to inspect the actual fast_pool settings, including
        // setters that would silently do nothing if their futures weren't awaited.
        let pool = DefaultPool::new_url(MysqlDriver {}, &config.url).unwrap();
        let rb = RBatis::new();
        rb.init_pool(pool.clone()).unwrap();
        let store = MysqlStore {
            rb,
            options: config.url.parse().unwrap(),
        };
        store.configure_pool().await.unwrap();
        assert_eq!(pool.inner.get_max_open(), 8);
        assert_eq!(pool.inner.get_max_idle_conns(), 4);
        assert!(pool.inner.get_max_idle_conns() <= pool.inner.get_max_open());
        assert_eq!(pool.inner.get_timeout_wait(), Some(Duration::from_secs(15)));
        assert_eq!(
            format!("{:?}", pool.inner.manager.mode.get_mode()),
            "MaxLifetime(180s)"
        );
        assert!(MYSQL_CONN_MAX_LIFETIME < Duration::from_secs(300));
        assert_eq!(pool.inner.state().connections, 0);
    }

    #[tokio::test]
    async fn application_managed_run_memory_links_have_lookup_and_deduplication_indexes() {
        let db = RecordingExecutor::new(Ok(0), None);
        PromptRunMapper::bootstrap(&db).await.unwrap();
        PromptMemorySourceMapper::bootstrap(&db).await.unwrap();
        let statements = db.statements.lock().unwrap();
        let runs = &statements[0].0;
        let sources = &statements[1].0;
        assert!(runs.contains(
            "KEY idx_prompt_runs_prompt_memory_created_at (prompt_memory_id, created_at)"
        ));
        assert!(sources.contains(
            "UNIQUE KEY uk_prompt_memory_sources_memory_run (prompt_memory_id, prompt_run_id)"
        ));
        assert!(sources.contains("KEY idx_prompt_memory_sources_run (prompt_run_id)"));
    }

    fn prompt_run() -> PromptRun {
        PromptRun {
            id: Uuid::new_v4(),
            prompt_memory_id: None,
            source: "codex".to_string(),
            session_id: Some("session-1".to_string()),
            project: Some("test-project".to_string()),
            request_text: "original request".to_string(),
            response_text: None,
            response_summary: None,
            feedback: None,
            outcome: None,
            duration_seconds: None,
            metadata: serde_json::json!({}),
            memory_extracted_at: None,
            created_at: Utc::now(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idempotent_write_retries_once_after_connection_loss() {
        for message in [
            "pool get_timeout",
            "Connection reset by peer",
            "connection aborted",
            "2013 (HY000): Lost connection to MySQL server during query",
            "4031 (HY000): The client was disconnected by the server because of inactivity",
        ] {
            let start = tokio::time::Instant::now();
            let mut calls = 0;
            let value = retry_idempotent_write(|| {
                calls += 1;
                std::future::ready(if calls == 1 {
                    Err(rbatis::Error::from(message))
                } else {
                    Ok(17)
                })
            })
            .await
            .unwrap();
            assert_eq!((calls, value), (2, 17));
            assert_eq!(start.elapsed(), Duration::from_millis(250));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idempotent_write_propagates_sql_errors_and_exhausted_retries() {
        for (message, expected_calls) in [("get_timeout", 2), ("1062: duplicate key", 1)] {
            let mut calls = 0;
            let result = retry_idempotent_write(|| {
                calls += 1;
                std::future::ready(Err::<(), _>(rbatis::Error::from(message)))
            })
            .await;
            assert_eq!(result.unwrap_err().to_string(), message);
            assert_eq!(calls, expected_calls);
        }
    }

    #[tokio::test]
    async fn prompt_run_insert_uses_plain_insert_without_readback() {
        let executor = RecordingExecutor::new(Ok(1), None);
        let run = prompt_run();
        assert!(matches!(
            insert_prompt_run(&executor, &run).await.unwrap(),
            PromptRunInsertOutcome::Inserted
        ));
        let statements = executor.statements.lock().unwrap();
        assert_eq!(statements.len(), 1);
        let sql = statements[0]
            .0
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(sql.starts_with("INSERT INTO prompt_runs ("), "{sql}");
        assert_eq!(statements[0].1[0], Value::from(run.id.to_string()));
    }

    #[tokio::test]
    async fn extraction_mapper_filters_active_tags_pages_by_index_and_batches_cursor_marks() {
        let executor = RecordingExecutor::new(Ok(2), None);
        let now = Utc::now();
        let ids = [Uuid::new_v4(), Uuid::new_v4()];
        let projects = PromptRunUnboundProjectScanModel::new(3, None, 500, 0);
        PromptRunMapper::find_unbound_projects(&executor, &projects)
            .await
            .unwrap();
        let page = PromptRunUnboundPoolModel::for_project("test", Some((now, ids[0])), 201);
        PromptRunMapper::find_unbound_oldest_by_project(&executor, &page)
            .await
            .unwrap();
        let marks = PromptRunMemoryExtractedModel::new(&ids, now);
        PromptRunMapper::mark_memory_extracted(&executor, &marks)
            .await
            .unwrap();

        let statements = executor.statements.lock().unwrap();
        let sql = |index: usize| {
            statements[index]
                .0
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert!(sql(0).contains("t.prompt_run_id = r.id AND t.status = 'active'"));
        assert_eq!(
            statements[0].1,
            vec![Value::from(3_u64), Value::from(500_u64), Value::from(0_u64)]
        );
        assert!(sql(1).contains("t.prompt_run_id = prompt_runs.id AND t.status = 'active'"));
        assert!(!sql(1).contains("prompt_memory_extract_cluster_freezes"));
        assert!(sql(1).contains("prompt_runs.id > ?"));
        assert!(sql(1).contains("ORDER BY prompt_runs.created_at ASC, prompt_runs.id ASC LIMIT ?"));
        assert_eq!(statements[1].1.last().unwrap(), &Value::from(201_u64));
        assert!(sql(2).contains("WHERE memory_extracted_at IS NULL AND id IN"));
        assert!(sql(2).replace(' ', "").ends_with("IN(?,?)"), "{}", sql(2));
        assert_eq!(
            statements[2].1[1..],
            ids.map(|id| Value::from(id.to_string()))
        );
    }

    #[tokio::test]
    async fn extraction_skip_mapper_only_updates_the_job_and_reopens_disabled_backends() {
        let executor = RecordingExecutor::new(Ok(1), None);
        let now = Utc::now();
        let id = Uuid::new_v4();
        for result_type in ["skip", "backend_disabled"] {
            let args = PromptMemoryExtractJobSkipModel::new(id, result_type, "reason", now);
            PromptMemoryExtractJobMapper::mark_skipped(&executor, &args)
                .await
                .unwrap();
        }
        let claim = PromptMemoryExtractJobClaimModel::new("test", now, now, "worker");
        PromptMemoryExtractJobMapper::claim(&executor, &claim)
            .await
            .unwrap();
        let statements = executor.statements.lock().unwrap();
        assert_eq!(statements.len(), 3);
        for ((sql, args), kind) in statements[..2].iter().zip(["skip", "backend_disabled"]) {
            assert!(sql
                .trim_start()
                .starts_with("UPDATE prompt_memory_extract_jobs"));
            assert!(!sql.contains("prompt_runs") && !sql.contains("cluster_freezes"));
            assert!(sql.contains("result_type = ?"));
            assert_eq!(&args[..2], &[Value::from(kind), Value::from(kind)]);
        }
        let claim_sql = statements[2]
            .0
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(claim_sql.contains("status IN ('pending', 'failed') OR (status = 'skipped' AND result_type = 'backend_disabled')"));
        assert!(claim_sql.contains("AND next_retry_at <= ?"));
    }

    #[tokio::test]
    async fn prompt_run_duplicate_key_returns_existing_record() {
        let existing = prompt_run();
        let mut retry = existing.clone();
        retry.request_text = "retried payload must not replace original".to_string();
        for message in [
            "1062 (23000): Duplicate entry 'id' for key 'prompt_runs.PRIMARY'",
            "1062: Duplicate entry 'id' for key 'PRIMARY'",
        ] {
            let executor = RecordingExecutor::new(Err(message.into()), Some(&existing));
            let outcome = insert_prompt_run(&executor, &retry).await.unwrap();
            let PromptRunInsertOutcome::AlreadyExists(saved) = outcome else {
                panic!("duplicate must return the existing record");
            };
            assert_eq!(saved.id, existing.id);
            assert_eq!(saved.request_text, existing.request_text);
            let statements = executor.statements.lock().unwrap();
            assert_eq!(statements.len(), 2);
            assert!(statements[1].0.trim_start().starts_with("SELECT"));
            assert_eq!(statements[1].1[0], Value::from(existing.id.to_string()));
        }
    }

    #[tokio::test]
    async fn prompt_run_insert_propagates_non_duplicate_errors_even_if_id_exists() {
        let existing = prompt_run();
        for message in [
            "1406 (22001): Data too long for column 'source' at row 1",
            "1048 (23000): Column 'request_text' cannot be null",
            "1452 (23000): Cannot add or update a child row",
            "2006 (HY000): MySQL server has gone away",
            "1406 (22001): Invalid input mentioning 1062 (23000): Duplicate entry",
        ] {
            let executor = RecordingExecutor::new(Err(message.into()), Some(&existing));
            let error = insert_prompt_run(&executor, &existing).await.unwrap_err();
            assert!(format!("{error:#}").contains(message), "{error:#}");
            assert_eq!(executor.statements.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn prompt_run_duplicate_without_matching_id_remains_an_error() {
        let message = "1062 (23000): Duplicate entry 'value' for key 'another_unique_key'";
        let executor = RecordingExecutor::new(Err(message.into()), None);
        let error = insert_prompt_run(&executor, &prompt_run())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("no existing row with that id"));
        assert!(format!("{error:#}").contains(message));
        assert_eq!(executor.statements.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn prompt_run_zero_affected_rows_is_not_an_idempotent_success() {
        let existing = prompt_run();
        let executor = RecordingExecutor::new(Ok(0), Some(&existing));
        let error = insert_prompt_run(&executor, &existing).await.unwrap_err();
        assert!(error.to_string().contains("expected one inserted row"));
        assert_eq!(executor.statements.lock().unwrap().len(), 1);
    }
}
