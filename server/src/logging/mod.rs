// `logging/` 负责统一定义各层使用的日志入口。
// 这里按子系统拆分日志函数，避免在业务代码里散落原始 tracing 文案。
mod bootstrap;
mod common;
pub(crate) mod mcp;
pub(crate) mod service;
pub(crate) mod storage;

pub(crate) use bootstrap::init_logging;
