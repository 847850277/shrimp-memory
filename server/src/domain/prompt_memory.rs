use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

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
            let old_len = self.prompt.chars().count();
            let new_len = candidate.prompt.trim().chars().count();
            // Replacing an obsolete procedure can legitimately shorten a card.
            // This is an anomaly guard, not a semantic proof of fact retention.
            anyhow::ensure!(new_len * 100 >= old_len * 50,
                "update_memory rejected suspicious shrinkage; retain the old prerequisites and details");
            anyhow::ensure!(
                new_len <= 500_000,
                "update_memory body exceeds safety limit"
            );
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
