use tracing::{debug, info};
use uuid::Uuid;

/// 记录 MySQL 时间线存储已成功连接。
pub(crate) fn mysql_connected() {
    info!("mysql timeline store connected");
}

/// 记录时间线存储建表或启动初始化完成。
pub(crate) fn timeline_bootstrap_completed() {
    info!("timeline store bootstrap completed");
}

/// 记录提示记忆写入完成。
pub(crate) fn prompt_memory_inserted(prompt_memory_id: Uuid) {
    debug!(%prompt_memory_id, "prompt memory inserted into timeline store");
}

/// 记录提示词执行记录写入完成。
#[allow(dead_code)]
pub(crate) fn prompt_run_inserted(prompt_run_id: Uuid) {
    debug!(%prompt_run_id, "prompt run inserted into timeline store");
}

/// 记录提示词执行记录 LLM digest 补写完成。
pub(crate) fn prompt_run_digest_updated(prompt_run_id: Uuid) {
    debug!(%prompt_run_id, "prompt run digest updated in timeline store");
}

/// 记录提示词执行记录分类标签幂等写入完成。
pub(crate) fn prompt_run_tag_upserted(prompt_run_tag_id: Uuid) {
    debug!(%prompt_run_tag_id, "prompt run tag upserted into timeline store");
}

/// 记录一次时间线查询已完成，并附带结果条数。
pub(crate) fn read_query_completed(query_kind: &str, row_count: usize) {
    debug!(query_kind, row_count, "timeline read query completed");
}
