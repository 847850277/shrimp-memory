use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use super::{derive_topic_key_from_scope_key, normalize_topic_key};

/// 自动提取出的提示记忆草稿。
///
/// 这个对象由后台 worker 生成，并直接转换成 `PromptMemory` 后以 `active` 状态写入
/// `prompt_memories`。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct PromptMemoryCandidate {
    /// 记录的确定性 ID，便于自动任务做幂等处理。
    pub id: Uuid,
    /// 建议归属话题键（归一化后存入 `memory_topics.topic_key`）。
    pub topic_key: Option<String>,
    /// 建议归属话题名称（存入 `memory_topics.title`）。
    pub topic_title: Option<String>,
    /// 可选话题说明。
    pub topic_description: Option<String>,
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
    /// 适用环境：`local` / `staging` / `production` / `ci` / `general` / `unknown`。
    pub environment: Option<String>,
    /// 事实发生时间。
    pub fact_time: Option<DateTime<Utc>>,
    /// 验证状态。
    pub verification_status: String,
    /// 参与生成记忆的 prompt_run ID。
    pub source_prompt_run_ids: Vec<Uuid>,
    /// 参与生成记忆的 prompt_run_tag ID。
    pub source_prompt_run_tag_ids: Vec<Uuid>,
    /// 生成器给出的置信度。
    pub confidence: Option<f32>,
    /// 扩展元数据。
    pub metadata: Value,
    /// 生成时间。
    pub created_at: DateTime<Utc>,
}

impl PromptMemoryCandidate {
    pub(crate) fn normalized_topic_key(&self) -> String {
        self.topic_key
            .as_deref()
            .filter(|key| !key.trim().is_empty())
            .map(normalize_topic_key)
            .unwrap_or_else(|| derive_topic_key_from_scope_key(&self.scope_key))
    }
}
