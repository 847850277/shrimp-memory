use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

/// 自动提取出的提示记忆草稿。
///
/// 这个对象由后台 worker 生成，并直接转换成 `PromptMemory` 后以 `active` 状态写入
/// `prompt_memories`。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct PromptMemoryCandidate {
    /// 记录的确定性 ID，便于自动任务做幂等处理。
    pub id: Uuid,
    /// 建议写入的提示记忆作用域键。
    pub scope_key: String,
    /// 所属项目。
    pub project: Option<String>,
    /// 记忆标题。
    pub title: String,
    /// 记忆正文。
    pub prompt: String,
    /// 生成理由或摘要说明。
    pub rationale: Option<String>,
    /// 补充备注。
    pub remark: Option<String>,
    /// 参与生成记忆的 prompt_run ID。
    pub source_prompt_run_ids: Vec<Uuid>,
    /// 参与生成记忆的 prompt_run_tag ID。
    pub source_prompt_run_tag_ids: Vec<Uuid>,
    /// 生成器给出的置信度。
    pub confidence: Option<f32>,
    /// 扩展元数据。
    pub metadata: Value,
    /// Full selected originals for the existing governance call; never persisted.
    #[serde(skip)]
    pub source_documents: Vec<Value>,
    /// 生成时间。
    pub created_at: DateTime<Utc>,
}

impl PromptMemoryCandidate {
    pub(crate) fn write_content_id(&self) -> Uuid {
        let mut selection = self.metadata["selection"].clone();
        if let Some(object) = selection.as_object_mut() {
            object.remove("validation");
        }
        let content = serde_json::json!([
            self.id,
            self.title.trim(),
            self.prompt.trim(),
            self.rationale,
            self.remark,
            self.project,
            self.scope_key,
            self.source_prompt_run_ids,
            self.source_prompt_run_tag_ids,
            selection
        ]);
        Uuid::new_v5(&Uuid::NAMESPACE_OID, content.to_string().as_bytes())
    }

    /// A local validation receipt, not an independent model review.
    pub(crate) fn validate_for_write(
        &self,
        action: &str,
        target: Option<(Uuid, u32)>,
    ) -> anyhow::Result<()> {
        let Some(selection) = self.metadata.get("selection") else {
            anyhow::ensure!(
                self.metadata["source"] != "llm_pool_worker",
                "automatic memory candidate requires a checked source selection"
            );
            return Ok(());
        };
        let validation = &selection["validation"];
        anyhow::ensure!(
            validation["content_id"] == serde_json::json!(self.write_content_id())
                && validation["action"] == action
                && validation["target_id"] == serde_json::json!(target.map(|v| v.0))
                && validation["target_revision_no"] == serde_json::json!(target.map(|v| v.1)),
            "memory content, selected sources or target revision changed after validation"
        );
        Ok(())
    }
}
