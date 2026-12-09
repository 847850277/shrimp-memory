use serde::{Deserialize, Deserializer};
use uuid::Uuid;

use crate::domain::PromptMemoryCandidate;

/// Topic → complete Memory: create, evidence merge, in-place update, or skip.
#[derive(Clone, Debug)]
pub(crate) enum PromptMemoryPoolExtraction {
    Create(PromptMemoryCandidate),
    UpdateMemory(PromptMemoryUpdateCandidate),
    MergeIntoExisting(PromptMemoryMergeCandidate),
    Skip(PromptMemorySkipCandidate),
}

#[derive(Clone, Debug)]
pub(crate) struct PromptMemoryUpdateCandidate {
    pub candidate: PromptMemoryCandidate,
    pub target_prompt_memory_id: Uuid,
    pub expected_revision_no: u32,
    pub reason: Option<String>,
    pub confidence: Option<f32>,
}

#[derive(Clone, Debug)]
pub(crate) struct PromptMemoryMergeCandidate {
    pub candidate: PromptMemoryCandidate,
    pub prompt_memory_id: Uuid,
    pub expected_revision_no: u32,
    pub reason: Option<String>,
    pub confidence: Option<f32>,
}

/// 跳过一批不适合沉淀长期记忆的候选池。
#[derive(Clone, Debug)]
pub(crate) struct PromptMemorySkipCandidate {
    pub reason: Option<String>,
}

/// prompt_memory 生命周期治理判断。
#[derive(Clone, Debug)]
pub(crate) struct PromptMemoryLifecycleDecision {
    pub decision: String,
    pub target_prompt_memory_id: Option<Uuid>,
    pub superseded_by_prompt_memory_id: Option<Uuid>,
    pub reason: Option<String>,
    pub confidence: Option<f32>,
}

#[derive(Debug, Deserialize)]
pub(super) struct LlmPromptMemoryPoolResponse {
    pub title: Option<String>,
    pub prompt: Option<String>,
    pub rationale: Option<String>,
    pub remark: Option<String>,
    pub scope_key: Option<String>,
    pub confidence: Option<f32>,
    #[serde(default, deserialize_with = "deserialize_optional_card_ids")]
    pub selected_card_ids: Option<Vec<usize>>,
    pub select_for_match: Option<SelectForMatch>,
    pub merge_prompt_memory_id: Option<Uuid>,
    // 旧响应还可能附带 freeze_clusters。Serde 会忽略该字段，只保留跳过原因。
    pub skip_reason: Option<String>,
}

/// The model checks the selected records against one center before summarizing.
#[derive(Debug, Deserialize)]
pub(super) struct SelectForMatch {
    pub center: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_card_ids")]
    pub matched_card_ids: Option<Vec<usize>>,
    pub reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct LlmPromptMemoryDedupResponse {
    #[serde(default, deserialize_with = "deserialize_optional_card_ids")]
    pub selected_card_ids: Option<Vec<usize>>,
    pub title: Option<String>,
    pub prompt: Option<String>,
    pub rationale: Option<String>,
    pub remark: Option<String>,
    pub decision: Option<String>,
    pub target_prompt_memory_id: Option<Uuid>,
    pub merge_prompt_memory_id: Option<Uuid>,
    pub reason: Option<String>,
    pub merge_reason: Option<String>,
    pub reject_reason: Option<String>,
    pub skip_reason: Option<String>,
    pub confidence: Option<f32>,
}

#[derive(Debug, Deserialize)]
pub(super) struct LlmPromptMemoryLifecycleResponse {
    pub decision: Option<String>,
    pub target_prompt_memory_id: Option<Uuid>,
    pub superseded_by_prompt_memory_id: Option<Uuid>,
    pub reason: Option<String>,
    pub confidence: Option<f32>,
}

fn deserialize_optional_card_ids<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Vec<usize>>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(value) = value else {
        return Ok(None);
    };
    let items = match value {
        serde_json::Value::Null => return Ok(None),
        serde_json::Value::Array(items) => items,
        serde_json::Value::Number(_) | serde_json::Value::String(_) => vec![value],
        _ => {
            return Err(serde::de::Error::custom(
                "selected_card_ids must be a number array",
            ));
        }
    };

    let mut card_ids = Vec::with_capacity(items.len());
    for item in items {
        let card_id = match item {
            serde_json::Value::Number(number) => {
                let value = number.as_u64().ok_or_else(|| {
                    serde::de::Error::custom("selected_card_ids must contain positive integers")
                })?;
                usize::try_from(value)
                    .map_err(|_| serde::de::Error::custom("selected_card_ids value is too large"))?
            }
            serde_json::Value::String(value) => value.trim().parse::<usize>().map_err(|_| {
                serde::de::Error::custom("selected_card_ids string value must be an integer")
            })?,
            _ => {
                return Err(serde::de::Error::custom(
                    "selected_card_ids must contain only numbers or numeric strings",
                ));
            }
        };
        card_ids.push(card_id);
    }

    Ok(Some(card_ids))
}
