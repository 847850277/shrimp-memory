use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

pub(crate) const PROMPT_MEMORY_TARGET_MIN_CHARS: usize = 500;
pub(crate) const PROMPT_MEMORY_TARGET_MAX_CHARS: usize = 2_500;
pub(crate) const PROMPT_MEMORY_SOFT_MAX_CHARS: usize = 3_500;
// Count Unicode scalar values, not UTF-8 bytes. 4,500 leaves headroom for JSON
// and explanatory fields with typical mixed Chinese/English output; it is NOT
// a tokenizer-independent guarantee for 8,192 tokens. Aim for <=2,500 and keep
// the existing provider token cap/retry handling for unusual token densities.
// The same hard limit applies to new cards and complete body replacements.
pub(crate) const PROMPT_MEMORY_MAX_CHARS: usize = 4_500;

/// Oversized legacy cards may compress without the old 50% floor deadlocking.
/// At/above the soft limit, replacements must not continue growing either.
pub(crate) fn prompt_memory_revision_size_limits(old_chars: usize) -> (usize, usize) {
    let min_chars = old_chars
        .min(PROMPT_MEMORY_SOFT_MAX_CHARS)
        .div_ceil(2)
        .max(1);
    let max_chars = if old_chars >= PROMPT_MEMORY_SOFT_MAX_CHARS {
        old_chars.min(PROMPT_MEMORY_MAX_CHARS)
    } else {
        PROMPT_MEMORY_MAX_CHARS
    };
    (min_chars, max_chars)
}

#[derive(Debug, Serialize)]
pub(crate) struct PromptMemorySizeError {
    pub old_chars: Option<usize>,
    pub prompt_chars: usize,
    pub min_chars: usize,
    pub max_chars: usize,
}

impl std::fmt::Display for PromptMemorySizeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "prompt memory size rejected: prompt_chars={}, old_chars={:?}, permitted={}..={} chars; retain valid facts while compressing obsolete details",
            self.prompt_chars, self.old_chars, self.min_chars, self.max_chars)
    }
}

impl std::error::Error for PromptMemorySizeError {}

pub(crate) fn validate_prompt_memory_size(
    prompt: &str,
    old_chars: Option<usize>,
) -> Result<(), PromptMemorySizeError> {
    let prompt_chars = prompt.trim().chars().count();
    let (min_chars, max_chars) = old_chars
        .map(prompt_memory_revision_size_limits)
        .unwrap_or((1, PROMPT_MEMORY_MAX_CHARS));
    if !(min_chars..=max_chars).contains(&prompt_chars) {
        return Err(PromptMemorySizeError {
            old_chars,
            prompt_chars,
            min_chars,
            max_chars,
        });
    }
    Ok(())
}

/// 提示词记忆（知识点）对象。
///
/// 按话题组织完整、可持续原地更新的知识卡片。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct PromptMemory {
    /// 提示记忆主键。
    pub id: Uuid,
    /// 归属话题主键（关联 `memory_topics.id`）。
    pub topic_id: Option<Uuid>,
    /// 原地更新并发控制序号。
    pub revision_no: u32,
    /// 提示记忆作用域键。
    pub scope_key: String,
    /// 可选项目标识。
    pub project: Option<String>,
    /// 提示词标题。
    pub title: String,
    /// 提示词正文。
    pub prompt: String,
    /// 记录原因或摘要说明。
    pub rationale: Option<String>,
    /// 补充备注。
    pub remark: Option<String>,
    /// 生命周期状态，例如 active、deprecated、superseded、rejected。
    pub status: String,
    /// 失效时间；为空表示当前仍有效。
    pub invalid_at: Option<DateTime<Utc>>,
    /// 如果被新记忆替代，记录新提示记忆主键。
    pub superseded_by: Option<Uuid>,
    /// 扩展元数据。
    pub metadata: Value,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl PromptMemory {
    /// Produce a complete replacement and a bounded, non-recursive audit trail.
    /// Evidence-only merges keep the body and history unchanged.
    pub(crate) fn next_revision(
        &self,
        candidate: Option<&super::PromptMemoryCandidate>,
    ) -> anyhow::Result<Self> {
        let mut next = self.clone();
        if let Some(candidate) = candidate {
            anyhow::ensure!(self.project == candidate.project, "update project mismatch");
            anyhow::ensure!(
                !candidate.title.trim().is_empty() && !candidate.prompt.trim().is_empty(),
                "update_memory requires a non-empty complete title and prompt"
            );
            // Both storage backends recheck this under their revision lock.
            // Evidence-only merges and manual topic/lifecycle curation keep
            // legacy bodies unchanged and do not require a forced migration.
            validate_prompt_memory_size(&candidate.prompt, Some(self.prompt.chars().count()))?;
            let mut snapshot = serde_json::to_value(self)?;
            if let Some(metadata) = snapshot["metadata"].as_object_mut() {
                metadata.remove("history");
            }
            let mut history = self
                .metadata
                .get("history")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            history.push(snapshot);
            if history.len() > 20 {
                history.drain(..history.len() - 20);
            }
            if !next.metadata.is_object() {
                next.metadata = serde_json::json!({"original_metadata": self.metadata});
            }
            next.metadata["history"] = Value::Array(history);
            next.title = candidate.title.trim().to_owned();
            next.prompt = candidate.prompt.trim().to_owned();
            // Omitted explanatory text must never silently erase established context.
            next.rationale = candidate
                .rationale
                .clone()
                .or_else(|| self.rationale.clone());
            next.remark = candidate.remark.clone().or_else(|| self.remark.clone());
        }
        next.revision_no = self
            .revision_no
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("revision overflow"))?;
        next.updated_at = Utc::now();
        Ok(next)
    }
}
