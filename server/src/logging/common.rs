use anyhow::Error;
use tracing_subscriber::EnvFilter;

/// 默认日志过滤规则。
const DEFAULT_LOG_FILTER: &str = "info,shrimp_memory_rs=debug";

/// 构造日志过滤器。
///
/// 优先读取环境变量中的 tracing 过滤配置；若未提供则回退到默认规则。
pub(crate) fn default_env_filter() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER))
}

/// 将错误链展开为单行字符串，便于结构化日志输出。
pub(crate) fn error_chain(error: &Error) -> String {
    error
        .chain()
        .map(|cause| cause.to_string())
        .collect::<Vec<_>>()
        .join(": ")
}
