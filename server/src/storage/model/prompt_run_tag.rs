use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::PromptRunTag;

use super::common::{format_mysql_datetime, parse_mysql_datetime_from_east8, parse_optional_uuid};

/// `prompt_run_tags` 表的入库模型。
#[derive(Debug, Serialize)]
pub(crate) struct PromptRunTagInsertModel {
    id: String,
    prompt_run_id: String,
    prompt_memory_id: Option<String>,
    project: Option<String>,
    tag_type: String,
    tag_value: String,
    label: Option<String>,
    source: String,
    confidence: Option<f32>,
    evidence: Option<String>,
    status: String,
    metadata: String,
    created_at: String,
}

/// `prompt_run_tags` 表的提示记忆绑定更新模型。
#[derive(Debug, Serialize)]
pub(crate) struct PromptRunTagMemoryBindingModel {
    id: String,
    prompt_memory_id: String,
}

impl PromptRunTagInsertModel {
    pub(crate) fn from_domain(tag: &PromptRunTag) -> Result<Self> {
        Ok(Self {
            id: tag.id.to_string(),
            prompt_run_id: tag.prompt_run_id.to_string(),
            prompt_memory_id: tag.prompt_memory_id.map(|value| value.to_string()),
            project: tag.project.clone(),
            tag_type: tag.tag_type.clone(),
            tag_value: tag.tag_value.clone(),
            label: tag.label.clone(),
            source: tag.source.clone(),
            confidence: tag.confidence,
            evidence: tag.evidence.clone(),
            status: tag.status.clone(),
            metadata: serde_json::to_string(&tag.metadata)?,
            created_at: format_mysql_datetime(tag.created_at),
        })
    }
}

impl PromptRunTagMemoryBindingModel {
    pub(crate) fn new(prompt_run_tag_id: Uuid, prompt_memory_id: Uuid) -> Self {
        Self {
            id: prompt_run_tag_id.to_string(),
            prompt_memory_id: prompt_memory_id.to_string(),
        }
    }
}

/// `prompt_run_tags` 表的回读模型。
#[derive(Debug, Deserialize)]
pub(crate) struct PromptRunTagRowModel {
    id: String,
    prompt_run_id: String,
    prompt_memory_id: Option<String>,
    project: Option<String>,
    tag_type: String,
    tag_value: String,
    label: Option<String>,
    source: String,
    confidence: Option<String>,
    evidence: Option<String>,
    status: String,
    metadata: String,
    created_at: String,
}

impl PromptRunTagRowModel {
    pub(crate) fn into_domain(self) -> Result<PromptRunTag> {
        Ok(PromptRunTag {
            id: Uuid::parse_str(&self.id)
                .with_context(|| format!("failed to parse prompt run tag id: {}", self.id))?,
            prompt_run_id: Uuid::parse_str(&self.prompt_run_id).with_context(|| {
                format!(
                    "failed to parse prompt run id on prompt run tag: {}",
                    self.prompt_run_id
                )
            })?,
            prompt_memory_id: parse_optional_uuid(
                self.prompt_memory_id.as_deref(),
                "prompt memory id on prompt run tag",
            )?,
            project: self.project,
            tag_type: self.tag_type,
            tag_value: self.tag_value,
            label: self.label,
            source: self.source,
            confidence: self
                .confidence
                .as_deref()
                .map(str::trim)
                // MySQL's nullable CAST may be decoded as an empty string by RBDC.
                .filter(|value| !value.is_empty())
                .map(str::parse::<f32>)
                .transpose()
                .with_context(|| {
                    format!(
                        "failed to parse prompt run tag confidence: {:?}",
                        self.confidence
                    )
                })?,
            evidence: self.evidence,
            status: self.status,
            metadata: serde_json::from_str(&self.metadata).with_context(|| {
                format!("failed to parse prompt run tag metadata: {}", self.metadata)
            })?,
            created_at: parse_mysql_datetime_from_east8(&self.created_at)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nullable_confidence_round_trips_from_mysql() -> Result<()> {
        for (raw, expected) in [
            (None, None),
            (Some(""), None),
            (Some("0.8750"), Some(0.875)),
        ] {
            let row: PromptRunTagRowModel = serde_json::from_value(serde_json::json!({
                "id": Uuid::new_v4(), "prompt_run_id": Uuid::new_v4(),
                "prompt_memory_id": null, "project": "ab", "tag_type": "topic",
                "tag_value": "test", "label": null, "source": "test",
                "confidence": raw, "evidence": null, "status": "active",
                "metadata": "{}", "created_at": "2026-12-06 00:00:00"
            }))?;
            assert_eq!(row.into_domain()?.confidence, expected);
        }
        Ok(())
    }
}
