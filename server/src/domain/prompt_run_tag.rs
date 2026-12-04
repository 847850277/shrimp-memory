use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

/// 提示词执行记录的分类标签。
///
/// 一条 `PromptRun` 可以有多条标签，用于表达这次运行的意图、主题、阶段和决策状态。
/// 标签来源可以是规则、LLM、人工作业或系统任务，便于后续做召回和人工校准。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct PromptRunTag {
    /// 标签记录主键。
    pub id: Uuid,
    /// 被标记的提示词执行记录主键。
    pub prompt_run_id: Uuid,
    /// 分类时归属的提示记忆主键快照。
    pub prompt_memory_id: Option<Uuid>,
    /// 所属项目快照。
    pub project: Option<String>,
    /// 标签类型，例如 intent、area、topic、stage、decision_state、importance。
    pub tag_type: String,
    /// 归一化标签值，例如 debugging、mcp、tagging_strategy、implementation。
    pub tag_value: String,
    /// 面向展示的人类可读标签名。
    pub label: Option<String>,
    /// 标签来源，例如 rule、llm、human、system。
    pub source: String,
    /// 标签置信度，建议范围为 [0, 1]。
    pub confidence: Option<f32>,
    /// 标签生成依据。
    pub evidence: Option<String>,
    /// 标签状态，例如 active、rejected、superseded。
    pub status: String,
    /// 扩展元数据。
    pub metadata: Value,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
}
