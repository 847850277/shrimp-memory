use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use crate::domain::{
    fallback_topic_key, normalize_topic_key, MemoryTopic, PromptMemory, PromptMemoryCandidate,
};

/// A missing catalog entry can still have an explicit legacy key. A dangling ID,
/// broken redirect, or cross-project redirect cannot establish a topic identity.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum TopicIdentity {
    Persisted(Uuid),
    LegacyKey(String),
}

pub(super) fn canonical_topic<'a>(
    project: &str,
    mut id: Uuid,
    topics: &'a HashMap<Uuid, MemoryTopic>,
) -> Option<&'a MemoryTopic> {
    let mut seen = HashSet::new();
    loop {
        if !seen.insert(id) {
            return None;
        }
        let topic = topics
            .get(&id)
            .filter(|t| t.project.trim() == project.trim())?;
        if topic.status == "active" {
            return Some(topic);
        }
        if topic.status != "archived" {
            return None;
        }
        id = topic
            .metadata
            .get("merged_into_topic_id")?
            .as_str()?
            .parse()
            .ok()?;
    }
}

pub(super) fn topic_for_key<'a>(
    project: &str,
    key: &str,
    topics: &'a HashMap<Uuid, MemoryTopic>,
) -> Option<&'a MemoryTopic> {
    topics
        .values()
        .find(|t| t.project.trim() == project.trim() && normalize_topic_key(&t.topic_key) == key)
}

fn key_identity(
    project: &str,
    key: &str,
    topics: &HashMap<Uuid, MemoryTopic>,
) -> Option<TopicIdentity> {
    let key = normalize_topic_key(key);
    match topic_for_key(project, &key, topics) {
        Some(topic) => {
            let canonical = canonical_topic(project, topic.id, topics)?;
            // A lossy/unknown key must never become a wildcard, including via an alias.
            if key == "general" && normalize_topic_key(&canonical.topic_key) != "general" {
                return None;
            }
            Some(TopicIdentity::Persisted(canonical.id))
        }
        None => Some(TopicIdentity::LegacyKey(key)),
    }
}

pub(super) fn memory_topic_identity(
    memory: &PromptMemory,
    topics: &HashMap<Uuid, MemoryTopic>,
) -> Option<TopicIdentity> {
    let project = memory.project.as_deref()?.trim();
    if project.is_empty() {
        return None;
    }
    match memory.topic_id {
        Some(id) => canonical_topic(project, id, topics).map(|t| TopicIdentity::Persisted(t.id)),
        None => key_identity(
            project,
            &fallback_topic_key(
                memory.metadata.get("topic_key").and_then(|v| v.as_str()),
                &memory.scope_key,
            ),
            topics,
        ),
    }
}

pub(super) fn same_topic(
    candidate: &PromptMemoryCandidate,
    target: &PromptMemory,
    topics: &HashMap<Uuid, MemoryTopic>,
) -> bool {
    let Some(project) = candidate
        .project
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    else {
        return false;
    };
    if target.project.as_deref().map(str::trim) != Some(project) {
        return false;
    }
    key_identity(project, &candidate.normalized_topic_key(), topics)
        .zip(memory_topic_identity(target, topics))
        .is_some_and(|(candidate, target)| candidate == target)
}
