use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::PromptMemoryExtractJob;

use super::common::{format_mysql_datetime, parse_mysql_datetime_from_east8, parse_optional_uuid};

#[derive(Debug, Deserialize)]
pub(crate) struct PromptMemoryExtractPoolFingerprintRowModel {
    pub pool_fingerprint: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct PromptMemoryExtractJobInsertModel {
    id: String,
    project: String,
    pool_fingerprint: String,
    pool_run_ids: String,
    selected_run_ids: Option<String>,
    pool_start_created_at: String,
    pool_end_created_at: String,
    status: String,
    attempt_count: u32,
    max_attempts: u32,
    next_retry_at: String,
    locked_at: Option<String>,
    locked_by: Option<String>,
    skip_reason: Option<String>,
    last_error: Option<String>,
    result_prompt_memory_id: Option<String>,
    result_type: Option<String>,
    metadata: String,
    created_at: String,
}

impl PromptMemoryExtractJobInsertModel {
    pub(crate) fn from_domain(job: &PromptMemoryExtractJob) -> Result<Self> {
        let pool_run_ids = job
            .pool_run_ids
            .iter()
            .map(Uuid::to_string)
            .collect::<Vec<_>>();
        Ok(Self {
            id: job.id.to_string(),
            project: job.project.clone(),
            pool_fingerprint: job.pool_fingerprint.clone(),
            pool_run_ids: serde_json::to_string(&pool_run_ids)?,
            selected_run_ids: job
                .selected_run_ids
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
            pool_start_created_at: format_mysql_datetime(job.pool_start_created_at),
            pool_end_created_at: format_mysql_datetime(job.pool_end_created_at),
            status: job.status.clone(),
            attempt_count: job.attempt_count,
            max_attempts: job.max_attempts,
            next_retry_at: format_mysql_datetime(job.next_retry_at),
            locked_at: job.locked_at.map(format_mysql_datetime),
            locked_by: job.locked_by.clone(),
            skip_reason: job.skip_reason.clone(),
            last_error: job.last_error.clone(),
            result_prompt_memory_id: job.result_prompt_memory_id.map(|value| value.to_string()),
            result_type: job.result_type.clone(),
            metadata: serde_json::to_string(&job.metadata)?,
            created_at: format_mysql_datetime(job.created_at),
        })
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct PromptMemoryExtractJobClaimModel {
    pub pool_fingerprint: String,
    pub now: String,
    pub stale_before: String,
    pub locked_by: String,
}

impl PromptMemoryExtractJobClaimModel {
    pub(crate) fn new(
        pool_fingerprint: impl Into<String>,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
        locked_by: impl Into<String>,
    ) -> Self {
        Self {
            pool_fingerprint: pool_fingerprint.into(),
            now: format_mysql_datetime(now),
            stale_before: format_mysql_datetime(stale_before),
            locked_by: locked_by.into(),
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct PromptMemoryExtractJobCompleteModel {
    pub id: String,
    pub result_type: String,
    pub result_prompt_memory_id: Option<String>,
    pub selected_run_ids: String,
}

impl PromptMemoryExtractJobCompleteModel {
    pub(crate) fn new(
        id: Uuid,
        result_type: impl Into<String>,
        result_prompt_memory_id: Option<Uuid>,
        selected_run_ids: &[Uuid],
    ) -> Result<Self> {
        Ok(Self {
            id: id.to_string(),
            result_type: result_type.into(),
            result_prompt_memory_id: result_prompt_memory_id.map(|value| value.to_string()),
            selected_run_ids: serde_json::to_string(selected_run_ids)?,
        })
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct PromptMemoryExtractJobSkipModel {
    pub id: String,
    pub result_type: String,
    pub skip_reason: String,
    pub next_retry_at: String,
}

impl PromptMemoryExtractJobSkipModel {
    pub(crate) fn new(
        id: Uuid,
        result_type: &str,
        skip_reason: impl Into<String>,
        next_retry_at: DateTime<Utc>,
    ) -> Self {
        Self {
            id: id.to_string(),
            result_type: result_type.to_string(),
            skip_reason: skip_reason.into(),
            next_retry_at: format_mysql_datetime(next_retry_at),
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct PromptMemoryExtractJobFailModel {
    pub id: String,
    pub last_error: String,
    pub next_retry_at: String,
}

impl PromptMemoryExtractJobFailModel {
    pub(crate) fn new(
        id: Uuid,
        last_error: impl Into<String>,
        next_retry_at: DateTime<Utc>,
    ) -> Self {
        Self {
            id: id.to_string(),
            last_error: last_error.into(),
            next_retry_at: format_mysql_datetime(next_retry_at),
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct PromptMemoryExtractJobRowModel {
    id: String,
    project: String,
    pool_fingerprint: String,
    pool_run_ids: String,
    selected_run_ids: Option<String>,
    pool_start_created_at: String,
    pool_end_created_at: String,
    status: String,
    attempt_count: u32,
    max_attempts: u32,
    next_retry_at: String,
    locked_at: Option<String>,
    locked_by: Option<String>,
    skip_reason: Option<String>,
    last_error: Option<String>,
    result_prompt_memory_id: Option<String>,
    result_type: Option<String>,
    metadata: String,
    created_at: String,
}

impl PromptMemoryExtractJobRowModel {
    pub(crate) fn into_domain(self) -> Result<PromptMemoryExtractJob> {
        let pool_run_id_strings: Vec<String> = serde_json::from_str(&self.pool_run_ids)
            .with_context(|| {
                format!(
                    "failed to parse prompt memory extract pool_run_ids: {}",
                    self.pool_run_ids
                )
            })?;
        let pool_run_ids = pool_run_id_strings
            .into_iter()
            .map(|value| {
                Uuid::parse_str(&value).with_context(|| {
                    format!("failed to parse prompt memory extract pool run id: {value}")
                })
            })
            .collect::<Result<Vec<_>>>()?;

        Ok(PromptMemoryExtractJob {
            id: Uuid::parse_str(&self.id).with_context(|| {
                format!("failed to parse prompt memory extract job id: {}", self.id)
            })?,
            project: self.project,
            pool_fingerprint: self.pool_fingerprint,
            pool_run_ids,
            selected_run_ids: self
                .selected_run_ids
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(serde_json::from_str)
                .transpose()
                .context("failed to parse prompt memory extract selected_run_ids")?,
            pool_start_created_at: parse_mysql_datetime_from_east8(&self.pool_start_created_at)?,
            pool_end_created_at: parse_mysql_datetime_from_east8(&self.pool_end_created_at)?,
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
            skip_reason: self.skip_reason,
            last_error: self.last_error,
            result_prompt_memory_id: parse_optional_uuid(
                self.result_prompt_memory_id.as_deref(),
                "prompt memory extract job result_prompt_memory_id",
            )?,
            result_type: self.result_type,
            metadata: serde_json::from_str(&self.metadata).with_context(|| {
                format!(
                    "failed to parse prompt memory extract job metadata: {}",
                    self.metadata
                )
            })?,
            created_at: parse_mysql_datetime_from_east8(&self.created_at)?,
        })
    }
}
