use anyhow::Result;

use super::{
    digest::{
        PromptMemoryExtractJobConfig, PromptMemoryLifecycleJobConfig,
        PromptMemoryTopicConsolidateJobConfig, PromptMemoryTopicJobConfig, PromptRunDigestConfig,
        PromptRunDigestJobConfig,
    },
    dotenv::DotenvConfig,
    prompt_run_logging::PromptRunLogMode,
    storage::StorageConfig,
};

/// 应用运行时总配置。
///
/// 聚合服务基础配置、时间线存储配置和 digest 配置，
/// 是程序启动阶段的统一配置入口。
#[derive(Clone)]
pub struct AppConfig {
    /// 应用名称。
    pub app_name: String,
    /// 非空时保护 HTTP 写接口和通过 MCP 提交的人工治理操作。
    pub admin_token: Option<String>,
    pub mcp_read_only: bool,
    /// HTTP 服务监听地址。
    pub server_addr: String,
    /// 时间线存储后端配置。
    pub storage: StorageConfig,
    /// prompt_run 相关日志详细程度。
    pub prompt_run_log_mode: PromptRunLogMode,
    /// prompt_run 一句话摘要和标签生成配置。
    pub prompt_run_digest: PromptRunDigestConfig,
    /// prompt_run digest/tag 兜底任务配置。
    pub prompt_run_digest_jobs: PromptRunDigestJobConfig,
    /// prompt_memory 自动归纳任务配置。
    pub prompt_memory_extract_jobs: PromptMemoryExtractJobConfig,
    /// prompt_memory 生命周期治理任务配置。
    pub prompt_memory_lifecycle_jobs: PromptMemoryLifecycleJobConfig,
    pub prompt_memory_topic_jobs: PromptMemoryTopicJobConfig,
    pub prompt_memory_topic_consolidate_jobs: PromptMemoryTopicConsolidateJobConfig,
}

impl AppConfig {
    /// 从项目根目录的 `.env` 文件读取并构造应用配置。
    pub fn from_dotenv() -> Result<Self> {
        let mut source = DotenvConfig::from_optional_file(".env")?;
        source.inherit_runtime_settings(|key| std::env::var(key).ok());
        let prompt_run_log_mode = PromptRunLogMode::from_dotenv(&source)?;

        let prompt_run_digest = PromptRunDigestConfig::from_dotenv(&source, prompt_run_log_mode)?;
        let prompt_run_digest_jobs =
            PromptRunDigestJobConfig::from_dotenv(&source, prompt_run_digest.is_enabled())?;

        let storage = StorageConfig::from_dotenv(&source)?;
        let server_addr = source.read_optional("SERVER_ADDR").unwrap_or_else(|| {
            match &storage {
                StorageConfig::Sqlite(_) => "127.0.0.1:7879",
                _ => "0.0.0.0:7878",
            }
            .into()
        });

        let read_only = std::env::var("MCP_READ_ONLY")
            .ok()
            .or_else(|| source.read_optional("MCP_READ_ONLY"))
            .unwrap_or_else(|| "false".into());
        let mcp_read_only = read_only
            .parse::<bool>()
            .map_err(|_| anyhow::anyhow!("MCP_READ_ONLY must be true or false"))?;
        Ok(Self {
            mcp_read_only,
            app_name: source
                .read_optional("APP_NAME")
                .unwrap_or_else(|| "Shrimp Memory".to_string()),
            admin_token: admin_token(
                std::env::var("ADMIN_TOKEN").ok(),
                source.read_optional("ADMIN_TOKEN"),
            ),
            server_addr,
            storage,
            prompt_run_log_mode,
            prompt_run_digest,
            prompt_run_digest_jobs,
            prompt_memory_extract_jobs: PromptMemoryExtractJobConfig::from_dotenv(&source)?,
            prompt_memory_topic_jobs: PromptMemoryTopicJobConfig::from_dotenv(&source)?,
            prompt_memory_topic_consolidate_jobs:
                PromptMemoryTopicConsolidateJobConfig::from_dotenv(&source)?,
            prompt_memory_lifecycle_jobs: PromptMemoryLifecycleJobConfig::from_dotenv(&source)?,
        })
    }
}

fn admin_token(env: Option<String>, file: Option<String>) -> Option<String> {
    [env, file]
        .into_iter()
        .flatten()
        .map(|s| s.trim().to_owned())
        .find(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    #[test]
    fn admin_token_prefers_a_nonblank_override_and_is_optional() {
        use super::admin_token;
        assert_eq!(admin_token(None, None), None);
        assert_eq!(admin_token(None, Some(" ".into())), None);
        assert_eq!(
            admin_token(Some(" ".into()), Some(" file ".into())).as_deref(),
            Some("file")
        );
        assert_eq!(
            admin_token(Some(" override ".into()), Some("file".into())).as_deref(),
            Some("override")
        );
    }
}
