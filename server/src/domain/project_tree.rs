use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{deterministic_memory_topic_id, fallback_topic_key, MemoryTopic, PromptMemory};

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
pub(crate) struct TreeVersion {
    #[serde(flatten)]
    pub memory: PromptMemory,
    pub sources: Vec<SourceRun>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct TreeSeries {
    pub knowledge_series_id: Uuid,
    pub versions: Vec<TreeVersion>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct TreeTopic {
    #[serde(flatten)]
    pub topic: MemoryTopic,
    pub series: Vec<TreeSeries>,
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
        let mut series_by_topic = HashMap::<Uuid, BTreeMap<Uuid, Vec<TreeVersion>>>::new();
        for m in memories {
            let key = fallback_topic_key(m.metadata["topic_key"].as_str(), &m.scope_key);
            let topic_id = m
                .topic_id
                .unwrap_or_else(|| deterministic_memory_topic_id(project, &key));
            topics.entry(topic_id).or_insert_with(|| MemoryTopic {
                id: topic_id,
                project: project.into(),
                topic_key: key.clone(),
                title: m
                    .metadata
                    .get("topic_title")
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&key)
                    .into(),
                description: None,
                status: "active".into(),
                metadata: serde_json::json!({}),
                created_at: m.created_at,
            });
            let mut evidence = sources.remove(&m.id).unwrap_or_default();
            evidence.sort_by_key(|r| (r.created_at, r.id));
            evidence.dedup_by_key(|r| r.id);
            series_by_topic
                .entry(topic_id)
                .or_default()
                .entry(m.knowledge_series_id.unwrap_or(m.id))
                .or_default()
                .push(TreeVersion {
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
            let mut series = Vec::new();
            for (series_id, mut versions) in series_by_topic.remove(&id).unwrap_or_default() {
                if !topic_matches
                    && !versions.iter().any(|v| {
                        let m = &v.memory;
                        [
                            &m.title,
                            &m.prompt,
                            &m.scope_key,
                            &m.status,
                            &m.verification_status,
                            m.remark.as_deref().unwrap_or(""),
                            m.environment.as_deref().unwrap_or(""),
                        ]
                        .into_iter()
                        .any(matches)
                            || v.sources.iter().any(|s| matches(&s.summary))
                    })
                {
                    continue;
                }
                versions.sort_by_key(|v| (v.memory.version_no, v.memory.created_at, v.memory.id));
                series.push(TreeSeries {
                    knowledge_series_id: series_id,
                    versions,
                });
            }
            if topic_matches || !series.is_empty() {
                result.push(TreeTopic { topic, series });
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
