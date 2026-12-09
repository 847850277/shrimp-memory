use std::collections::HashSet;

use anyhow::Result;
use serde_json::json;

use crate::domain::{
    prompt_memory_revision_size_limits, PromptMemory, PromptMemoryCandidate, PromptMemorySizeError,
    PromptRun, PromptRunTag, PROMPT_MEMORY_MAX_CHARS, PROMPT_MEMORY_SOFT_MAX_CHARS,
    PROMPT_MEMORY_TARGET_MAX_CHARS, PROMPT_MEMORY_TARGET_MIN_CHARS,
};

use super::text::compact_text;

/// 摘要只作索引，完整原文直接参与正式提炼，不另加重写调用。
pub(super) fn build_pool_user_prompt(
    prompt_runs: &[PromptRun],
    _prompt_run_tags: &[PromptRunTag],
    min_selected_runs: usize,
) -> Result<String> {
    let projects = prompt_runs
        .iter()
        .filter_map(|run| run.project.as_deref())
        .collect::<HashSet<_>>();
    let projects = projects.into_iter().collect::<Vec<_>>();
    Ok(json!({
        "task": "extract_prompt_memory_candidate_from_pool",
        "project": projects.first().copied(),
        "constraints": {
            "candidate_pool_size": prompt_runs.len(),
            "select_exactly_one_theme": true,
            "min_selected_cards": min_selected_runs,
            "max_selected_cards": prompt_runs.len(),
            "selected_card_ids_required": true,
            "skip_allowed": true,
            "target_table": "prompt_memories",
            "write_status": "active",
            "scope_key_max_chars": super::PROMPT_MEMORY_SCOPE_KEY_MAX_CHARS
        },
        "card_size_budget": card_size_budget(),
        "field_limits": field_limits(),
        "digest_cards": digest_cards_for_prompt_runs(prompt_runs),
        "source_documents": super::select_for_match::source_documents(prompt_runs)?,
        "workflow": ["read_originals", "select_records", "select_for_match", "summarize_matched_records"],
        "summary_policy": summary_policy(),
        "source_policy": source_policy(),
    })
    .to_string())
}

/// 构造简洁知识卡片治理输入，保留完整正文和并发修订号。
pub(super) fn build_dedup_user_prompt(
    candidate: &PromptMemoryCandidate,
    existing_prompt_memories: &[PromptMemory],
) -> String {
    json!({
        "task": "govern_prompt_memory_candidate",
        "candidate_prompt_memory": prompt_memory_candidate_card(candidate),
        "source_documents": candidate.source_documents,
        "candidate_selection": {
            "center": candidate.metadata["selection"]["center"],
            "matched_card_ids": candidate.metadata["selection"]["matched_card_ids"],
        },
        "summary_policy": summary_policy(),
        "source_policy": source_policy(),
        "min_supported_sources": candidate.metadata["min_selected_runs"].as_u64().unwrap_or(3),
        "selection_policy": "候选已通过同一中心点选材核对。默认采用全部匹配来源；若本次创建/融合只使用其中一部分，返回 selected_card_ids，必须复制 source_documents 的原始编号，不重新编号、不引入其他来源。最终使用来源不足 min_supported_sources 则 reject。无需返回 facts、quote、self_check 或 fact_coverage。",
        "similar_existing_prompt_memories": existing_prompt_memory_cards(
            existing_prompt_memories,
        ),
        "allowed_decisions": ["update_memory", "merge", "create", "reject"],
        "field_limits": field_limits(),
        "card_size_budget": card_size_budget(),
        "two_layer_boundary": "一张 Memory 只承载一个具体子机制、接口契约、策略规则或排障主题；真正不同的子模块、独立故障域或长期并存且互不替代的环境方案可 create 兄弟卡，由后续独立 Topic Worker 聚合到业务大域。不要把整个项目写成一张总手册。",
        "decision_rules": {
            "update_memory": "同一对象、接口、流程或脚本的方案替换、状态推进、参数调整、版本适配及步骤/细节补充，在未超篇幅预算（< 7,000 字或可精炼容纳）时优先 update_memory。先精炼过时旧细节、合并重复，再返回完整正文，禁止纯增量拼接。达到软上限的旧卡不得继续变长；历史巨卡允许压缩，遵守输入的 update_min_chars/update_max_chars。",
            "merge": "同项目的旧卡片已完整覆盖全部事实，仅追加重复确认证据。",
            "create": "没有相近旧卡时可新建；存在相近旧卡时，reason 必须写明最接近旧卡的 ID，以及为何无法在预算内精炼融合。此时仅当真正属于不同子模块/独立故障域，或旧卡 oversized=true 且候选有独立复用边界，或不同环境方案长期并存互不替代时才 create，并说明具体边界。同一具体机制的直接更新仍应精炼后 update_memory，不因字数多而复制同义卡。候选正确完整时省略正文字段直接沿用；若原文要求修正，返回完整 prompt 及需调整的 title/rationale/remark，不复制旧巨卡。",
            "reject": "临时噪声或无长期价值。"
        },
        "not_create_reasons": "“旧卡未覆盖新增细节 / 新字段 / 新章节”不能单独作为 create 理由；“版本升级 / 参数适配 / 融合工作较多”不构成 create 理由。“新方案整体替代旧方案 / 新旧结论相反”属于直接演进替换，应 update_memory 用一句话交代旧方案并写出最新真相，不属于长期并存的独立分支。",
        "decision_examples": [
            "同一执行链路新版本移除旧确认流程：update_memory，说明旧确认流程已被移除，保留当前执行步骤。",
            "同一导出脚本适配新版本模型参数：update_memory，融合最新参数与仍有效的导出步骤。",
            "同一检索架构拍板从方案 A 改为方案 B：update_memory，用一句话交代方案 A 已被替代并写清方案 B，不将演进误作并行 create。"
        ],
    })
    .to_string()
}

fn field_limits() -> serde_json::Value {
    json!({
        "unit": "Unicode characters",
        "title_max_chars": super::PROMPT_MEMORY_TITLE_MAX_CHARS,
        "scope_key_max_chars": super::PROMPT_MEMORY_SCOPE_KEY_MAX_CHARS,
    })
}

fn summary_policy() -> &'static str {
    "在本次正式调用内对照完整原文核对总结：准确完整则直接采用，仅修正遗漏或不准确部分，返回最终可保存的正文和相匹配的事实依据。允许同义表述，不按逐字相同判断正确；保留方向、否定、条件、数量和计划/实现/验证状态。仅使用匹配通过的原文，缺失请求不妨碍使用有效回复，但不能补造用户意图；依据不足则保留待确认边界或跳过，不编造。不要求逐句引文或单独自查表。"
}

fn source_policy() -> &'static str {
    "先读完整原文，确定一个具体中心点并初选 selected_card_ids；select_for_match 复核后只保留围绕该中心点的 matched_card_ids，再根据这些记录归纳。相互补充、推进、纠正可以同组，仅同项目或词语相似不算匹配。最终匹配列表只能是初选的子集；没有合格的一组或不足最小数量则结束本轮，不写记忆、不消费来源。缺失请求按缺失处理，仍可使用有效回复；摘要和占位符不能补充不存在的原文。"
}

fn card_size_budget() -> serde_json::Value {
    json!({
        "unit": "Unicode characters (not UTF-8 bytes or tokens)",
        "target_min_chars": PROMPT_MEMORY_TARGET_MIN_CHARS,
        "target_max_chars": PROMPT_MEMORY_TARGET_MAX_CHARS,
        "soft_max_chars": PROMPT_MEMORY_SOFT_MAX_CHARS,
        "hard_max_chars": PROMPT_MEMORY_MAX_CHARS,
        "guidance": "目标范围不是凑字数要求；保留有效配置、参数、公式与适用条件，压缩重复和过时步骤。软上限用于拆分与精炼，硬上限禁止突破。",
    })
}

pub(super) fn build_size_feedback(error: &PromptMemorySizeError, governance: bool) -> String {
    json!({
        "memory_size_feedback": if governance {
            "上一轮正文违反篇幅护栏，结果未入库、来源未消费。请重新决策：候选是可独立复用的子机制/分支/排障主题时 create 独立子卡（使用候选正文）；同一机制则精炼完整 update_memory，保留有效事实并压缩过时/重复细节，严格满足目标卡的 update_min_chars/update_max_chars；旧卡已完全覆盖候选时才 merge。不得继续扩写超大旧卡，也不能仅返回增量。"
        } else {
            "上一轮候选正文违反篇幅护栏，结果未入库、来源未消费。请重新选择一个具体子机制的完整主题簇并重新生成正文，遵守 card_size_budget；不要截断正文或只裁剪来源 ID。"
        },
        "rejected_body": error,
        "card_size_budget": card_size_budget(),
    }).to_string()
}

pub(super) fn build_truncation_feedback(max_tokens: u32, governance: bool) -> String {
    json!({
        "output_truncation_feedback": "上一轮模型因输出 token 上限停止，返回内容不完整，结果未入库、来源未消费。请在当前预算内重新返回完整 JSON，不续写或拼接上一轮残片。压缩重复表述，保留匹配中心点的关键内容、条件和状态；为 select_for_match、来源编号和 JSON 结尾留出空间。",
        "max_output_tokens": max_tokens,
        "instruction": if governance {
            "重新核对原始候选与目标旧卡，update_memory 返回精炼后的完整正文，不能只返回增量；若无法安全融合，按原有决策规则处理，不伪造依据或省略核对。"
        } else {
            "只归纳一个具体知识点；必要时缩小主题范围并同步重新选择匹配来源和正文，不截断正文或只删除来源编号。证据不足时返回 skip_reason。"
        },
    }).to_string()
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
            let prompt_chars = prompt_memory.prompt.chars().count();
            let (update_min_chars, update_max_chars) =
                prompt_memory_revision_size_limits(prompt_chars);
            json!({
                "id": prompt_memory.id,
                "scope_key": prompt_memory.scope_key.as_str(),
                "status": prompt_memory.status.as_str(),
                "created_at": prompt_memory.created_at.to_rfc3339(),
                "updated_at": prompt_memory.updated_at.to_rfc3339(),
                "revision_no": prompt_memory.revision_no,
                "title": prompt_memory.title.as_str(),
                "prompt": prompt_memory.prompt.as_str(),
                "prompt_chars": prompt_chars,
                "oversized": prompt_chars >= PROMPT_MEMORY_SOFT_MAX_CHARS,
                "update_min_chars": update_min_chars,
                "update_max_chars": update_max_chars,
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
        "prompt_chars": candidate.prompt.trim().chars().count(),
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
