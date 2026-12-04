use crate::domain::{
    derive_topic_key_from_scope_key, deterministic_memory_topic_id, normalize_environment,
    PromptMemory, PromptMemoryCandidate,
};

use super::{text::collapse_whitespace, types::VersionChangeEvidence};

/// 只校验可确定的边界与引用。是否为同一具体事实的变化仍由治理模型判断。
pub(super) fn version_rejection_reason(
    candidate: &PromptMemoryCandidate,
    target: &PromptMemory,
    evidence: Option<&VersionChangeEvidence>,
) -> Option<&'static str> {
    let Some(project) = candidate
        .project
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    else {
        return Some("missing_project");
    };
    if target.project.as_deref() != Some(project) {
        return Some("different_project");
    }
    let topic_key = candidate.normalized_topic_key();
    let same_topic = target.topic_id.map_or_else(
        || topic_key == derive_topic_key_from_scope_key(&target.scope_key),
        |id| id == deterministic_memory_topic_id(project, &topic_key),
    );
    if topic_key == "general" || !same_topic {
        return Some("different_or_unknown_topic");
    }
    let environment = normalize_environment(candidate.environment.as_deref());
    if environment.is_none()
        || environment.as_deref() == Some("unknown")
        || environment != normalize_environment(target.environment.as_deref())
    {
        return Some("different_or_unknown_environment");
    }
    if let (Some(current), Some(previous)) = (candidate.fact_time, target.fact_time) {
        if current < previous {
            return Some("older_fact_time");
        }
    }

    let Some(evidence) = evidence else {
        return Some("missing_version_change");
    };
    let subject = collapse_whitespace(&evidence.subject);
    let previous = collapse_whitespace(&evidence.previous_fact);
    let current = collapse_whitespace(&evidence.current_fact);
    if subject.is_empty() || previous.is_empty() || current.is_empty() {
        return Some("incomplete_version_change");
    }
    if !collapse_whitespace(&target.prompt).contains(&previous)
        || !collapse_whitespace(&candidate.prompt).contains(&current)
    {
        return Some("ungrounded_version_change");
    }
    if !previous.contains(&subject) || !current.contains(&subject) {
        return Some("missing_shared_subject");
    }
    if previous == current {
        return Some("unchanged_fact");
    }
    None
}
