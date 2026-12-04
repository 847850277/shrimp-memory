use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use crate::domain::PromptMemoryCandidate;

/// 自动归纳候选池的处理结果（四态知识治理 + 初始创建 + 跳过）。
#[derive(Clone, Debug)]
pub(crate) enum PromptMemoryPoolExtraction {
    /// 创建首版知识点（独立话题或无相似知识点）。
    Create(PromptMemoryCandidate),
    /// 同一话题、同一配置/环境的事实发生演进，保存为新版本并保留旧版本正文。
    CreateVersion(PromptMemoryVersionCandidate),
    /// 同话题下不同环境、阶段或方面的并列知识点。
    CreateParallel(PromptMemoryParallelCandidate),
    /// 与已有知识点矛盾或证据不足以判定谁生效，保留双方供召回方大模型判断。
    CreateConflict(PromptMemoryConflictCandidate),
    /// 同一事实再次确认，仅向已有知识点追加来源关联，不改写旧正文。
    MergeIntoExisting(PromptMemoryMergeCandidate),
    /// 候选池或候选知识点被判定为不适合沉淀。
    Skip(PromptMemorySkipCandidate),
}

/// 生成演进新版本知识点。
#[derive(Clone, Debug)]
pub(crate) struct PromptMemoryVersionCandidate {
    pub candidate: PromptMemoryCandidate,
    pub target_prompt_memory_id: Uuid,
    pub reason: Option<String>,
    pub confidence: Option<f32>,
}

/// 生成同话题并列知识点。
#[derive(Clone, Debug)]
pub(crate) struct PromptMemoryParallelCandidate {
    pub candidate: PromptMemoryCandidate,
    pub related_prompt_memory_id: Option<Uuid>,
    pub reason: Option<String>,
    pub confidence: Option<f32>,
}

/// 生成冲突知识点记录。
#[derive(Clone, Debug)]
pub(crate) struct PromptMemoryConflictCandidate {
    pub candidate: PromptMemoryCandidate,
    pub target_prompt_memory_id: Uuid,
    pub reason: Option<String>,
    pub confidence: Option<f32>,
}

/// 合并到已有知识点时需要追加的来源信息。
#[derive(Clone, Debug)]
pub(crate) struct PromptMemoryMergeCandidate {
    pub prompt_memory_id: Uuid,
    pub source_prompt_run_ids: Vec<Uuid>,
    pub source_prompt_run_tag_ids: Vec<Uuid>,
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
    pub topic_key: Option<String>,
    pub topic_title: Option<String>,
    pub topic_description: Option<String>,
    pub title: Option<String>,
    pub prompt: Option<String>,
    pub rationale: Option<String>,
    pub remark: Option<String>,
    pub environment: Option<String>,
    pub verification_status: Option<String>,
    pub fact_time: Option<String>,
    pub scope_key: Option<String>,
    pub confidence: Option<f32>,
    #[serde(default, deserialize_with = "deserialize_optional_card_ids")]
    pub selected_card_ids: Option<Vec<usize>>,
    pub source_prompt_run_ids: Option<Vec<Uuid>>,
    pub source_prompt_run_tag_ids: Option<Vec<Uuid>>,
    pub merge_prompt_memory_id: Option<Uuid>,
    pub merge_reason: Option<String>,
    // 旧响应还可能附带 freeze_clusters。Serde 会忽略该字段，只保留跳过原因。
    pub skip_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct LlmPromptMemoryDedupResponse {
    pub decision: Option<String>,
    pub target_prompt_memory_id: Option<Uuid>,
    pub merge_prompt_memory_id: Option<Uuid>,
    pub reason: Option<String>,
    pub merge_reason: Option<String>,
    pub reject_reason: Option<String>,
    pub skip_reason: Option<String>,
    pub confidence: Option<f32>,
    pub version_change: Option<VersionChangeEvidence>,
}

/// 新版本必须指出同一具体对象的新旧事实；原文引用供服务端校验与审计。
#[derive(Debug, Deserialize, Serialize)]
pub(super) struct VersionChangeEvidence {
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub previous_fact: String,
    #[serde(default)]
    pub current_fact: String,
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
