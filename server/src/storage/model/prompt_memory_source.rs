use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::PromptMemorySource;

use super::common::{format_mysql_datetime, parse_mysql_datetime_from_east8};

/// `prompt_memory_sources` 表的入库模型。
#[derive(Debug, Serialize)]
pub(crate) struct PromptMemorySourceUpsertModel {
    id: String,
    prompt_memory_id: String,
    prompt_run_id: String,
    project: Option<String>,
    relation_role: String,
    created_at: String,
}

impl PromptMemorySourceUpsertModel {
    pub(crate) fn from_domain(source: &PromptMemorySource) -> Self {
        Self {
            id: source.id.to_string(),
            prompt_memory_id: source.prompt_memory_id.to_string(),
            prompt_run_id: source.prompt_run_id.to_string(),
            project: source.project.clone(),
            relation_role: source.relation_role.clone(),
            created_at: format_mysql_datetime(source.created_at),
        }
    }
}

/// `prompt_memory_sources` 表的回读模型。
#[derive(Debug, Deserialize)]
pub(crate) struct PromptMemorySourceRowModel {
    id: String,
    prompt_memory_id: String,
    prompt_run_id: String,
    project: Option<String>,
    relation_role: String,
    created_at: String,
}

impl PromptMemorySourceRowModel {
    pub(crate) fn into_domain(self) -> Result<PromptMemorySource> {
        Ok(PromptMemorySource {
            id: Uuid::parse_str(&self.id)
                .with_context(|| format!("failed to parse prompt memory source id: {}", self.id))?,
            prompt_memory_id: Uuid::parse_str(&self.prompt_memory_id).with_context(|| {
                format!(
                    "failed to parse prompt_memory_id on source: {}",
                    self.prompt_memory_id
                )
            })?,
            prompt_run_id: Uuid::parse_str(&self.prompt_run_id).with_context(|| {
                format!(
                    "failed to parse prompt_run_id on source: {}",
                    self.prompt_run_id
                )
            })?,
            project: self.project,
            relation_role: self.relation_role,
            created_at: parse_mysql_datetime_from_east8(&self.created_at)?,
        })
    }
}
