use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::PromptRunDigestJob;

use super::common::{format_mysql_datetime, parse_mysql_datetime_from_east8, parse_optional_uuid};

/// `prompt_run_digest_jobs` 表的入库模型。
#[derive(Debug, Serialize)]
pub(crate) struct PromptRunDigestJobInsertModel {
    id: String,
    prompt_run_id: String,
    project: Option<String>,
    prompt_memory_id: Option<String>,
    status: String,
    attempt_count: u32,
    max_attempts: u32,
    next_retry_at: String,
    locked_at: Option<String>,
    locked_by: Option<String>,
    last_error: Option<String>,
    generated_by: String,
    metadata: String,
    created_at: String,
}

impl PromptRunDigestJobInsertModel {
    pub(crate) fn from_domain(job: &PromptRunDigestJob) -> Result<Self> {
        Ok(Self {
            id: job.id.to_string(),
            prompt_run_id: job.prompt_run_id.to_string(),
            project: job.project.clone(),
            prompt_memory_id: job.prompt_memory_id.map(|value| value.to_string()),
            status: job.status.clone(),
            attempt_count: job.attempt_count,
            max_attempts: job.max_attempts,
            next_retry_at: format_mysql_datetime(job.next_retry_at),
            locked_at: job.locked_at.map(format_mysql_datetime),
            locked_by: job.locked_by.clone(),
            last_error: job.last_error.clone(),
            generated_by: job.generated_by.clone(),
            metadata: serde_json::to_string(&job.metadata)?,
            created_at: format_mysql_datetime(job.created_at),
        })
    }
}

/// 认领待处理 digest job 的参数。
#[derive(Debug, Serialize)]
pub(crate) struct PromptRunDigestJobClaimModel {
    pub limit: u64,
    pub now: String,
    pub stale_before: String,
    pub locked_by: String,
}

impl PromptRunDigestJobClaimModel {
    pub(crate) fn new(
        limit: u64,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
        locked_by: impl Into<String>,
    ) -> Self {
        Self {
            limit,
            now: format_mysql_datetime(now),
            stale_before: format_mysql_datetime(stale_before),
            locked_by: locked_by.into(),
        }
    }
}

/// 标记单个 digest job 进入 running 的参数。
#[derive(Debug, Serialize)]
pub(crate) struct PromptRunDigestJobStartModel {
    pub id: String,
    pub now: String,
    pub locked_by: String,
}

impl PromptRunDigestJobStartModel {
    pub(crate) fn new(id: Uuid, now: DateTime<Utc>, locked_by: impl Into<String>) -> Self {
        Self {
            id: id.to_string(),
            now: format_mysql_datetime(now),
            locked_by: locked_by.into(),
        }
    }
}

/// 标记 digest job 成功的参数。
#[derive(Debug, Serialize)]
pub(crate) struct PromptRunDigestJobCompleteModel {
    pub id: String,
}

impl PromptRunDigestJobCompleteModel {
    pub(crate) fn new(id: Uuid) -> Self {
        Self { id: id.to_string() }
    }
}

/// 标记 digest job 失败并安排下次重试的参数。
#[derive(Debug, Serialize)]
pub(crate) struct PromptRunDigestJobFailModel {
    pub id: String,
    pub last_error: String,
    pub next_retry_at: String,
}

impl PromptRunDigestJobFailModel {
    pub(crate) fn new(id: Uuid, last_error: String, next_retry_at: DateTime<Utc>) -> Self {
        Self {
            id: id.to_string(),
            last_error,
            next_retry_at: format_mysql_datetime(next_retry_at),
        }
    }
}

/// 扫描缺 tag prompt_run 的参数。
#[derive(Debug, Serialize)]
pub(crate) struct PromptRunDigestMissingTagScanModel {
    pub cutoff_created_at: String,
    pub limit: u64,
}

impl PromptRunDigestMissingTagScanModel {
    pub(crate) fn new(cutoff_created_at: DateTime<Utc>, limit: u64) -> Self {
        Self {
            cutoff_created_at: format_mysql_datetime(cutoff_created_at),
            limit,
        }
    }
}

/// `prompt_run_digest_jobs` 表的回读模型。
#[derive(Debug, Deserialize)]
pub(crate) struct PromptRunDigestJobRowModel {
    id: String,
    prompt_run_id: String,
    project: Option<String>,
    prompt_memory_id: Option<String>,
    status: String,
    attempt_count: u32,
    max_attempts: u32,
    next_retry_at: String,
    locked_at: Option<String>,
    locked_by: Option<String>,
    last_error: Option<String>,
    generated_by: String,
    metadata: String,
    created_at: String,
}

impl PromptRunDigestJobRowModel {
    pub(crate) fn into_domain(self) -> Result<PromptRunDigestJob> {
        Ok(PromptRunDigestJob {
            id: Uuid::parse_str(&self.id).with_context(|| {
                format!("failed to parse prompt run digest job id: {}", self.id)
            })?,
            prompt_run_id: Uuid::parse_str(&self.prompt_run_id).with_context(|| {
                format!(
                    "failed to parse prompt run id on digest job: {}",
                    self.prompt_run_id
                )
            })?,
            project: self.project,
            prompt_memory_id: parse_optional_uuid(
                self.prompt_memory_id.as_deref(),
                "prompt memory id on digest job",
            )?,
            status: self.status,
            attempt_count: self.attempt_count,
            max_attempts: self.max_attempts,
            next_retry_at: parse_mysql_datetime_from_east8(&self.next_retry_at)?,
            locked_at: self
                .locked_at
                .as_deref()
                .map(parse_mysql_datetime_from_east8)
                .transpose()?,
            locked_by: self.locked_by,
            last_error: self.last_error,
            generated_by: self.generated_by,
            metadata: serde_json::from_str(&self.metadata).with_context(|| {
                format!(
                    "failed to parse prompt run digest job metadata: {}",
                    self.metadata
                )
            })?,
            created_at: parse_mysql_datetime_from_east8(&self.created_at)?,
        })
    }
}
