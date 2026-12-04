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
    if let (Some(current), Some(previous)) = (
        concrete_environment(candidate.environment.as_deref()),
        concrete_environment(target.environment.as_deref()),
    ) {
        if current != previous {
            return Some("different_environment");
        }
    }
    if let (Some(current), Some(previous)) = (candidate.fact_time, target.fact_time) {
        if current < previous {
            return Some("older_fact_time");
        }
    }

    let Some(evidence) = evidence else {
        return Some("missing_version_change");
    };
    let subject = collapse_whitespace(&evidence.subject).to_ascii_lowercase();
    let previous = collapse_whitespace(&evidence.previous_fact).to_ascii_lowercase();
    let current = collapse_whitespace(&evidence.current_fact).to_ascii_lowercase();
    if subject.is_empty() || previous.is_empty() || current.is_empty() {
        return Some("incomplete_version_change");
    }
    if !collapse_whitespace(&target.prompt)
        .to_ascii_lowercase()
        .contains(&previous)
        || !collapse_whitespace(&candidate.prompt)
            .to_ascii_lowercase()
            .contains(&current)
    {
        return Some("ungrounded_version_change");
    }
    if !has_shared_subject(&subject, &previous, &current) {
        return Some("missing_shared_subject");
    }
    if previous == current {
        return Some("unchanged_fact");
    }
    None
}

fn concrete_environment(raw: Option<&str>) -> Option<String> {
    normalize_environment(raw).filter(|environment| {
        matches!(
            environment.as_str(),
            "local" | "staging" | "production" | "ci"
        )
    })
}

fn has_shared_subject(subject: &str, previous: &str, current: &str) -> bool {
    if previous.contains(subject) && current.contains(subject) {
        return true;
    }
    let shared_term =
        |term: &str| term.chars().count() >= 2 && previous.contains(term) && current.contains(term);
    subject
        .split(|ch: char| !ch.is_alphanumeric() || ch == '的')
        .any(|part| {
            // 中英文交界也分词；连续中文短语（如“提取间隔”）保持完整。
            let mut start = 0;
            let mut previous_ascii = None;
            for (index, ch) in part.char_indices() {
                let ascii = ch.is_ascii();
                if previous_ascii.is_some_and(|previous| previous != ascii) {
                    if shared_term(&part[start..index]) {
                        return true;
                    }
                    start = index;
                }
                previous_ascii = Some(ascii);
            }
            shared_term(&part[start..])
        })
}
