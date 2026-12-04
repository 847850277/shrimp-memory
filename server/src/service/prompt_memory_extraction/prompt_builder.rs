use std::collections::{HashMap, HashSet};

use serde_json::json;
use uuid::Uuid;

use crate::domain::{MemoryTopic, PromptMemory, PromptMemoryCandidate, PromptRun, PromptRunTag};

use super::text::compact_text;

/// 构造候选抽取输入：提供摘要卡片、结构化标签、执行结果、请求限定片段及项目已有话题清单。
pub(super) fn build_pool_user_prompt(
    prompt_runs: &[PromptRun],
    prompt_run_tags: &[PromptRunTag],
    existing_topics: &[MemoryTopic],
    min_selected_runs: usize,
    max_selected_runs: usize,
) -> String {
    let projects = prompt_runs
        .iter()
        .filter_map(|run| run.project.as_deref())
        .collect::<HashSet<_>>();
    let projects = projects.into_iter().collect::<Vec<_>>();
    let topic_cards = existing_topics
        .iter()
        .take(40)
        .map(|topic| {
            json!({
                "topic_key": topic.topic_key.as_str(),
                "title": topic.title.as_str(),
                "description": topic.description.as_deref().map(|value| compact_text(value, 120)),
            })
        })
        .collect::<Vec<_>>();
    json!({
        "task": "extract_prompt_memory_candidate_from_pool",
        "project": projects.first().copied(),
        "constraints": {
            "candidate_pool_size": prompt_runs.len(),
            "select_exactly_one_theme": true,
            "select_exactly_one_independently_updatable_fact": true,
            "min_selected_cards": min_selected_runs,
            "max_selected_cards": max_selected_runs,
            "selected_card_ids_required": true,
            "skip_allowed": true,
            "target_table": "prompt_memories",
            "write_status": "active",
            "scope_key_max_chars": super::PROMPT_MEMORY_SCOPE_KEY_MAX_CHARS,
            "preserve_environment_and_verification_qualifiers": true
        },
        "existing_topics": topic_cards,
        "digest_cards": digest_cards_for_prompt_runs(prompt_runs, prompt_run_tags),
    })
    .to_string()
}

/// 构造知识治理输入，包含完整正文、话题、版本、环境、事实时间与验证状态。
pub(super) fn build_dedup_user_prompt(
    candidate: &PromptMemoryCandidate,
    existing_prompt_memories: &[PromptMemory],
    topics_by_id: &HashMap<Uuid, MemoryTopic>,
) -> String {
    json!({
        "task": "govern_prompt_memory_candidate",
        "candidate_prompt_memory": prompt_memory_candidate_card(candidate),
        "similar_existing_prompt_memories": existing_prompt_memory_cards(
            existing_prompt_memories,
            topics_by_id,
        ),
        "allowed_decisions": ["merge", "new_version", "parallel", "new_topic", "conflict", "reject"],
        "decision_rules": {
            "merge": "同一具体事实、同一配置值与同一环境再次确认，无新增或变化事实；只追加来源不改旧正文。",
            "new_version": "同一话题、同一具体对象的同一属性/约定、同一已知环境的事实明确演进；必须提供 version_change 新旧原文引用。仅补充另一方面细节不构成版本。",
            "parallel": "仅限同一技术话题下可以同时成立的不同环境、阶段或并列子点。",
            "new_topic": "候选属于项目中的另一个独立技术话题或不同功能模块，与输入的已有知识点均不属同一话题时必须选择。",
            "conflict": "针对同一对象与环境表述矛盾，或证据不足以判断谁生效；保留双方及来源，交由召回方大模型判断。",
            "reject": "纯临时噪声或无工程留存价值。"
        },
        "new_version_requirements": {
            "version_change": {
                "subject": "新旧引用中共同出现的具体配置项/对象名称，不能仅为项目名或话题名",
                "previous_fact": "从目标 prompt 逐字引用原来的具体事实",
                "current_fact": "从候选 prompt 逐字引用变化后的同一事实"
            },
            "environment": "必须相同且已知；general 仅指明确与环境无关，unknown 不视为一致",
            "fact_time": "候选不得是比目标更早的历史事实；不能以 created_at 代替事实演进顺序",
            "independent_aspects": "同话题下不同属性或可独立更新的结论选 parallel；独立技术话题选 new_topic",
            "uncertainty": "依据不足时保留并列知识点；同条件矛盾且顺序不明时选 conflict"
        },
    })
    .to_string()
}

pub(super) fn build_lifecycle_user_prompt(
    candidate: &PromptMemory,
    similar_prompt_memories: &[PromptMemory],
) -> String {
    json!({
        "task": "govern_prompt_memory_lifecycle",
        "candidate_prompt_memory": prompt_memory_lifecycle_card(candidate),
        "similar_active_prompt_memories": prompt_memory_lifecycle_cards(similar_prompt_memories),
        "direction": {
            "candidate_prompt_memory": "较新的 active 记忆，本轮只判断它是否替代更旧的相似记忆",
            "similar_active_prompt_memories": "比 candidate_prompt_memory 更旧的 active 记忆",
            "automatic_supersede_rule": "只允许较新的记忆 supersede 较旧的记忆；没有强证据时输出 keep/complementary/conflict",
            "truth_governance_rule": "如果旧记忆明显不再代表当前实现，但没有明确的新记忆直接替代，可以输出 deprecate_existing"
        },
        "allowed_decisions": [
            "keep",
            "supersede_existing",
            "deprecate_existing",
            "duplicate",
            "conflict",
            "complementary"
        ],
        "update_semantics": {
            "target_prompt_memory_id": "要被标记为 superseded 的旧记忆 ID，必须从 similar_active_prompt_memories 中复制",
            "superseded_by_prompt_memory_id": "替代 target 的较新 active 记忆 ID，通常应为 candidate_prompt_memory.id",
            "keep": "没有足够证据做生命周期变更",
            "complementary": "两条记忆互补，应该同时保留",
            "conflict": "看起来冲突，但无法仅凭输入判断当前真相，应该留给人工或后续证据",
            "deprecate_existing": "旧记忆已明显过期或与当前实现不一致，但没有明确的新记忆可作为 superseded_by"
        }
    })
    .to_string()
}

pub(super) fn existing_prompt_memory_cards(
    prompt_memories: &[PromptMemory],
    topics_by_id: &HashMap<Uuid, MemoryTopic>,
) -> Vec<serde_json::Value> {
    prompt_memories
        .iter()
        .map(|prompt_memory| {
            let topic = prompt_memory
                .topic_id
                .and_then(|topic_id| topics_by_id.get(&topic_id));
            json!({
                "id": prompt_memory.id,
                "topic_id": prompt_memory.topic_id,
                "topic_key": topic.map(|t| t.topic_key.as_str()),
                "topic_title": topic.map(|t| t.title.as_str()),
                "knowledge_series_id": prompt_memory.knowledge_series_id,
                "version_no": prompt_memory.version_no,
                "relation_type": prompt_memory.relation_type.as_str(),
                "environment": prompt_memory.environment.as_deref(),
                "fact_time": prompt_memory.fact_time.map(|dt| dt.to_rfc3339()),
                "verification_status": prompt_memory.verification_status.as_str(),
                "scope_key": prompt_memory.scope_key.as_str(),
                "status": prompt_memory.status.as_str(),
                "created_at": prompt_memory.created_at.to_rfc3339(),
                "title": prompt_memory.title.as_str(),
                "prompt": compact_text(&prompt_memory.prompt, 1_200),
                "rationale": prompt_memory.rationale.as_deref().map(|value| compact_text(value, 240)),
                "remark": prompt_memory.remark.as_deref().map(|value| compact_text(value, 180)),
            })
        })
        .collect()
}

fn prompt_memory_candidate_card(candidate: &PromptMemoryCandidate) -> serde_json::Value {
    json!({
        "id": candidate.id,
        "topic_key": candidate.topic_key.as_deref(),
        "topic_title": candidate.topic_title.as_deref(),
        "scope_key": candidate.scope_key.as_str(),
        "project": candidate.project.as_deref(),
        "title": candidate.title.as_str(),
        "prompt": compact_text(&candidate.prompt, 1_200),
        "rationale": candidate.rationale.as_deref().map(|value| compact_text(value, 240)),
        "remark": candidate.remark.as_deref().map(|value| compact_text(value, 180)),
        "environment": candidate.environment.as_deref(),
        "fact_time": candidate.fact_time.map(|dt| dt.to_rfc3339()),
        "verification_status": candidate.verification_status.as_str(),
        "source_prompt_run_count": candidate.source_prompt_run_ids.len(),
        "source_prompt_run_tag_count": candidate.source_prompt_run_tag_ids.len(),
        "confidence": candidate.confidence,
    })
}

fn prompt_memory_lifecycle_cards(prompt_memories: &[PromptMemory]) -> Vec<serde_json::Value> {
    prompt_memories
        .iter()
        .map(prompt_memory_lifecycle_card)
        .collect()
}

fn prompt_memory_lifecycle_card(prompt_memory: &PromptMemory) -> serde_json::Value {
    json!({
        "id": prompt_memory.id,
        "scope_key": prompt_memory.scope_key.as_str(),
        "project": prompt_memory.project.as_deref(),
        "status": prompt_memory.status.as_str(),
        "created_at": prompt_memory.created_at.to_rfc3339(),
        "title": prompt_memory.title.as_str(),
        "prompt": compact_text(&prompt_memory.prompt, 700),
        "rationale": prompt_memory.rationale.as_deref().map(|value| compact_text(value, 260)),
        "remark": prompt_memory.remark.as_deref().map(|value| compact_text(value, 180)),
    })
}

fn digest_cards_for_prompt_runs(
    prompt_runs: &[PromptRun],
    prompt_run_tags: &[PromptRunTag],
) -> Vec<serde_json::Value> {
    let mut tags_by_run: HashMap<Uuid, Vec<String>> = HashMap::new();
    for tag in prompt_run_tags {
        if tag.status != "active" {
            continue;
        }
        let label = tag
            .label
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(tag.tag_value.as_str());
        let formatted = format!("{}={}", tag.tag_type, label);
        let entry = tags_by_run.entry(tag.prompt_run_id).or_default();
        if entry.len() < 8 && !entry.contains(&formatted) {
            entry.push(formatted);
        }
    }

    prompt_runs
        .iter()
        .enumerate()
        .map(|(index, run)| {
            let one_line_summary = digest_summary_for_run(run);
            let request_excerpt = compact_request_excerpt(&run.request_text);
            let tags = tags_by_run.remove(&run.id).unwrap_or_default();
            // card_id 只在本次 LLM 调用内有效，后续由服务端映射回 prompt_run_id。
            json!({
                "card_id": index + 1,
                "created_at": run.created_at.to_rfc3339(),
                "one_line_summary": one_line_summary,
                "outcome": run.outcome.as_deref(),
                "tags": tags,
                "request_excerpt": request_excerpt,
            })
        })
        .collect()
}

fn compact_request_excerpt(request_text: &str) -> Option<String> {
    let trimmed = request_text.trim();
    if trimmed.is_empty() || trimmed.contains("[missing captured user request]") {
        return None;
    }
    let excerpt = compact_text(trimmed, 120);
    if excerpt.is_empty() {
        None
    } else {
        Some(excerpt)
    }
}

fn digest_summary_for_run(run: &PromptRun) -> Option<String> {
    metadata_one_line_summary(&run.metadata).or_else(|| {
        run.response_summary
            .as_deref()
            .and_then(non_empty_compact_summary)
    })
}

fn metadata_one_line_summary(metadata: &serde_json::Value) -> Option<String> {
    metadata
        .get("one_line_summary")
        .and_then(serde_json::Value::as_str)
        .and_then(non_empty_compact_summary)
        .or_else(|| {
            metadata
                .get("prompt_run_digest")
                .and_then(|digest| digest.get("one_line_summary"))
                .and_then(serde_json::Value::as_str)
                .and_then(non_empty_compact_summary)
        })
}

fn non_empty_compact_summary(value: &str) -> Option<String> {
    let value = compact_text(value, 220);
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}
