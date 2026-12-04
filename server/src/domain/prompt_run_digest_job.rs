use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

/// prompt_run digest/tag 生成任务。
///
/// 这张 job 表不替代实时异步任务，而是给“写入成功但打标签失败/丢任务”的情况提供补漏和重试状态。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct PromptRunDigestJob {
    /// job 主键，按 prompt_run_id 确定性生成。
    pub id: Uuid,
    /// 需要生成 digest/tag 的 prompt_run。
    pub prompt_run_id: Uuid,
    /// prompt_run 归属项目快照，便于排查和批处理。
    pub project: Option<String>,
    /// prompt_run 归属长期记忆快照。
    pub prompt_memory_id: Option<Uuid>,
    /// pending/running/succeeded/failed/dead。
    pub status: String,
    /// 已尝试次数。进入 running 时递增。
    pub attempt_count: u32,
    /// 最大 job 级尝试次数；LLM 调用内部仍保留自己的短重试。
    pub max_attempts: u32,
    /// 下次允许被兜底 worker 认领的时间。
    pub next_retry_at: DateTime<Utc>,
    /// 当前租约开始时间，用于服务重启后回收 running 任务。
    pub locked_at: Option<DateTime<Utc>>,
    /// 当前处理该任务的 worker 标识。
    pub locked_by: Option<String>,
    /// 最近一次失败原因。
    pub last_error: Option<String>,
    /// 触发来源，例如 save_prompt_run 或 digest_backfill。
    pub generated_by: String,
    /// 扩展元数据。
    pub metadata: Value,
    /// job 创建时间。
    pub created_at: DateTime<Utc>,
}
