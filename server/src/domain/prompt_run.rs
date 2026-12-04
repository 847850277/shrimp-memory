use bigdecimal::BigDecimal;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

/// 提示词执行记录对象。
///
/// 用于记录某次实际 request / response 交互，保留提示词输入、模型输出以及后续反馈，
/// 便于将“长期可复用提示记忆”和“一次性执行流水”分层存储。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct PromptRun {
    /// 执行记录主键。
    pub id: Uuid,
    /// 可选关联的提示记忆主键。
    pub prompt_memory_id: Option<Uuid>,
    /// 执行来源，例如 codex、mcp、idea。
    pub source: String,
    /// 可选会话标识。
    pub session_id: Option<String>,
    /// 可选项目标识。
    pub project: Option<String>,
    /// 实际发送给模型的请求内容。
    pub request_text: String,
    /// 模型返回的完整响应内容。
    pub response_text: Option<String>,
    /// 对响应内容的人工或系统摘要；启用 LLM digest 时会写入一句话上下文摘要。
    pub response_summary: Option<String>,
    /// 对本次交互效果的反馈。
    pub feedback: Option<String>,
    /// 执行结果，例如 success / failed / partial。
    pub outcome: Option<String>,
    /// 本轮请求开始到最终响应完成的总耗时，单位秒；包含工具执行和等待。
    #[serde(with = "bigdecimal::serde::json_num_option")]
    pub duration_seconds: Option<BigDecimal>,
    /// 扩展元数据，可包含 `prompt_run_digest` LLM 分类卡片。
    pub metadata: Value,
    /// 首次作为知识点来源完成绑定的时间。
    pub memory_extracted_at: Option<DateTime<Utc>>,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
}

impl PromptRun {
    /// DECIMAL(12,3) 能保存的最大秒数。
    pub(crate) fn max_duration_seconds() -> BigDecimal {
        BigDecimal::new(999_999_999_999_i64.into(), 3)
    }
}
