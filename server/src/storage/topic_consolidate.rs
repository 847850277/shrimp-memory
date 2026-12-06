//! Shared, backend-independent snapshot and transaction contract. No schema changes.
use crate::domain::{
    deterministic_memory_topic_id, normalize_topic_key, MemoryTopic, PromptMemory,
};
use anyhow::{ensure, Context, Result};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct TopicSnapshot {
    pub project: String,
    pub topics: Vec<MemoryTopic>,
    /// Sorted by UUID so card_id = index + 1 is stable for the entire retry cycle.
    pub memories: Vec<PromptMemory>,
}

impl TopicSnapshot {
    pub fn new(
        project: &str,
        mut topics: Vec<MemoryTopic>,
        mut memories: Vec<PromptMemory>,
    ) -> Self {
        topics.retain(|t| t.project == project && t.status == "active");
        topics.sort_by_key(|t| t.id);
        let ids: HashSet<_> = topics.iter().map(|t| t.id).collect();
        memories.retain(|m| {
            m.project.as_deref() == Some(project)
                && m.status == "active"
                && m.invalid_at.is_none()
                && m.topic_id.is_some_and(|id| ids.contains(&id))
        });
        memories.sort_by_key(|m| m.id);
        Self {
            project: project.into(),
            topics,
            memories,
        }
    }

    /// Do not hash review metadata or topic timestamps: writing the marker must not invalidate it.
    pub fn fingerprint(&self) -> String {
        // Bump when the catalog review policy changes so persisted decisions are re-evaluated once.
        let state = json!({"version":2,"project":self.project,
            "topics":self.topics.iter().map(|t| json!([t.id,t.topic_key,t.title,t.description])).collect::<Vec<_>>(),
            "memories":self.memories});
        Uuid::new_v5(&Uuid::NAMESPACE_OID, state.to_string().as_bytes()).to_string()
    }

    pub fn reviewed(&self) -> bool {
        let fingerprint = self.fingerprint();
        !self.topics.is_empty()
            && self.topics.iter().all(|t| {
                t.metadata
                    .get("consolidation_fingerprint")
                    .and_then(|v| v.as_str())
                    == Some(&fingerprint)
            })
    }
}

pub fn normalized_description(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[derive(Clone, Debug)]
pub struct TopicConsolidation {
    pub snapshot: TopicSnapshot,
    pub topics: Vec<MemoryTopic>,
    pub bindings: Vec<(Uuid, Uuid)>,
    pub changed: bool,
}

impl TopicConsolidation {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.snapshot.topics.is_empty() && !self.snapshot.memories.is_empty(),
            "empty snapshot"
        );
        let project = &self.snapshot.project;
        let mut keys = HashSet::new();
        let mut ids = HashSet::new();
        for t in &self.topics {
            ensure!(
                t.project == *project && t.status == "active",
                "foreign/inactive output topic"
            );
            ensure!(
                valid_key(&t.topic_key) && keys.insert(&t.topic_key),
                "invalid/duplicate topic key"
            );
            ensure!(
                !t.title.trim().is_empty() && t.title.chars().count() <= 255,
                "invalid title"
            );
            // Legacy UUIDs are preserved only on a structural no-op.
            ensure!(
                !self.changed || t.id == deterministic_memory_topic_id(project, &t.topic_key),
                "non-deterministic topic ID"
            );
            ensure!(ids.insert(t.id), "duplicate topic ID");
        }
        let expected: HashSet<_> = self.snapshot.memories.iter().map(|m| m.id).collect();
        let mut seen = HashSet::new();
        let mut used = HashSet::new();
        for (memory, topic) in &self.bindings {
            ensure!(
                expected.contains(memory) && seen.insert(*memory),
                "unknown/duplicate memory ID"
            );
            ensure!(ids.contains(topic), "unknown output topic ID");
            used.insert(*topic);
        }
        ensure!(
            seen == expected && used == ids,
            "missing memory or empty topic"
        );
        Ok(())
    }

    /// Check under transaction locks before any mutation. Concurrent additional topics/cards
    /// are allowed; changed/deleted snapshot rows or collisions with outside topics abort.
    pub fn validate_current(
        &self,
        current: &TopicSnapshot,
        all_topics: &[MemoryTopic],
    ) -> Result<()> {
        self.validate()?;
        let current_cards: HashMap<_, _> = current.memories.iter().map(|m| (m.id, m)).collect();
        for old in &self.snapshot.memories {
            let now = current_cards
                .get(&old.id)
                .context("snapshot memory disappeared or was reclassified")?;
            ensure!(
                serde_json::to_value(old)? == serde_json::to_value(now)?,
                "snapshot memory changed; retry next sweep"
            );
        }
        for old in &self.snapshot.topics {
            let now = current
                .topics
                .iter()
                .find(|t| t.id == old.id)
                .context("snapshot topic disappeared")?;
            ensure!(
                serde_json::to_value(old)? == serde_json::to_value(now)?,
                "snapshot topic changed; retry next sweep"
            );
        }
        let old_ids: HashSet<_> = self.snapshot.topics.iter().map(|t| t.id).collect();
        for new in &self.topics {
            ensure!(
                !all_topics.iter().any(|t| !old_ids.contains(&t.id)
                    && (t.id == new.id || t.topic_key.eq_ignore_ascii_case(&new.topic_key))),
                "output key collides with a topic outside snapshot; retry next sweep"
            );
        }
        Ok(())
    }
}

pub fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 96
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && normalize_topic_key(key) == key
}
