use tracing::info;
use uuid::Uuid;

/// 记录 memory service 启动初始化开始。
pub(crate) fn bootstrap_started() {
    info!("memory service bootstrap started");
}

/// 记录 memory service 启动初始化完成。
pub(crate) fn bootstrap_completed() {
    info!("memory service bootstrap completed");
}

/// 记录提示记忆保存开始。
pub(crate) fn prompt_memory_save_started(prompt_memory_id: Uuid, scope_key: &str) {
    info!(%prompt_memory_id, scope_key, "prompt memory save started");
}

/// 记录提示记忆保存完成。
pub(crate) fn prompt_memory_save_completed(prompt_memory_id: Uuid) {
    info!(%prompt_memory_id, "prompt memory save completed");
}
