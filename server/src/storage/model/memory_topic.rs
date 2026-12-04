use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::MemoryTopic;

use super::common::{format_mysql_datetime, parse_mysql_datetime_from_east8};

/// `memory_topics` 表的入库/更新模型。
#[derive(Debug, Serialize)]
pub(crate) struct MemoryTopicUpsertModel {
    id: String,
    project: String,
    topic_key: String,
    title: String,
    description: Option<String>,
    status: String,
    metadata: String,
    created_at: String,
}

impl MemoryTopicUpsertModel {
    pub(crate) fn from_domain(topic: &MemoryTopic) -> Result<Self> {
        Ok(Self {
            id: topic.id.to_string(),
            project: topic.project.clone(),
            topic_key: topic.topic_key.clone(),
            title: topic.title.clone(),
            description: topic.description.clone(),
            status: topic.status.clone(),
            metadata: serde_json::to_string(&topic.metadata)?,
            created_at: format_mysql_datetime(topic.created_at),
        })
    }
}

/// `memory_topics` 表的回读模型。
#[derive(Debug, Deserialize)]
pub(crate) struct MemoryTopicRowModel {
    id: String,
    project: String,
    topic_key: String,
    title: String,
    description: Option<String>,
    status: String,
    metadata: String,
    created_at: String,
}

impl MemoryTopicRowModel {
    pub(crate) fn into_domain(self) -> Result<MemoryTopic> {
        Ok(MemoryTopic {
            id: Uuid::parse_str(&self.id)
                .with_context(|| format!("failed to parse memory topic id: {}", self.id))?,
            project: self.project,
            topic_key: self.topic_key,
            title: self.title,
            description: self.description,
            status: self.status,
            metadata: serde_json::from_str(&self.metadata).with_context(|| {
                format!("failed to parse memory topic metadata: {}", self.metadata)
            })?,
            created_at: parse_mysql_datetime_from_east8(&self.created_at)?,
        })
    }
}
