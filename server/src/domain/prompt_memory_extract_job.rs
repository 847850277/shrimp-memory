use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

/// prompt_memory 自动归纳候选池任务。
///
/// 这张 job 表记录的是“某一次候选池窗口”的处理状态，不写入 prompt_runs / prompt_run_tags。
/// 如果同一批 run 被 LLM 判断为暂不适合归纳，只跳过这个 pool_fingerprint；
/// 未来新增 run、提示词版本变化或窗口参数变化后，会形成新的 fingerprint 并重新评估。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct PromptMemoryExtractJob {
    pub id: Uuid,
    pub project: String,
    pub pool_fingerprint: String,
    pub pool_run_ids: Vec<Uuid>,
    /// 本次任务经匹配及治理后最终采用的来源；未成功或历史未知为 None。
    pub selected_run_ids: Option<Vec<Uuid>>,
    pub pool_start_created_at: DateTime<Utc>,
    pub pool_end_created_at: DateTime<Utc>,
    /// pending/running/succeeded/skipped/failed/dead。
    pub status: String,
    pub attempt_count: u32,
    pub max_attempts: u32,
    pub next_retry_at: DateTime<Utc>,
    pub locked_at: Option<DateTime<Utc>>,
    pub locked_by: Option<String>,
    pub skip_reason: Option<String>,
    pub last_error: Option<String>,
    pub result_prompt_memory_id: Option<Uuid>,
    pub result_type: Option<String>,
    pub metadata: Value,
    pub created_at: DateTime<Utc>,
}
