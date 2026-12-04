use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    error::Error,
    fmt,
};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{normalize_topic_key, PromptMemory};

#[derive(Debug)]
pub(crate) enum GovernanceError {
    Invalid(String),
    Missing(String),
}

impl fmt::Display for GovernanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(s) | Self::Missing(s) => f.write_str(s),
        }
    }
}
impl Error for GovernanceError {}

fn invalid(message: &str) -> anyhow::Error {
    GovernanceError::Invalid(message.into()).into()
}

pub(crate) fn missing(kind: &str, id: impl fmt::Display) -> anyhow::Error {
    GovernanceError::Missing(format!("{kind} {id} 不存在")).into()
}

fn key(value: &str) -> Result<String> {
    if !value.bytes().any(|b| b.is_ascii_alphanumeric()) {
        return Err(invalid("话题键至少需要一个 ASCII 字母或数字"));
    }
    Ok(normalize_topic_key(value))
}

fn title(value: Option<String>) -> Result<Option<String>> {
    let title = value.map(|s| s.trim().to_owned());
    if title
        .as_deref()
        .is_some_and(|t| t.is_empty() || t.chars().count() > 255)
    {
        return Err(invalid("话题标题须为 1 至 255 个字符"));
    }
    Ok(title)
}

/// Limit worker updates to fields that a curator has not explicitly named.
pub(crate) fn curated_topic_fields(
    title: Option<&str>,
    description: Option<&str>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut fields = serde_json::Map::new();
    if title.is_some() {
        fields.insert("curated_title".into(), true.into());
    }
    if description.is_some() {
        fields.insert("curated_description".into(), true.into());
    }
    fields
}

pub(crate) const STATUSES: &[&str] = &["active", "deprecated", "superseded", "rejected"];
pub(crate) const VERIFICATIONS: &[&str] = &[
    "verified_production",
    "verified_local",
    "deployed_unverified",
    "implemented_local",
    "planned",
    "unknown",
];
pub(crate) const ENVIRONMENTS: &[&str] =
    &["local", "staging", "production", "ci", "general", "unknown"];

#[derive(Clone, Default, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CurateMemory {
    pub status: Option<String>,
    pub superseded_by: Option<Uuid>,
    pub verification_status: Option<String>,
    pub environment: Option<String>,
    pub remark: Option<String>,
    pub topic_key: Option<String>,
    pub topic_title: Option<String>,
}

impl CurateMemory {
    pub fn validate(mut self, id: Uuid) -> Result<Self> {
        if self.status.is_none()
            && self.verification_status.is_none()
            && self.environment.is_none()
            && self.remark.is_none()
            && self.topic_key.is_none()
        {
            return Err(invalid("请提供至少一个校准字段"));
        }
        for (field, value, allowed) in [
            ("status", self.status.as_deref(), STATUSES),
            (
                "verification_status",
                self.verification_status.as_deref(),
                VERIFICATIONS,
            ),
            ("environment", self.environment.as_deref(), ENVIRONMENTS),
        ] {
            if value.is_some_and(|v| !allowed.contains(&v)) {
                return Err(invalid(&format!("{field} 取值无效")));
            }
        }
        if self.superseded_by == Some(id)
            || (self.superseded_by.is_some() && self.status.as_deref() != Some("superseded"))
        {
            return Err(invalid(
                "superseded_by 只能用于 superseded，且须指向其他记忆",
            ));
        }
        if self.topic_title.is_some() && self.topic_key.is_none() {
            return Err(invalid("topic_title 需要同时提供 topic_key"));
        }
        self.topic_title = title(self.topic_title)?;
        if self
            .remark
            .as_ref()
            .is_some_and(|s| s.len() > u16::MAX as usize)
        {
            return Err(invalid("备注超过 TEXT 字段容量"));
        }
        self.topic_key = self.topic_key.as_deref().map(key).transpose()?;
        Ok(self)
    }

    pub fn check_replacement(
        &self,
        memory: &PromptMemory,
        replacement: Option<&PromptMemory>,
    ) -> Result<()> {
        if let Some(id) = self.superseded_by {
            let other = replacement.ok_or_else(|| missing("替代记忆", id))?;
            if other.project != memory.project
                || other.status != "active"
                || other.invalid_at.is_some()
                || other.superseded_by.is_some()
            {
                return Err(invalid("替代记忆须为同项目的激活记忆"));
            }
        }
        Ok(())
    }

    pub fn project_for_move<'a>(&self, memory: &'a PromptMemory) -> Result<&'a str> {
        memory
            .project
            .as_deref()
            .filter(|p| !p.trim().is_empty())
            .ok_or_else(|| invalid("没有项目归属的记忆无法迁移话题"))
    }

    pub fn apply(&self, memory: &mut PromptMemory, topic_id: Option<Uuid>, now: DateTime<Utc>) {
        if let Some(status) = &self.status {
            memory.invalid_at = if status == "active" {
                None
            } else {
                Some(memory.invalid_at.unwrap_or(now))
            };
            memory.superseded_by = if status == "superseded" {
                self.superseded_by.or(memory.superseded_by)
            } else {
                None
            };
            memory.status.clone_from(status);
        }
        if let Some(v) = &self.verification_status {
            memory.verification_status.clone_from(v);
        }
        if let Some(v) = &self.environment {
            memory.environment = Some(v.clone());
        }
        if let Some(v) = &self.remark {
            memory.remark = (!v.is_empty()).then(|| v.clone());
        }
        if let Some(id) = topic_id {
            memory.topic_id = Some(id);
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeTopics {
    pub project: String,
    #[serde(default)]
    pub source_topic_keys: Vec<String>,
    #[serde(default)]
    pub source_topic_ids: Vec<Uuid>,
    pub target_topic_key: String,
    pub target_topic_title: Option<String>,
    pub target_description: Option<String>,
    pub reason: Option<String>,
}

impl MergeTopics {
    pub fn validate(mut self) -> Result<Self> {
        self.project = self.project.trim().to_owned();
        if self.project.is_empty() || self.project.chars().count() > 128 {
            return Err(invalid("project 须为 1 至 128 个字符"));
        }
        if self.source_topic_keys.is_empty() && self.source_topic_ids.is_empty() {
            return Err(invalid("请提供源话题键或 ID"));
        }
        self.target_topic_key = key(&self.target_topic_key)?;
        self.source_topic_keys = self
            .source_topic_keys
            .iter()
            .map(|s| key(s))
            .collect::<Result<_>>()?;
        self.target_topic_title = title(self.target_topic_title)?;
        if self
            .target_description
            .as_ref()
            .is_some_and(|s| s.len() > u16::MAX as usize)
        {
            return Err(invalid("话题描述超过 TEXT 字段容量"));
        }
        Ok(self)
    }

    pub fn source_ids<'a>(
        &self,
        topics: impl Iterator<Item = (Uuid, &'a str)>,
        target: Uuid,
    ) -> Result<BTreeSet<Uuid>> {
        let catalog: HashMap<_, _> = topics.map(|(id, key)| (key, id)).collect();
        let available: BTreeSet<_> = catalog.values().copied().collect();
        let mut ids = BTreeSet::new();
        for id in &self.source_topic_ids {
            if *id != target && !available.contains(id) {
                return Err(missing("项目内源话题", id));
            }
            ids.insert(*id);
        }
        for key in &self.source_topic_keys {
            if key != &self.target_topic_key {
                ids.insert(
                    *catalog
                        .get(key.as_str())
                        .ok_or_else(|| missing("项目内源话题", key))?,
                );
            }
        }
        ids.remove(&target);
        Ok(ids)
    }
}

/// Group rows whose legacy storage has no topic FK exactly as the console does.
#[derive(Deserialize)]
pub(crate) struct UnassignedMemory {
    pub id: Uuid,
    pub scope_key: String,
    pub metadata_key: Option<String>,
    pub metadata_title: Option<String>,
}

pub(crate) struct InferredTopic {
    pub key: String,
    pub title: Option<String>,
    pub memories: Vec<Uuid>,
}

pub(crate) fn unassigned_topics(
    project: &str,
    rows: impl IntoIterator<Item = UnassignedMemory>,
) -> BTreeMap<Uuid, InferredTopic> {
    let mut topics = BTreeMap::new();
    for row in rows {
        let key = super::fallback_topic_key(row.metadata_key.as_deref(), &row.scope_key);
        let id = super::deterministic_memory_topic_id(project, &key);
        let topic = topics.entry(id).or_insert_with(|| InferredTopic {
            key,
            title: None,
            memories: Vec::new(),
        });
        if topic.title.is_none() {
            topic.title = row
                .metadata_title
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().chars().take(255).collect());
        }
        topic.memories.push(row.id);
    }
    topics
}

#[derive(Debug, Serialize)]
pub(crate) struct TopicMergeResult {
    pub target_topic_id: Uuid,
    pub source_topic_ids: BTreeSet<Uuid>,
    pub moved_memories: u64,
}
