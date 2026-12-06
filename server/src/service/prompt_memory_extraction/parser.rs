use anyhow::{anyhow, ensure, Context, Result};

use super::{
    text::{compact_text, extract_json_object, normalize_scope_key, sanitize_card_references},
    types::{
        LlmPromptMemoryDedupResponse, LlmPromptMemoryLifecycleResponse,
        LlmPromptMemoryPoolResponse, PromptMemoryLifecycleDecision,
    },
};

pub(super) fn parse_prompt_memory_pool_response(
    content: &str,
) -> Result<LlmPromptMemoryPoolResponse> {
    let json_text = extract_json_object(content).ok_or_else(|| {
        anyhow!("prompt memory pool extraction response did not contain JSON object")
    })?;
    let mut memory: LlmPromptMemoryPoolResponse =
        serde_json::from_str(json_text).with_context(|| {
            format!(
                "failed to parse prompt memory pool extraction JSON: {}",
                compact_text(content, 500)
            )
        })?;

    memory.title = memory
        .title
        .map(|value| compact_text(&value, 120))
        .filter(|value| !value.is_empty());
    memory.prompt = memory
        .prompt
        .map(|value| super::text::collapse_whitespace(&value))
        .filter(|value| !value.is_empty());
    memory.rationale = memory
        .rationale
        .map(|value| sanitize_card_references(&value))
        .map(|value| compact_text(&value, 500))
        .filter(|value| !value.is_empty());
    memory.remark = memory
        .remark
        .map(|value| sanitize_card_references(&value))
        .map(|value| compact_text(&value, 300))
        .filter(|value| !value.is_empty());
    memory.scope_key = memory
        .scope_key
        .map(|value| normalize_scope_key(&value))
        .filter(|value| !value.is_empty());
    memory.confidence = memory
        .confidence
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(0.0, 1.0));
    memory.skip_reason = memory
        .skip_reason
        .map(|value| sanitize_card_references(&value))
        .map(|value| compact_text(&value, 300))
        .filter(|value| !value.is_empty());
    memory.merge_reason = memory
        .merge_reason
        .map(|value| sanitize_card_references(&value))
        .map(|value| compact_text(&value, 300))
        .filter(|value| !value.is_empty());
    ensure!(
        memory.merge_prompt_memory_id.is_none(),
        "prompt memory extraction must not decide merge; merge belongs to dedup step"
    );

    Ok(memory)
}

pub(super) fn parse_prompt_memory_dedup_response(
    content: &str,
) -> Result<LlmPromptMemoryDedupResponse> {
    let json_text = extract_json_object(content)
        .ok_or_else(|| anyhow!("prompt memory dedup response did not contain JSON object"))?;
    let mut decision: LlmPromptMemoryDedupResponse =
        serde_json::from_str(json_text).with_context(|| {
            format!(
                "failed to parse prompt memory dedup JSON: {}",
                compact_text(content, 500)
            )
        })?;

    decision.decision = decision
        .decision
        .map(|value| normalize_dedup_decision(&value))
        .filter(|value| !value.is_empty());
    decision.reason = decision
        .reason
        .map(|value| sanitize_card_references(&value))
        .map(|value| compact_text(&value, 300))
        .filter(|value| !value.is_empty());
    decision.merge_reason = decision
        .merge_reason
        .map(|value| sanitize_card_references(&value))
        .map(|value| compact_text(&value, 300))
        .filter(|value| !value.is_empty());
    decision.reject_reason = decision
        .reject_reason
        .map(|value| sanitize_card_references(&value))
        .map(|value| compact_text(&value, 300))
        .filter(|value| !value.is_empty());
    decision.skip_reason = decision
        .skip_reason
        .map(|value| sanitize_card_references(&value))
        .map(|value| compact_text(&value, 300))
        .filter(|value| !value.is_empty());
    decision.confidence = decision
        .confidence
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(0.0, 1.0));

    if decision.target_prompt_memory_id.is_none() {
        decision.target_prompt_memory_id = decision.merge_prompt_memory_id;
    }

    if decision.decision.is_none() {
        if decision.merge_prompt_memory_id.is_some() {
            decision.decision = Some("merge".to_string());
        } else if decision.reject_reason.is_some() || decision.skip_reason.is_some() {
            decision.decision = Some("reject".to_string());
        }
    }

    Ok(decision)
}

fn normalize_dedup_decision(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "skip" => "reject".into(),
        other => other.into(),
    }
}

pub(super) fn parse_prompt_memory_lifecycle_response(
    content: &str,
) -> Result<PromptMemoryLifecycleDecision> {
    let json_text = extract_json_object(content)
        .ok_or_else(|| anyhow!("prompt memory lifecycle response did not contain JSON object"))?;
    let mut decision: LlmPromptMemoryLifecycleResponse = serde_json::from_str(json_text)
        .with_context(|| {
            format!(
                "failed to parse prompt memory lifecycle JSON: {}",
                compact_text(content, 500)
            )
        })?;

    let decision_name = decision
        .decision
        .take()
        .map(|value| normalize_lifecycle_decision(&value))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "keep".to_string());
    ensure!(
        is_supported_lifecycle_decision(&decision_name),
        "unsupported prompt memory lifecycle decision: {}",
        decision_name
    );
    decision.reason = decision
        .reason
        .map(|value| sanitize_card_references(&value))
        .map(|value| compact_text(&value, 300))
        .filter(|value| !value.is_empty());
    decision.confidence = decision
        .confidence
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(0.0, 1.0));

    Ok(PromptMemoryLifecycleDecision {
        decision: decision_name,
        target_prompt_memory_id: decision.target_prompt_memory_id,
        superseded_by_prompt_memory_id: decision.superseded_by_prompt_memory_id,
        reason: decision.reason,
        confidence: decision.confidence,
    })
}

fn normalize_lifecycle_decision(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "no_action" | "none" | "unchanged" => "keep".to_string(),
        "merge" | "supersede" | "replace" | "supersede_existing" => {
            "supersede_existing".to_string()
        }
        "deprecate" | "deprecated" | "deprecate_existing" | "expire" | "invalidate"
        | "obsolete" => "deprecate_existing".to_string(),
        "supersede_candidate" | "candidate_superseded" => "supersede_candidate".to_string(),
        "duplicate" | "deduplicate" => "duplicate".to_string(),
        "conflict" => "conflict".to_string(),
        "complementary" | "complement" => "complementary".to_string(),
        other => other.to_string(),
    }
}

fn is_supported_lifecycle_decision(value: &str) -> bool {
    matches!(
        value,
        "keep"
            | "supersede_existing"
            | "deprecate_existing"
            | "supersede_candidate"
            | "duplicate"
            | "conflict"
            | "complementary"
    )
}
