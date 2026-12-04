use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::{
    normalize_environment, normalize_relation_type, normalize_verification_status, PromptMemory,
};

use super::common::{
    format_mysql_datetime, parse_mysql_datetime_from_east8,
    parse_optional_mysql_datetime_from_east8, parse_optional_uuid,
};

/// `prompt_memories` 表的入库模型。
///
/// 用于把 `PromptMemory` 展开成适合 SQL 写入的列值。
#[derive(Debug, Serialize)]
pub(crate) struct PromptMemoryInsertModel {
    id: String,
    topic_id: Option<String>,
    knowledge_series_id: Option<String>,
    version_no: u32,
    previous_version_id: Option<String>,
    relation_type: String,
    related_memory_id: Option<String>,
    environment: Option<String>,
    fact_time: Option<String>,
    verification_status: String,
    scope_key: String,
    project: Option<String>,
    title: String,
    prompt: String,
    rationale: Option<String>,
    remark: Option<String>,
    status: String,
    invalid_at: Option<String>,
    superseded_by: Option<String>,
    metadata: String,
    created_at: String,
}

impl PromptMemoryInsertModel {
    /// 从领域层提示记忆对象构造入库模型。
    pub(crate) fn from_domain(prompt_memory: &PromptMemory) -> Result<Self> {
        Ok(Self {
            id: prompt_memory.id.to_string(),
            topic_id: prompt_memory.topic_id.map(|value| value.to_string()),
            knowledge_series_id: prompt_memory
                .knowledge_series_id
                .map(|value| value.to_string()),
            version_no: prompt_memory.version_no.max(1),
            previous_version_id: prompt_memory
                .previous_version_id
                .map(|value| value.to_string()),
            relation_type: normalize_relation_type(Some(&prompt_memory.relation_type)),
            related_memory_id: prompt_memory
                .related_memory_id
                .map(|value| value.to_string()),
            environment: normalize_environment(prompt_memory.environment.as_deref()),
            fact_time: prompt_memory.fact_time.map(format_mysql_datetime),
            verification_status: normalize_verification_status(Some(
                &prompt_memory.verification_status,
            )),
            scope_key: prompt_memory.scope_key.clone(),
            project: prompt_memory.project.clone(),
            title: prompt_memory.title.clone(),
            prompt: prompt_memory.prompt.clone(),
            rationale: prompt_memory.rationale.clone(),
            remark: prompt_memory.remark.clone(),
            status: prompt_memory.status.clone(),
            invalid_at: prompt_memory.invalid_at.map(format_mysql_datetime),
            superseded_by: prompt_memory.superseded_by.map(|value| value.to_string()),
            metadata: serde_json::to_string(&prompt_memory.metadata)?,
            created_at: format_mysql_datetime(prompt_memory.created_at),
        })
    }
}

/// `prompt_memories` 生命周期字段更新模型。
///
/// 用于保守地将旧记忆标记为失效。
///
/// `superseded_by` 为空时表示旧记忆已过期，但没有明确的新记忆直接替代它。
#[derive(Debug, Serialize)]
pub(crate) struct PromptMemoryLifecycleUpdateModel {
    id: String,
    status: String,
    invalid_at: String,
    superseded_by: Option<String>,
}

impl PromptMemoryLifecycleUpdateModel {
    pub(crate) fn new(
        id: Uuid,
        status: impl Into<String>,
        invalid_at: DateTime<Utc>,
        superseded_by: Option<Uuid>,
    ) -> Self {
        Self {
            id: id.to_string(),
            status: status.into(),
            invalid_at: format_mysql_datetime(invalid_at),
            superseded_by: superseded_by.map(|value| value.to_string()),
        }
    }
}

/// active prompt_memory 项目扫描参数。
#[derive(Debug, Serialize)]
pub(crate) struct PromptMemoryActiveProjectScanModel {
    limit: u64,
}

impl PromptMemoryActiveProjectScanModel {
    pub(crate) fn new(limit: u64) -> Self {
        Self {
            limit: limit.clamp(1, 200),
        }
    }
}

/// active prompt_memory 项目扫描行模型。
#[derive(Debug, Deserialize)]
pub(crate) struct PromptMemoryProjectRowModel {
    project: Option<String>,
}

impl PromptMemoryProjectRowModel {
    pub(crate) fn into_project(self) -> Option<String> {
        self.project
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    }
}

/// `prompt_memories` 表的回读模型。
///
/// 用于承接 SQL 查询结果，并在上层恢复成领域对象。
#[derive(Debug, Deserialize)]
pub(crate) struct PromptMemoryRowModel {
    #[serde(default)]
    pub catalog_key: Option<String>,
    // Present only in the recall projection.
    #[serde(default)]
    pub latest_version_no: Option<u32>,
    id: String,
    #[serde(default)]
    topic_id: Option<String>,
    #[serde(default)]
    knowledge_series_id: Option<String>,
    #[serde(default = "default_version_no")]
    version_no: u32,
    #[serde(default)]
    previous_version_id: Option<String>,
    #[serde(default = "default_relation_type")]
    relation_type: String,
    #[serde(default)]
    related_memory_id: Option<String>,
    #[serde(default)]
    environment: Option<String>,
    #[serde(default)]
    fact_time: Option<String>,
    #[serde(default = "default_verification_status")]
    verification_status: String,
    scope_key: String,
    project: Option<String>,
    title: String,
    prompt: String,
    rationale: Option<String>,
    remark: Option<String>,
    status: String,
    invalid_at: Option<String>,
    superseded_by: Option<String>,
    metadata: String,
    created_at: String,
}

fn default_version_no() -> u32 {
    1
}

fn default_relation_type() -> String {
    "initial".to_string()
}

fn default_verification_status() -> String {
    "unknown".to_string()
}

impl PromptMemoryRowModel {
    pub(crate) fn read_cursor(&self) -> (String, String) {
        (self.created_at.clone(), self.id.clone())
    }

    /// 将查询结果恢复为领域层 `PromptMemory`。
    pub(crate) fn into_domain(self) -> Result<PromptMemory> {
        let id = Uuid::parse_str(&self.id)
            .with_context(|| format!("failed to parse prompt memory id: {}", self.id))?;
        let knowledge_series_id = parse_optional_uuid(
            self.knowledge_series_id.as_deref(),
            "prompt memory knowledge_series_id",
        )?
        .or(Some(id));
        Ok(PromptMemory {
            id,
            topic_id: parse_optional_uuid(self.topic_id.as_deref(), "prompt memory topic_id")?,
            knowledge_series_id,
            version_no: self.version_no.max(1),
            previous_version_id: parse_optional_uuid(
                self.previous_version_id.as_deref(),
                "prompt memory previous_version_id",
            )?,
            relation_type: normalize_relation_type(Some(&self.relation_type)),
            related_memory_id: parse_optional_uuid(
                self.related_memory_id.as_deref(),
                "prompt memory related_memory_id",
            )?,
            environment: normalize_environment(self.environment.as_deref()),
            fact_time: parse_optional_mysql_datetime_from_east8(
                self.fact_time.as_deref(),
                "prompt memory fact_time",
            )?,
            verification_status: normalize_verification_status(Some(&self.verification_status)),
            scope_key: self.scope_key,
            project: self.project,
            title: self.title,
            prompt: self.prompt,
            rationale: self.rationale,
            remark: self.remark,
            status: self.status,
            invalid_at: parse_optional_mysql_datetime_from_east8(
                self.invalid_at.as_deref(),
                "prompt memory invalid_at",
            )?,
            superseded_by: parse_optional_uuid(
                self.superseded_by.as_deref(),
                "prompt memory superseded_by",
            )?,
            metadata: serde_json::from_str(&self.metadata).with_context(|| {
                format!("failed to parse prompt memory metadata: {}", self.metadata)
            })?,
            created_at: parse_mysql_datetime_from_east8(&self.created_at)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row_with_invalid_at(invalid_at: Option<&str>) -> PromptMemoryRowModel {
        PromptMemoryRowModel {
            catalog_key: None,
            latest_version_no: None,
            id: "11111111-1111-4111-8111-111111111111".to_string(),
            topic_id: None,
            knowledge_series_id: None,
            version_no: 1,
            previous_version_id: None,
            relation_type: "initial".to_string(),
            related_memory_id: None,
            environment: None,
            fact_time: None,
            verification_status: "unknown".to_string(),
            scope_key: "project/shrimp-memory-rs/test".to_string(),
            project: Some("shrimp-memory-rs".to_string()),
            title: "测试记忆".to_string(),
            prompt: "用于验证 prompt memory 回读兼容性。".to_string(),
            rationale: None,
            remark: None,
            status: "active".to_string(),
            invalid_at: invalid_at.map(str::to_string),
            superseded_by: None,
            metadata: "{}".to_string(),
            created_at: "2026-04-27 16:00:00.000000".to_string(),
        }
    }

    #[test]
    fn treats_blank_invalid_at_as_none() {
        let prompt_memory = row_with_invalid_at(Some(""))
            .into_domain()
            .expect("blank invalid_at should be accepted");

        assert!(prompt_memory.invalid_at.is_none());
    }

    #[test]
    fn treats_whitespace_invalid_at_as_none() {
        let prompt_memory = row_with_invalid_at(Some("   "))
            .into_domain()
            .expect("whitespace invalid_at should be accepted");

        assert!(prompt_memory.invalid_at.is_none());
    }

    #[test]
    fn treats_blank_superseded_by_as_none() {
        let mut row = row_with_invalid_at(None);
        row.superseded_by = Some("".to_string());

        let prompt_memory = row
            .into_domain()
            .expect("blank superseded_by should be accepted");

        assert!(prompt_memory.superseded_by.is_none());
    }
}
