use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{deterministic_memory_topic_id, MemoryTopic, PromptMemory, UNCLASSIFIED_TOPIC_KEY};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct ProjectStats {
    pub project: String,
    pub topic_count: u64,
    pub active_memory_count: u64,
    pub total_runs: u64,
    pub pending_runs: u64,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct SourceRun {
    pub id: Uuid,
    pub source: String,
    pub summary: String,
    pub outcome: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct TreeMemory {
    #[serde(flatten)]
    pub memory: PromptMemory,
    pub sources: Vec<SourceRun>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct TreeTopic {
    #[serde(flatten)]
    pub topic: MemoryTopic,
    pub memories: Vec<TreeMemory>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ProjectTree {
    pub project: String,
    pub topics: Vec<TreeTopic>,
}

impl ProjectTree {
    pub fn build(
        project: &str,
        topics: Vec<MemoryTopic>,
        memories: Vec<PromptMemory>,
        mut sources: HashMap<Uuid, Vec<SourceRun>>,
        include_inactive: bool,
        query: &str,
    ) -> Self {
        let mut topics: BTreeMap<_, _> = topics.into_iter().map(|t| (t.id, t)).collect();
        let mut memories_by_topic = HashMap::<Uuid, Vec<TreeMemory>>::new();
        for mut m in memories {
            if let Some(metadata) = m.metadata.as_object_mut() {
                metadata.remove("history");
            }
            let key = UNCLASSIFIED_TOPIC_KEY.to_string();
            let topic_id = m
                .topic_id
                .unwrap_or_else(|| deterministic_memory_topic_id(project, &key));
            topics.entry(topic_id).or_insert_with(|| MemoryTopic {
                id: topic_id,
                project: project.into(),
                topic_key: key.clone(),
                title: "待归类".into(),
                description: None,
                status: "active".into(),
                metadata: serde_json::json!({"virtual":true}),
                created_at: m.created_at,
            });
            let mut evidence = sources.remove(&m.id).unwrap_or_default();
            evidence.sort_by_key(|r| (r.created_at, r.id));
            evidence.dedup_by_key(|r| r.id);
            memories_by_topic
                .entry(topic_id)
                .or_default()
                .push(TreeMemory {
                    memory: m,
                    sources: evidence,
                });
        }
        let needle = query.trim().to_lowercase();
        let matches = |s: &str| s.to_lowercase().contains(&needle);
        let mut result = Vec::new();
        for (id, topic) in topics {
            if !include_inactive && topic.status != "active" {
                continue;
            }
            let topic_matches = matches(&topic.topic_key)
                || matches(&topic.title)
                || topic.description.as_deref().is_some_and(matches);
            let mut memories = memories_by_topic.remove(&id).unwrap_or_default();
            memories.retain(|v| {
                topic_matches
                    || [
                        &v.memory.title,
                        &v.memory.prompt,
                        &v.memory.scope_key,
                        v.memory.remark.as_deref().unwrap_or(""),
                    ]
                    .into_iter()
                    .any(matches)
                    || v.sources.iter().any(|s| matches(&s.summary))
            });
            memories.sort_by_key(|v| std::cmp::Reverse((v.memory.updated_at, v.memory.id)));
            if topic_matches || !memories.is_empty() {
                result.push(TreeTopic { topic, memories });
            }
        }
        result.sort_by(|a, b| {
            a.topic
                .title
                .cmp(&b.topic.title)
                .then(a.topic.id.cmp(&b.topic.id))
        });
        Self {
            project: project.into(),
            topics: result,
        }
    }
}
