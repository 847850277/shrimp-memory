use std::collections::HashSet;

use serde_json::json;

use crate::domain::{PromptMemory, PromptMemoryCandidate, PromptRun, PromptRunTag};

use super::text::compact_text;

/// v1.0.0 摘要卡片选池：不暴露原始对话或额外限定字段。
pub(super) fn build_pool_user_prompt(
    prompt_runs: &[PromptRun],
    _prompt_run_tags: &[PromptRunTag],
    min_selected_runs: usize,
    max_selected_runs: usize,
) -> String {
    let projects = prompt_runs
        .iter()
        .filter_map(|run| run.project.as_deref())
        .collect::<HashSet<_>>();
    let projects = projects.into_iter().collect::<Vec<_>>();
    json!({
        "task": "extract_prompt_memory_candidate_from_pool",
        "project": projects.first().copied(),
        "constraints": {
            "candidate_pool_size": prompt_runs.len(),
            "select_exactly_one_theme": true,
            "min_selected_cards": min_selected_runs,
            "max_selected_cards": max_selected_runs,
            "selected_card_ids_required": true,
            "skip_allowed": true,
            "target_table": "prompt_memories",
            "write_status": "active",
            "scope_key_max_chars": super::PROMPT_MEMORY_SCOPE_KEY_MAX_CHARS
        },
        "digest_cards": digest_cards_for_prompt_runs(prompt_runs),
    })
    .to_string()
}

/// 构造简洁知识卡片治理输入，保留完整正文和并发修订号。
pub(super) fn build_dedup_user_prompt(
    candidate: &PromptMemoryCandidate,
    existing_prompt_memories: &[PromptMemory],
) -> String {
    json!({
        "task": "govern_prompt_memory_candidate",
        "candidate_prompt_memory": prompt_memory_candidate_card(candidate),
        "similar_existing_prompt_memories": existing_prompt_memory_cards(
            existing_prompt_memories,
        ),
        "allowed_decisions": ["update_memory", "merge", "create", "reject"],
        "decision_rules": {
            "update_memory": "同项目的同一功能、模块或机制有演进、调参、替换、验证推进或细节补充时优先原地更新。返回融合仍有效背景、路径、参数、步骤与新变化的完整卡片；被替代旧方案用一句话交代。",
            "merge": "同项目的旧卡片已完整覆盖全部事实，仅追加重复确认证据。",
            "create": "仅无对应旧卡片、完全独立子问题或互不替代的不同环境方案长期并存时新建，reason 说明具体独立边界。更具体或更新的同一机制应 update_memory。",
            "reject": "临时噪声或无长期价值。"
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
) -> Vec<serde_json::Value> {
    prompt_memories
        .iter()
        .map(|prompt_memory| {
            json!({
                "id": prompt_memory.id,
                "scope_key": prompt_memory.scope_key.as_str(),
                "status": prompt_memory.status.as_str(),
                "created_at": prompt_memory.created_at.to_rfc3339(),
                "updated_at": prompt_memory.updated_at.to_rfc3339(),
                "revision_no": prompt_memory.revision_no,
                "title": prompt_memory.title.as_str(),
                "prompt": prompt_memory.prompt.as_str(),
                "rationale": prompt_memory.rationale.as_deref(),
                "remark": prompt_memory.remark.as_deref(),
            })
        })
        .collect()
}

fn prompt_memory_candidate_card(candidate: &PromptMemoryCandidate) -> serde_json::Value {
    json!({
        "scope_key": candidate.scope_key.as_str(),
        "project": candidate.project.as_deref(),
        "title": candidate.title.as_str(),
        "prompt": candidate.prompt.as_str(),
        "rationale": candidate.rationale.as_deref(),
        "remark": candidate.remark.as_deref(),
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
                "updated_at": prompt_memory.updated_at.to_rfc3339(),
                "revision_no": prompt_memory.revision_no,
        "title": prompt_memory.title.as_str(),
        "prompt": compact_text(&prompt_memory.prompt, 700),
        "rationale": prompt_memory.rationale.as_deref().map(|value| compact_text(value, 260)),
        "remark": prompt_memory.remark.as_deref(),
    })
}

fn digest_cards_for_prompt_runs(prompt_runs: &[PromptRun]) -> Vec<serde_json::Value> {
    prompt_runs
        .iter()
        .enumerate()
        .map(|(index, run)| {
            let one_line_summary = digest_summary_for_run(run);
            // card_id 只在本次 LLM 调用内有效，后续由服务端映射回 prompt_run_id。
            json!({
                "card_id": index + 1,
                "created_at": run.created_at.to_rfc3339(),
                "one_line_summary": one_line_summary,
            })
        })
        .collect()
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
