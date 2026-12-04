use tracing_subscriber::fmt;

use super::common::default_env_filter;

/// 初始化全局 tracing 日志。
///
/// 当前采用紧凑文本输出，并关闭 target 与时间前缀，便于本地开发时快速阅读。
pub(crate) fn init_logging() {
    fmt()
        .with_env_filter(default_env_filter())
        .with_target(false)
        .with_ansi(false)
        .without_time()
        .compact()
        .init();
}
