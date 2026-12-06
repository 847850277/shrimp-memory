// `config/` 负责从 `.env` 读取并组装应用运行时配置。
// 这一层统一管理服务监听地址、时间线存储后端和 digest 相关配置对象。
mod app;
mod digest;
mod dotenv;
mod prompt_run_logging;
mod storage;

pub(crate) use app::AppConfig;
pub(crate) use digest::{
    LlmDigestConfig, LlmProvider, LlmRequestLimits, PromptMemoryExtractJobConfig,
    PromptMemoryLifecycleJobConfig, PromptMemoryTopicConsolidateJobConfig,
    PromptMemoryTopicJobConfig, PromptRunDigestConfig, PromptRunDigestJobConfig,
};
pub(crate) use prompt_run_logging::PromptRunLogMode;
#[cfg(test)]
pub(crate) use storage::SqliteConfig;
pub(crate) use storage::{MysqlConfig, StorageConfig};
