use anyhow::{anyhow, ensure, Context, Result};

use super::{dotenv::DotenvConfig, prompt_run_logging::PromptRunLogMode};

const DEFAULT_LLM_MAX_TOKENS: u32 = 32_768;

/// prompt_run digest 生成配置。
///
/// digest 用于把一次 prompt_run 归纳为一句话摘要和少量结构化标签。
#[derive(Clone, Debug)]
pub enum PromptRunDigestConfig {
    /// 不生成 digest，主要用于本地开发或测试。
    Disabled,
    /// 使用 AI Ping OpenAI-compatible API 生成 digest。
    Aiping(LlmDigestConfig),
    /// 使用 Vertex AI 的 OpenAI-compatible API 和 Google Cloud API key。
    Vertex(LlmDigestConfig),
    /// 使用通用 Chat Completions 服务，可连接云端或本机模型。
    OpenAi(LlmDigestConfig),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LlmProvider {
    Aiping,
    Vertex,
    OpenAi,
}

impl LlmProvider {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Aiping => "aiping",
            Self::Vertex => "vertex",
            Self::OpenAi => "openai",
        }
    }

    /// Custom gateways may use signed query parameters. Keep them on the wire only.
    pub(crate) fn diagnostic_url(self, url: &str) -> &str {
        match self {
            Self::OpenAi => url.split(['?', '#']).next().unwrap_or(url),
            _ => url,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PromptRunDigestJobConfig {
    /// 是否启动兜底 job worker。默认跟随 digest backend：启用 LLM 时开启。
    pub enabled: bool,
    /// 定时扫描间隔。
    pub interval_seconds: u64,
    /// 每次扫描/认领的最大任务数。
    pub batch_size: u64,
    /// 新写入 run 的冷却时间，避免和实时异步任务抢同一条 run。
    pub grace_seconds: u64,
    /// running job 超过该租约时间后允许被兜底 worker 回收。
    pub lease_seconds: u64,
    /// job 级最大尝试次数；LLM provider 内部仍有自己的短重试。
    pub max_attempts: u32,
}

#[derive(Clone, Debug)]
pub struct PromptMemoryExtractJobConfig {
    /// 是否启动 prompt_memory 自动归纳 worker。
    pub enabled: bool,
    /// 每次唤醒后连续处理可认领的候选池。
    pub full_sweep: bool,
    /// 单容器最多同时推进的项目数；同一项目始终串行。
    pub concurrency: usize,
    /// 定时扫描间隔（秒）。
    pub interval_seconds: u64,
    /// 每轮从未提取 prompt_runs 中取出的候选池大小。
    pub pool_size: u64,
    /// LLM 选中主题簇时至少要绑定的 run 数。
    pub min_selected_runs: usize,
    /// worker 层最大尝试次数。
    pub max_attempts: u32,
    /// LLM 后端停用时，候选池下次允许认领的间隔。
    pub skip_ttl_seconds: u64,
    /// 记忆提炼和融合的输出预算，复用当前 provider 的 max tokens。
    pub max_tokens: u32,
    /// 可选单项目过滤器（用于聚焦处理指定项目）。
    pub project_filter: Option<String>,
}

/// Continuous review of the complete active project topic catalog.
#[derive(Clone, Debug)]
pub struct PromptMemoryTopicConsolidateJobConfig {
    pub enabled: bool,
    pub interval_seconds: u64,
    pub min_topics: usize,
}
impl Default for PromptMemoryTopicConsolidateJobConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_seconds: 120,
            min_topics: 2,
        }
    }
}
impl PromptMemoryTopicConsolidateJobConfig {
    pub(crate) fn from_dotenv(source: &DotenvConfig) -> Result<Self> {
        let defaults = Self::default();
        let result = Self {
            enabled: read_optional_bool(
                source,
                "PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_ENABLED",
                defaults.enabled,
            )?,
            interval_seconds: read_optional_u64(
                source,
                "PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_INTERVAL_SECONDS",
                defaults.interval_seconds,
            )?,
            min_topics: usize::try_from(read_optional_u64(
                source,
                "PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_MIN_TOPICS",
                defaults.min_topics as u64,
            )?)?,
        };
        ensure!(
            result.interval_seconds > 0,
            "PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_INTERVAL_SECONDS must be positive"
        );
        ensure!(
            result.min_topics > 0,
            "PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_MIN_TOPICS must be positive"
        );
        Ok(result)
    }
}

/// Independent classification of already extracted memory cards.
#[derive(Clone, Debug)]
pub struct PromptMemoryTopicJobConfig {
    pub enabled: bool,
    pub interval_seconds: u64,
    pub batch_size: u64,
}
impl Default for PromptMemoryTopicJobConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_seconds: 30,
            batch_size: 20,
        }
    }
}
impl PromptMemoryTopicJobConfig {
    pub(crate) fn from_dotenv(source: &DotenvConfig) -> Result<Self> {
        let defaults = Self::default();
        let result = Self {
            enabled: read_optional_bool(
                source,
                "PROMPT_MEMORY_TOPIC_JOB_ENABLED",
                defaults.enabled,
            )?,
            interval_seconds: read_optional_u64(
                source,
                "PROMPT_MEMORY_TOPIC_JOB_INTERVAL_SECONDS",
                defaults.interval_seconds,
            )?,
            batch_size: read_optional_u64(
                source,
                "PROMPT_MEMORY_TOPIC_JOB_BATCH_SIZE",
                defaults.batch_size,
            )?,
        };
        ensure!(
            result.interval_seconds > 0,
            "PROMPT_MEMORY_TOPIC_JOB_INTERVAL_SECONDS must be positive"
        );
        ensure!(
            (1..=100).contains(&result.batch_size),
            "PROMPT_MEMORY_TOPIC_JOB_BATCH_SIZE must be between 1 and 100"
        );
        Ok(result)
    }
}

#[derive(Clone, Debug)]
pub struct PromptMemoryLifecycleJobConfig {
    /// 是否启动 prompt_memory 生命周期治理 worker。
    pub enabled: bool,
    /// 定时扫描间隔。
    pub interval_seconds: u64,
    /// 每轮最多扫描多少个存在 active prompt_memories 的项目。
    pub project_scan_limit: u64,
    /// 每个项目最多加载多少条 active prompt_memories。
    pub memory_scan_limit: u64,
    /// 每条候选记忆最多送入多少条相似 active prompt_memories 做治理判断。
    pub similar_memory_limit: usize,
    /// worker 层最大尝试次数。
    pub max_attempts: u32,
    /// 生命周期治理 LLM 输出 token 上限，复用当前 provider 的 max tokens。
    pub max_tokens: u32,
    /// 只有达到该置信度才会自动写入 superseded/invalid_at。
    pub confidence_threshold: f32,
}

#[derive(Clone)]
pub struct LlmDigestConfig {
    pub provider: LlmProvider,
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub max_tokens: u32,
    pub temperature: f32,
    pub timeout_seconds: u64,
    pub log_mode: PromptRunLogMode,
    pub request_limits: LlmRequestLimits,
}

#[derive(Clone, Copy, Debug)]
pub struct LlmRequestLimits {
    pub max_rpm: u32,
    pub max_concurrency: usize,
}

impl Default for LlmRequestLimits {
    fn default() -> Self {
        Self {
            max_rpm: 20,
            max_concurrency: 1,
        }
    }
}

impl LlmRequestLimits {
    fn from_dotenv(source: &DotenvConfig) -> Result<Self> {
        let defaults = Self::default();
        let max_rpm = read_optional_u32(source, "LLM_MAX_RPM", defaults.max_rpm)?;
        let max_concurrency =
            read_optional_usize(source, "LLM_MAX_CONCURRENCY", defaults.max_concurrency)?;
        ensure!(max_rpm > 0, "LLM_MAX_RPM must be positive");
        ensure!(
            (1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&max_concurrency),
            "LLM_MAX_CONCURRENCY is outside the supported semaphore range"
        );
        Ok(Self {
            max_rpm,
            max_concurrency,
        })
    }
}

impl std::fmt::Debug for LlmDigestConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmDigestConfig")
            .field("provider", &self.provider)
            .field("api_key", &"[redacted]")
            .field("base_url", &self.provider.diagnostic_url(&self.base_url))
            .field("model", &self.model)
            .field("max_tokens", &self.max_tokens)
            .field("temperature", &self.temperature)
            .field("timeout_seconds", &self.timeout_seconds)
            .field("log_mode", &self.log_mode)
            .field("request_limits", &self.request_limits)
            .finish()
    }
}

impl PromptRunDigestConfig {
    pub(crate) fn from_dotenv(
        source: &DotenvConfig,
        prompt_run_log_mode: PromptRunLogMode,
    ) -> Result<Self> {
        match digest_backend(source).as_str() {
            "disabled" | "none" | "off" => Ok(Self::Disabled),
            "openai" => {
                let model = openai_setting(source, "MODEL")
                    .context("OPENAI_MODEL is required when PROMPT_RUN_DIGEST_BACKEND=openai")?;
                let base = openai_setting(source, "BASE_URL")
                    .unwrap_or_else(|| "https://api.openai.com/v1".into());
                let url = parse_openai_base_url(&base)?;
                let api_key = openai_setting(source, "API_KEY").unwrap_or_default();
                ensure!(
                    !api_key.is_empty() || is_local_openai_host(&url),
                    "OPENAI_API_KEY is required for a remote OPENAI_BASE_URL"
                );
                let temperature = openai_number(source, "TEMPERATURE", 0.1_f32)?;
                ensure!(
                    (0.0..=2.0).contains(&temperature),
                    "OPENAI_TEMPERATURE must be between 0 and 2"
                );
                let timeout_seconds = openai_number(source, "TIMEOUT_SECONDS", 120_u64)?;
                ensure!(
                    timeout_seconds > 0,
                    "OPENAI_TIMEOUT_SECONDS must be positive"
                );
                Ok(Self::OpenAi(LlmDigestConfig {
                    provider: LlmProvider::OpenAi,
                    api_key,
                    base_url: url.into(),
                    model,
                    max_tokens: openai_max_tokens(source)?,
                    temperature,
                    timeout_seconds,
                    log_mode: prompt_run_log_mode,
                    request_limits: LlmRequestLimits::from_dotenv(source)?,
                }))
            }
            "aiping" => {
                let model = normalize_aiping_llm_model(
                    source
                        .read_optional("AIPING_LLM_MODEL")
                        .unwrap_or_else(|| "DeepSeek-V4-Flash".to_string()),
                );
                let max_tokens = read_llm_max_tokens(source, DEFAULT_LLM_MAX_TOKENS)?;
                Ok(Self::Aiping(LlmDigestConfig {
                    provider: LlmProvider::Aiping,
                    api_key: source.read_required("AIPING_API_KEY").context(
                        "AIPING_API_KEY is required when PROMPT_RUN_DIGEST_BACKEND=aiping",
                    )?,
                    base_url: source
                        .read_optional("AIPING_LLM_BASE_URL")
                        .unwrap_or_else(|| "https://aiping.cn/api".to_string()),
                    model,
                    max_tokens,
                    temperature: read_optional_f32(source, "AIPING_LLM_TEMPERATURE", 0.1)?,
                    timeout_seconds: read_optional_u64(source, "AIPING_LLM_TIMEOUT_SECONDS", 360)?,
                    log_mode: prompt_run_log_mode,
                    request_limits: LlmRequestLimits::from_dotenv(source)?,
                }))
            }
            "vertex" => {
                let project = read_vertex_required(source, "VERTEX_PROJECT_ID")?;
                let location = source
                    .read_optional("VERTEX_LOCATION")
                    .unwrap_or_else(|| "global".to_string())
                    .trim()
                    .to_string();
                validate_vertex_resource_segment("VERTEX_PROJECT_ID", &project)?;
                validate_vertex_resource_segment("VERTEX_LOCATION", &location)?;
                let model =
                    normalize_vertex_llm_model(read_vertex_required(source, "VERTEX_LLM_MODEL")?)?;
                let max_tokens = read_optional_u32(source, "VERTEX_LLM_MAX_TOKENS", DEFAULT_LLM_MAX_TOKENS)?;
                let timeout_seconds = read_optional_u64(source, "VERTEX_LLM_TIMEOUT_SECONDS", 120)?;
                ensure!(max_tokens > 0, "VERTEX_LLM_MAX_TOKENS must be positive");
                ensure!(
                    timeout_seconds > 0,
                    "VERTEX_LLM_TIMEOUT_SECONDS must be positive"
                );
                let temperature = read_optional_f32(source, "VERTEX_LLM_TEMPERATURE", 0.1)?;
                ensure!(
                    temperature.is_finite() && (0.0..=2.0).contains(&temperature),
                    "VERTEX_LLM_TEMPERATURE must be between 0 and 2"
                );
                let host = if location == "global" {
                    "aiplatform.googleapis.com".to_string()
                } else {
                    format!("{location}-aiplatform.googleapis.com")
                };
                Ok(Self::Vertex(LlmDigestConfig {
                    provider: LlmProvider::Vertex,
                    api_key: read_vertex_required(source, "VERTEX_API_KEY")?,
                    base_url: format!(
                        "https://{host}/v1/projects/{project}/locations/{location}/endpoints/openapi"
                    ),
                    model,
                    max_tokens,
                    temperature,
                    timeout_seconds,
                    log_mode: prompt_run_log_mode,
                    request_limits: LlmRequestLimits::from_dotenv(source)?,
                }))
            }
            other => Err(anyhow!("unsupported prompt run digest backend: {other}")),
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.llm_config().is_some()
    }

    pub(crate) fn llm_config(&self) -> Option<&LlmDigestConfig> {
        match self {
            Self::Disabled => None,
            Self::OpenAi(llm) | Self::Aiping(llm) | Self::Vertex(llm) => Some(llm),
        }
    }
}

impl LlmDigestConfig {
    pub(crate) fn chat_completions_url(&self) -> Result<String> {
        let base = self.base_url.trim_end_matches('/');
        match self.provider {
            LlmProvider::Vertex => Ok(format!("{base}/chat/completions")),
            LlmProvider::Aiping => Ok(format!("{base}/v1/chat/completions")),
            LlmProvider::OpenAi => {
                let mut url = parse_openai_base_url(&self.base_url)?;
                let path = url.path().trim_end_matches('/');
                let endpoint = if path.is_empty() {
                    "/v1/chat/completions".to_owned()
                } else if path.ends_with("/chat/completions") {
                    path.to_owned()
                } else {
                    format!("{path}/chat/completions")
                };
                url.set_path(&endpoint);
                Ok(url.into())
            }
        }
    }
}

fn digest_backend(source: &DotenvConfig) -> String {
    let backend = source
        .read_optional("PROMPT_RUN_DIGEST_BACKEND")
        .unwrap_or_else(|| "disabled".into())
        .trim()
        .to_ascii_lowercase();
    match backend.as_str() {
        "openai-compatible" | "openai_compatible" => "openai".into(),
        _ => backend,
    }
}

fn openai_setting(source: &DotenvConfig, suffix: &str) -> Option<String> {
    [format!("OPENAI_{suffix}"), format!("OPENAI_LLM_{suffix}")]
        .iter()
        .filter_map(|key| source.read_optional(key))
        .map(|value| value.trim().to_owned())
        .find(|value| !value.is_empty())
}

fn openai_number<T: std::str::FromStr>(
    source: &DotenvConfig,
    suffix: &str,
    default: T,
) -> Result<T> {
    match openai_setting(source, suffix) {
        Some(value) => value
            .parse()
            .map_err(|_| anyhow!("invalid number for OPENAI_{suffix}")),
        None => Ok(default),
    }
}

fn openai_max_tokens(source: &DotenvConfig) -> Result<u32> {
    let tokens = openai_number(source, "MAX_TOKENS", DEFAULT_LLM_MAX_TOKENS)?;
    ensure!(tokens > 0, "OPENAI_MAX_TOKENS must be positive");
    Ok(tokens)
}

fn parse_openai_base_url(base: &str) -> Result<reqwest::Url> {
    const INVALID: &str = "OPENAI_BASE_URL must be an absolute http:// or https:// URL with a host";
    let url = reqwest::Url::parse(base).context(INVALID)?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && base
                .split_once("://")
                .is_some_and(|(scheme, rest)| scheme.eq_ignore_ascii_case(url.scheme())
                    && !rest.starts_with(['/', '\\'])),
        INVALID
    );
    // reqwest converts URL userinfo to Basic authentication, including on keyless local requests.
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "OPENAI_BASE_URL must not include user credentials; use OPENAI_API_KEY"
    );
    Ok(url)
}

fn is_local_openai_host(url: &reqwest::Url) -> bool {
    let host = url.host_str().unwrap_or_default().trim_end_matches('.');
    matches!(
        host,
        "localhost" | "host.docker.internal" | "host.containers.internal"
    ) || host.ends_with(".localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn read_vertex_required(source: &DotenvConfig, key: &str) -> Result<String> {
    let value = source.read_required(key)?.trim().to_string();
    ensure!(
        !value.is_empty(),
        "{key} must not be empty when PROMPT_RUN_DIGEST_BACKEND=vertex"
    );
    Ok(value)
}

fn normalize_vertex_llm_model(model: String) -> Result<String> {
    let (publisher, model_id) = model.split_once('/').unwrap_or_else(|| {
        let publisher = if model.starts_with("deepseek-") {
            "deepseek-ai"
        } else {
            "google"
        };
        (publisher, model.as_str())
    });
    let supported = match publisher {
        "google" => model_id.starts_with("gemini-"),
        "deepseek-ai" => model_id.starts_with("deepseek-") && model_id.ends_with("-maas"),
        _ => false,
    };
    ensure!(
        supported
            && model_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c)),
        "VERTEX_LLM_MODEL must be a Gemini model ID (google/ optional) or a DeepSeek MaaS model ID (deepseek-ai/ optional)"
    );
    Ok(format!("{publisher}/{model_id}"))
}

fn validate_vertex_resource_segment(name: &str, value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'),
        "{name} must contain only lowercase letters, digits and hyphens"
    );
    Ok(())
}

impl PromptRunDigestJobConfig {
    pub(crate) fn from_dotenv(source: &DotenvConfig, digest_enabled: bool) -> Result<Self> {
        Ok(Self {
            enabled: read_optional_bool(source, "PROMPT_RUN_DIGEST_JOB_ENABLED", digest_enabled)?,
            interval_seconds: read_optional_u64(
                source,
                "PROMPT_RUN_DIGEST_JOB_INTERVAL_SECONDS",
                60,
            )?,
            batch_size: read_optional_u64(source, "PROMPT_RUN_DIGEST_JOB_BATCH_SIZE", 20)?,
            grace_seconds: read_optional_u64(source, "PROMPT_RUN_DIGEST_JOB_GRACE_SECONDS", 120)?,
            lease_seconds: read_optional_u64(source, "PROMPT_RUN_DIGEST_JOB_LEASE_SECONDS", 600)?,
            max_attempts: read_optional_u32(source, "PROMPT_RUN_DIGEST_JOB_MAX_ATTEMPTS", 6)?,
        })
    }
}

impl PromptMemoryExtractJobConfig {
    pub(crate) fn from_dotenv(source: &DotenvConfig) -> Result<Self> {
        let mut config = Self::default();
        config.enabled =
            read_optional_bool(source, "PROMPT_MEMORY_EXTRACT_JOB_ENABLED", config.enabled)?;
        config.full_sweep = read_optional_bool(
            source,
            "PROMPT_MEMORY_EXTRACT_JOB_FULL_SWEEP",
            config.full_sweep,
        )?;
        // Malformed opt-in concurrency falls back to serial execution.
        config.concurrency = read_optional_usize(
            source,
            "PROMPT_MEMORY_EXTRACT_CONCURRENCY",
            config.concurrency,
        )
        .unwrap_or(config.concurrency)
        .clamp(1, 16);
        config.interval_seconds = read_optional_u64(
            source,
            "PROMPT_MEMORY_EXTRACT_JOB_INTERVAL_SECONDS",
            config.interval_seconds,
        )?;
        config.pool_size = read_optional_u64(
            source,
            "PROMPT_MEMORY_EXTRACT_JOB_POOL_SIZE",
            config.pool_size,
        )?;
        config.skip_ttl_seconds = read_optional_u64(
            source,
            "PROMPT_MEMORY_EXTRACT_JOB_SKIP_TTL_SECONDS",
            config.skip_ttl_seconds,
        )?;
        config.max_tokens = read_llm_max_tokens(source, config.max_tokens)?;
        config.project_filter = source
            .read_optional("PROMPT_MEMORY_EXTRACT_JOB_PROJECT_FILTER")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        Ok(config)
    }
}

impl PromptMemoryLifecycleJobConfig {
    pub(crate) fn from_dotenv(source: &DotenvConfig) -> Result<Self> {
        let mut config = Self::default();
        config.enabled = read_optional_bool(
            source,
            "PROMPT_MEMORY_LIFECYCLE_JOB_ENABLED",
            config.enabled,
        )?;
        config.interval_seconds = read_optional_u64(
            source,
            "PROMPT_MEMORY_LIFECYCLE_JOB_INTERVAL_SECONDS",
            config.interval_seconds,
        )?;
        config.project_scan_limit = read_optional_u64(
            source,
            "PROMPT_MEMORY_LIFECYCLE_JOB_PROJECT_SCAN_LIMIT",
            config.project_scan_limit,
        )?;
        config.memory_scan_limit = read_optional_u64(
            source,
            "PROMPT_MEMORY_LIFECYCLE_JOB_MEMORY_SCAN_LIMIT",
            config.memory_scan_limit,
        )?;
        config.similar_memory_limit = read_optional_usize(
            source,
            "PROMPT_MEMORY_LIFECYCLE_JOB_SIMILAR_MEMORY_LIMIT",
            config.similar_memory_limit,
        )?;
        config.max_attempts = read_optional_u32(
            source,
            "PROMPT_MEMORY_LIFECYCLE_JOB_MAX_ATTEMPTS",
            config.max_attempts,
        )?;
        config.max_tokens = read_llm_max_tokens(source, config.max_tokens)?;
        config.confidence_threshold = read_optional_f32(
            source,
            "PROMPT_MEMORY_LIFECYCLE_JOB_CONFIDENCE_THRESHOLD",
            config.confidence_threshold,
        )?;
        Ok(config)
    }
}

impl Default for PromptMemoryExtractJobConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            full_sweep: false,
            concurrency: 1,
            interval_seconds: 600,
            pool_size: 16,
            min_selected_runs: 3,
            max_attempts: 6,
            skip_ttl_seconds: 86_400,
            max_tokens: DEFAULT_LLM_MAX_TOKENS,
            project_filter: None,
        }
    }
}

impl Default for PromptMemoryLifecycleJobConfig {
    fn default() -> Self {
        Self {
            // 新架构下保留历史版本与冲突供召回方大模型判断，默认停用自动判失效 worker。
            enabled: false,
            interval_seconds: 1800,
            project_scan_limit: 16,
            memory_scan_limit: 50,
            similar_memory_limit: 8,
            max_attempts: 6,
            max_tokens: 512,
            confidence_threshold: 0.9,
        }
    }
}

fn read_optional_u32(source: &DotenvConfig, key: &str, default: u32) -> Result<u32> {
    source
        .read_optional(key)
        .map(|value| {
            value
                .parse::<u32>()
                .with_context(|| format!("{key} must be an unsigned integer"))
        })
        .transpose()
        .map(|value| value.unwrap_or(default))
}

fn read_optional_usize(source: &DotenvConfig, key: &str, default: usize) -> Result<usize> {
    source
        .read_optional(key)
        .map(|value| {
            value
                .parse::<usize>()
                .with_context(|| format!("{key} must be an unsigned integer"))
        })
        .transpose()
        .map(|value| value.unwrap_or(default))
}

fn read_optional_u64(source: &DotenvConfig, key: &str, default: u64) -> Result<u64> {
    source
        .read_optional(key)
        .map(|value| {
            value
                .parse::<u64>()
                .with_context(|| format!("{key} must be an unsigned integer"))
        })
        .transpose()
        .map(|value| value.unwrap_or(default))
}

fn read_optional_f32(source: &DotenvConfig, key: &str, default: f32) -> Result<f32> {
    source
        .read_optional(key)
        .map(|value| {
            value
                .parse::<f32>()
                .with_context(|| format!("{key} must be a number"))
        })
        .transpose()
        .map(|value| value.unwrap_or(default))
}

fn read_optional_bool(source: &DotenvConfig, key: &str, default: bool) -> Result<bool> {
    source
        .read_optional(key)
        .map(|value| match value.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "y" | "on" => Ok(true),
            "false" | "0" | "no" | "n" | "off" => Ok(false),
            other => Err(anyhow!("{key} must be a boolean, got {other}")),
        })
        .transpose()
        .map(|value| value.unwrap_or(default))
}

fn normalize_aiping_llm_model(model: String) -> String {
    let trimmed = model.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "deepseek-ai/deepseek-v4-flash" | "deepseek-v4-flash" | "deepseek_v4_flash" => {
            "DeepSeek-V4-Flash".to_string()
        }
        _ => trimmed.to_string(),
    }
}

fn read_llm_max_tokens(source: &DotenvConfig, default: u32) -> Result<u32> {
    let backend = digest_backend(source);
    if backend == "openai" {
        return openai_max_tokens(source);
    }
    let key = match backend.as_str() {
        "vertex" => "VERTEX_LLM_MAX_TOKENS",
        "aiping" => "AIPING_LLM_MAX_TOKENS",
        _ => return Ok(default),
    };
    let max_tokens = read_optional_u32(source, key, DEFAULT_LLM_MAX_TOKENS)?;
    ensure!(max_tokens > 0, "{key} must be positive");
    Ok(max_tokens)
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;

    static DOTENV_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn consolidation_defaults_and_overrides_are_independent() {
        let defaults =
            PromptMemoryTopicConsolidateJobConfig::from_dotenv(&dotenv_from("")).unwrap();
        assert!(defaults.enabled);
        assert_eq!((defaults.interval_seconds, defaults.min_topics), (120, 2));
        let mut source = dotenv_from("PROMPT_MEMORY_TOPIC_JOB_ENABLED=false");
        source.inherit_runtime_settings(|key| match key {
            "PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_ENABLED" => Some("false".into()),
            "PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_INTERVAL_SECONDS" => Some("240".into()),
            "PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_MIN_TOPICS" => Some("3".into()),
            _ => None,
        });
        let config = PromptMemoryTopicConsolidateJobConfig::from_dotenv(&source).unwrap();
        assert!(!config.enabled);
        assert_eq!((config.interval_seconds, config.min_topics), (240, 3));
        for raw in [
            "PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_ENABLED=maybe",
            "PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_INTERVAL_SECONDS=0",
            "PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_MIN_TOPICS=0",
            "PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_MIN_TOPICS=-1",
        ] {
            assert!(PromptMemoryTopicConsolidateJobConfig::from_dotenv(&dotenv_from(raw)).is_err());
        }
    }

    #[test]
    fn topic_job_defaults_environment_and_bounds_are_independent_of_extraction() {
        let defaults = PromptMemoryTopicJobConfig::from_dotenv(&dotenv_from("")).unwrap();
        assert!(defaults.enabled);
        assert_eq!(defaults.interval_seconds, 30);
        assert_eq!(defaults.batch_size, 20);
        let mut source = dotenv_from("PROMPT_MEMORY_EXTRACT_JOB_ENABLED=false");
        source.inherit_runtime_settings(|key| match key {
            "PROMPT_MEMORY_TOPIC_JOB_ENABLED" => Some("true".into()),
            "PROMPT_MEMORY_TOPIC_JOB_INTERVAL_SECONDS" => Some("30".into()),
            "PROMPT_MEMORY_TOPIC_JOB_BATCH_SIZE" => Some("1".into()),
            _ => None,
        });
        let config = PromptMemoryTopicJobConfig::from_dotenv(&source).unwrap();
        assert!(config.enabled);
        assert_eq!((config.interval_seconds, config.batch_size), (30, 1));
        for raw in [
            "PROMPT_MEMORY_TOPIC_JOB_INTERVAL_SECONDS=0",
            "PROMPT_MEMORY_TOPIC_JOB_BATCH_SIZE=0",
            "PROMPT_MEMORY_TOPIC_JOB_BATCH_SIZE=101",
            "PROMPT_MEMORY_TOPIC_JOB_ENABLED=maybe",
        ] {
            assert!(PromptMemoryTopicJobConfig::from_dotenv(&dotenv_from(raw)).is_err());
        }
    }

    #[test]
    fn prompt_memory_extract_concurrency_defaults_parses_and_bounds_values() {
        assert_eq!(PromptMemoryExtractJobConfig::default().concurrency, 1);
        for (value, expected) in [
            (None, 1),
            (Some("1"), 1),
            (Some("2"), 2),
            (Some("3"), 3),
            (Some("16"), 16),
            (Some("0"), 1),
            (Some("17"), 16),
            (Some("9999"), 16),
            (Some("-1"), 1),
            (Some("invalid"), 1),
            (Some("2.5"), 1),
            (Some("999999999999999999999999999999999999999"), 1),
            (Some(""), 1),
        ] {
            let content = value
                .map(|v| format!("PROMPT_MEMORY_EXTRACT_CONCURRENCY={v}\n"))
                .unwrap_or_default();
            let config = PromptMemoryExtractJobConfig::from_dotenv(&dotenv_from(&content))
                .expect("load extract concurrency");
            assert_eq!(config.concurrency, expected, "{value:?}");
        }
    }

    #[test]
    fn llm_request_limits_read_dotenv_and_validate_capacity() {
        let defaults = LlmRequestLimits::from_dotenv(&dotenv_from("")).unwrap();
        assert_eq!((defaults.max_rpm, defaults.max_concurrency), (20, 1));
        let source = dotenv_from(
            "PROMPT_RUN_DIGEST_BACKEND=aiping\nAIPING_API_KEY=test\nLLM_MAX_RPM=60\nLLM_MAX_CONCURRENCY=2",
        );
        let PromptRunDigestConfig::Aiping(llm) =
            PromptRunDigestConfig::from_dotenv(&source, PromptRunLogMode::Compact).unwrap()
        else {
            panic!("expected configured provider");
        };
        assert_eq!(
            (
                llm.request_limits.max_rpm,
                llm.request_limits.max_concurrency
            ),
            (60, 2)
        );
        for invalid in ["LLM_MAX_RPM=0", "LLM_MAX_CONCURRENCY=0", "LLM_MAX_RPM=-1"] {
            assert!(LlmRequestLimits::from_dotenv(&dotenv_from(invalid)).is_err());
        }
    }

    #[test]
    fn prompt_memory_extract_config_uses_aiping_llm_max_tokens() {
        let source = dotenv_from("PROMPT_RUN_DIGEST_BACKEND=aiping\nAIPING_LLM_MAX_TOKENS=4096\n");

        let config = PromptMemoryExtractJobConfig::from_dotenv(&source).expect("load config");

        assert_eq!(config.max_tokens, 4_096);
    }

    #[test]
    fn existing_provider_token_settings_share_defaults_and_accept_larger_overrides() {
        for (backend, key) in [("vertex", "VERTEX_LLM_MAX_TOKENS"), ("openai", "OPENAI_MAX_TOKENS"), ("aiping", "AIPING_LLM_MAX_TOKENS")] {
            for value in [None, Some(4096), Some(65536)] {
                let setting = value.map(|n| format!("{key}={n}\n")).unwrap_or_default();
                let source = dotenv_from(&format!("PROMPT_RUN_DIGEST_BACKEND={backend}\n{setting}"));
                let expected = value.unwrap_or(32768);
                assert_eq!(read_llm_max_tokens(&source, 512).unwrap(), expected);
                assert_eq!(PromptMemoryExtractJobConfig::from_dotenv(&source).unwrap().max_tokens, expected);
            }
            for invalid in ["0", "-1", "not-a-number"] {
                let source = dotenv_from(&format!("PROMPT_RUN_DIGEST_BACKEND={backend}\n{key}={invalid}\n"));
                assert!(PromptMemoryExtractJobConfig::from_dotenv(&source).is_err());
            }
        }
    }

    #[test]
    fn prompt_memory_extract_config_reads_skip_ttl() {
        let source = dotenv_from("PROMPT_MEMORY_EXTRACT_JOB_SKIP_TTL_SECONDS=3600\n");

        let config = PromptMemoryExtractJobConfig::from_dotenv(&source).expect("load config");

        assert_eq!(config.skip_ttl_seconds, 3_600);
        assert!(!config.full_sweep);
    }

    #[test]
    fn prompt_memory_extract_config_reads_ab_replay_settings_and_disables_lifecycle_by_default() {
        let source = dotenv_from(
            "\
PROMPT_MEMORY_EXTRACT_JOB_ENABLED=true
PROMPT_MEMORY_EXTRACT_JOB_FULL_SWEEP=true
PROMPT_MEMORY_EXTRACT_JOB_INTERVAL_SECONDS=15
PROMPT_MEMORY_EXTRACT_JOB_POOL_SIZE=24
PROMPT_MEMORY_EXTRACT_JOB_PROJECT_FILTER=shrimp-memory
",
        );

        let extract = PromptMemoryExtractJobConfig::from_dotenv(&source).expect("load extract");
        let lifecycle =
            PromptMemoryLifecycleJobConfig::from_dotenv(&source).expect("load lifecycle");

        assert!(extract.enabled);
        assert!(extract.full_sweep);
        assert_eq!(extract.interval_seconds, 15);
        assert_eq!(extract.pool_size, 24);
        assert_eq!(extract.project_filter.as_deref(), Some("shrimp-memory"));
        assert!(!lifecycle.enabled);
    }

    #[test]
    fn prompt_memory_jobs_honor_aiping_output_tokens() {
        let source = dotenv_from(
            "\
PROMPT_RUN_DIGEST_BACKEND=aiping
AIPING_LLM_MODEL=DeepSeek-V4-Flash
AIPING_LLM_MAX_TOKENS=131072
",
        );

        let extract = PromptMemoryExtractJobConfig::from_dotenv(&source).expect("load config");
        let lifecycle = PromptMemoryLifecycleJobConfig::from_dotenv(&source).expect("load config");

        assert_eq!(extract.max_tokens, 131_072);
        assert_eq!(lifecycle.max_tokens, 131_072);
    }

    #[test]
    fn prompt_memory_lifecycle_config_uses_aiping_llm_max_tokens() {
        let source = dotenv_from("PROMPT_RUN_DIGEST_BACKEND=aiping\nAIPING_LLM_MAX_TOKENS=4096\n");

        let config = PromptMemoryLifecycleJobConfig::from_dotenv(&source).expect("load config");

        assert_eq!(config.max_tokens, 4_096);
    }

    #[test]
    fn disabled_jobs_use_default_token_budget() {
        let source = dotenv_from(
            "\
PROMPT_RUN_DIGEST_BACKEND=disabled
AIPING_LLM_MAX_TOKENS=100
VERTEX_LLM_MAX_TOKENS=200
",
        );

        let extract = PromptMemoryExtractJobConfig::from_dotenv(&source).expect("load config");
        let lifecycle = PromptMemoryLifecycleJobConfig::from_dotenv(&source).expect("load config");

        assert_eq!(
            extract.max_tokens,
            PromptMemoryExtractJobConfig::default().max_tokens
        );
        assert_eq!(
            lifecycle.max_tokens,
            PromptMemoryLifecycleJobConfig::default().max_tokens
        );
    }

    #[test]
    fn prompt_run_digest_config_loads_aiping_deepseek_model() {
        let source = dotenv_from(
            "\
PROMPT_RUN_DIGEST_BACKEND=aiping
AIPING_API_KEY=test-key
AIPING_LLM_BASE_URL=https://aiping.cn/api
AIPING_LLM_MODEL=deepseek-ai/deepseek-v4-flash
AIPING_LLM_MAX_TOKENS=32768
",
        );

        let config = PromptRunDigestConfig::from_dotenv(&source, PromptRunLogMode::Compact)
            .expect("load config");

        match config {
            PromptRunDigestConfig::Aiping(config) => {
                assert_eq!(config.provider, LlmProvider::Aiping);
                assert_eq!(config.base_url, "https://aiping.cn/api");
                assert_eq!(config.model, "DeepSeek-V4-Flash");
                assert_eq!(config.max_tokens, 32_768);
            }
            _ => panic!("AI Ping digest should be enabled"),
        }

        let extract = PromptMemoryExtractJobConfig::from_dotenv(&source).expect("load config");
        assert_eq!(extract.max_tokens, 32_768);
    }

    #[test]
    fn openai_aliases_preserve_model_and_share_defaults_and_overrides_with_workers() {
        for backend in ["openai", "openai-compatible", "OPENAI_COMPATIBLE"] {
            let source = dotenv_from(&format!("PROMPT_RUN_DIGEST_BACKEND={backend}\nOPENAI_API_KEY=test-key\nOPENAI_MODEL=owner/Chat-Model:latest\n"));
            let digest =
                PromptRunDigestConfig::from_dotenv(&source, PromptRunLogMode::Compact).unwrap();
            assert!(digest.is_enabled());
            assert!(!format!("{digest:?}").contains("test-key"));
            let PromptRunDigestConfig::OpenAi(llm) = digest else {
                panic!("expected OpenAI-compatible backend")
            };
            assert_eq!(llm.provider.as_str(), "openai");
            assert_eq!(llm.model, "owner/Chat-Model:latest");
            assert_eq!(
                llm.chat_completions_url().unwrap(),
                "https://api.openai.com/v1/chat/completions"
            );
            assert_eq!(
                (llm.max_tokens, llm.temperature, llm.timeout_seconds),
                (32_768, 0.1, 120)
            );
            assert_eq!(
                PromptMemoryExtractJobConfig::from_dotenv(&source)
                    .unwrap()
                    .max_tokens,
                32_768
            );
            assert_eq!(
                PromptMemoryLifecycleJobConfig::from_dotenv(&source)
                    .unwrap()
                    .max_tokens,
                32_768
            );
        }
        let aliases = "PROMPT_RUN_DIGEST_BACKEND=openai_compatible\nOPENAI_LLM_BASE_URL=http://localhost:8080/proxy\nOPENAI_LLM_API_KEY=test-alias\nOPENAI_LLM_MODEL=alias-model\nOPENAI_LLM_MAX_TOKENS=2345\nOPENAI_LLM_TEMPERATURE=2\nOPENAI_LLM_TIMEOUT_SECONDS=19\nLLM_MAX_RPM=45\nLLM_MAX_CONCURRENCY=3\n";
        for (overrides, model, tokens, temperature, timeout, host, key) in [
            ("OPENAI_MODEL=  ", "alias-model", 2345, 2.0, 19, "http://localhost:8080/proxy", "test-alias"),
            ("OPENAI_MODEL=main\nOPENAI_MAX_TOKENS=321\nOPENAI_TEMPERATURE=0\nOPENAI_TIMEOUT_SECONDS=17\nOPENAI_BASE_URL=https://example.test/v1\nOPENAI_API_KEY=test-main", "main", 321, 0.0, 17, "https://example.test/v1", "test-main"),
        ] {
            let source = dotenv_from(&format!("{aliases}{overrides}"));
            let config = PromptRunDigestConfig::from_dotenv(&source, PromptRunLogMode::Compact).unwrap();
            let llm = config.llm_config().unwrap();
            assert_eq!(llm.model, model);
            assert_eq!(llm.base_url, host);
            assert_eq!(llm.api_key, key);
            assert_eq!((llm.max_tokens, llm.temperature, llm.timeout_seconds), (tokens, temperature, timeout));
            assert_eq!((llm.request_limits.max_rpm, llm.request_limits.max_concurrency), (45, 3));
            assert_eq!(PromptMemoryExtractJobConfig::from_dotenv(&source).unwrap().max_tokens, tokens);
            assert_eq!(PromptMemoryLifecycleJobConfig::from_dotenv(&source).unwrap().max_tokens, tokens);
        }
    }

    #[test]
    fn openai_native_deployment_can_inherit_process_settings() {
        let environment = |key: &str| match key {
            "PROMPT_RUN_DIGEST_BACKEND" => Some("openai-compatible".into()),
            "OPENAI_LLM_MODEL" => Some("served-model".into()),
            "OPENAI_API_KEY" => Some("test-env-key".into()),
            _ => None,
        };
        let mut remote = dotenv_from("");
        remote.inherit_runtime_settings(environment);
        let digest =
            PromptRunDigestConfig::from_dotenv(&remote, PromptRunLogMode::Compact).unwrap();
        assert_eq!(digest.llm_config().unwrap().api_key, "test-env-key");
        assert_eq!(digest.llm_config().unwrap().model, "served-model");

        let mut local = dotenv_from("OPENAI_BASE_URL=http://localhost:11434\nOPENAI_API_KEY=");
        local.inherit_runtime_settings(environment);
        let digest = PromptRunDigestConfig::from_dotenv(&local, PromptRunLogMode::Compact).unwrap();
        assert!(digest.llm_config().unwrap().api_key.is_empty());
    }

    #[test]
    fn openai_builds_chat_paths_and_allows_keyless_local_hosts() {
        for (base, endpoint, local) in [
            (
                "https://api.deepseek.com",
                "https://api.deepseek.com/v1/chat/completions",
                false,
            ),
            (
                "https://api.openai.com/v1/",
                "https://api.openai.com/v1/chat/completions",
                false,
            ),
            (
                "https://openrouter.ai/api/v1",
                "https://openrouter.ai/api/v1/chat/completions",
                false,
            ),
            (
                "https://example.test/custom/chat/completions",
                "https://example.test/custom/chat/completions",
                false,
            ),
            (
                "https://example.test/llm%20api/?mode=test",
                "https://example.test/llm%20api/chat/completions?mode=test",
                false,
            ),
            (
                "http://127.0.0.1:11434/v1",
                "http://127.0.0.1:11434/v1/chat/completions",
                true,
            ),
            (
                "http://LOCALHOST:8080/",
                "http://localhost:8080/v1/chat/completions",
                true,
            ),
            (
                "http://127.0.0.2:8000",
                "http://127.0.0.2:8000/v1/chat/completions",
                true,
            ),
            (
                "http://[::1]:8000/v1/chat/completions/?opt=1",
                "http://[::1]:8000/v1/chat/completions?opt=1",
                true,
            ),
            (
                "http://host.docker.internal:11434/",
                "http://host.docker.internal:11434/v1/chat/completions",
                true,
            ),
        ] {
            let key = if local { "" } else { "test-key" };
            let source = dotenv_from(&format!("PROMPT_RUN_DIGEST_BACKEND=openai\nOPENAI_BASE_URL={base}\nOPENAI_MODEL=m\nOPENAI_API_KEY={key}\n"));
            let digest =
                PromptRunDigestConfig::from_dotenv(&source, PromptRunLogMode::Compact).unwrap();
            let llm = digest.llm_config().unwrap();
            assert_eq!(llm.chat_completions_url().unwrap(), endpoint);
            assert_eq!(llm.api_key, key);
            assert!(!format!("{llm:?}").contains('?'));
        }
    }

    #[test]
    fn openai_rejects_missing_credentials_invalid_urls_and_invalid_limits() {
        let base = "PROMPT_RUN_DIGEST_BACKEND=openai\nOPENAI_MODEL=test\nOPENAI_API_KEY=test-key\n";
        for (setting, expected) in [
            ("OPENAI_MODEL='  '", "OPENAI_MODEL is required"),
            ("OPENAI_API_KEY=  ", "OPENAI_API_KEY is required"),
            (
                "OPENAI_BASE_URL=http://localhost.example.test\nOPENAI_API_KEY=",
                "OPENAI_API_KEY is required",
            ),
            (
                "OPENAI_BASE_URL=http://localhost@example.test\nOPENAI_API_KEY=",
                "OPENAI_BASE_URL",
            ),
            (
                "OPENAI_BASE_URL=http://user:pass@localhost:8000\nOPENAI_API_KEY=",
                "OPENAI_BASE_URL",
            ),
            ("OPENAI_BASE_URL=ftp://localhost/v1", "OPENAI_BASE_URL"),
            ("OPENAI_BASE_URL=relative/path", "OPENAI_BASE_URL"),
            ("OPENAI_BASE_URL=http:localhost", "OPENAI_BASE_URL"),
            ("OPENAI_BASE_URL=https:///broken", "OPENAI_BASE_URL"),
            ("OPENAI_BASE_URL=https://", "OPENAI_BASE_URL"),
            ("OPENAI_BASE_URL=http://localhost:bad", "OPENAI_BASE_URL"),
            ("OPENAI_MAX_TOKENS=0", "OPENAI_MAX_TOKENS"),
            ("OPENAI_LLM_MAX_TOKENS=-1", "OPENAI_MAX_TOKENS"),
            ("OPENAI_TIMEOUT_SECONDS=0", "OPENAI_TIMEOUT_SECONDS"),
            (
                "OPENAI_LLM_TIMEOUT_SECONDS=invalid",
                "OPENAI_TIMEOUT_SECONDS",
            ),
            ("OPENAI_TEMPERATURE=-0.1", "OPENAI_TEMPERATURE"),
            ("OPENAI_TEMPERATURE=2.1", "OPENAI_TEMPERATURE"),
            ("OPENAI_LLM_TEMPERATURE=NaN", "OPENAI_TEMPERATURE"),
            ("OPENAI_TEMPERATURE=inf", "OPENAI_TEMPERATURE"),
        ] {
            let err = PromptRunDigestConfig::from_dotenv(
                &dotenv_from(&format!("{base}{setting}")),
                PromptRunLogMode::Compact,
            )
            .unwrap_err();
            assert!(err.to_string().contains(expected), "{setting}: {err}");
        }
        for (settings, expected) in [
            (
                "",
                "OPENAI_MODEL is required when PROMPT_RUN_DIGEST_BACKEND=openai",
            ),
            ("OPENAI_MODEL=configured", "OPENAI_API_KEY is required"),
        ] {
            let source = dotenv_from(&format!("PROMPT_RUN_DIGEST_BACKEND=openai\n{settings}"));
            let error =
                PromptRunDigestConfig::from_dotenv(&source, PromptRunLogMode::Compact).unwrap_err();
            assert!(error.to_string().contains(expected));
        }
    }

    #[test]
    fn vertex_config_builds_global_and_regional_urls_and_shares_token_budget() {
        for (location, model, expected_model, host) in [
            (
                "global",
                "gemini-test",
                "google/gemini-test",
                "aiplatform.googleapis.com",
            ),
            (
                "us-central1",
                "google/gemini-test",
                "google/gemini-test",
                "us-central1-aiplatform.googleapis.com",
            ),
            (
                "global",
                "deepseek-v4.1-flash-maas",
                "deepseek-ai/deepseek-v4.1-flash-maas",
                "aiplatform.googleapis.com",
            ),
            (
                "global",
                "deepseek-ai/deepseek-v4.1-flash-maas",
                "deepseek-ai/deepseek-v4.1-flash-maas",
                "aiplatform.googleapis.com",
            ),
        ] {
            let source = dotenv_from(&format!(
                "PROMPT_RUN_DIGEST_BACKEND=vertex\nVERTEX_PROJECT_ID=my-project\nVERTEX_API_KEY=test-vertex-secret\nVERTEX_LOCATION={location}\nVERTEX_LLM_MODEL={model}\nVERTEX_LLM_MAX_TOKENS=6000\nAIPING_LLM_MAX_TOKENS=100\n"
            ));
            let config = PromptRunDigestConfig::from_dotenv(&source, PromptRunLogMode::Compact)
                .expect("load Vertex config without credentials or network access");
            assert!(config.is_enabled());
            assert!(!format!("{config:?}").contains("test-vertex-secret"));
            let PromptRunDigestConfig::Vertex(config) = config else {
                panic!("expected Vertex")
            };
            assert_eq!(config.api_key, "test-vertex-secret");
            assert_eq!(config.model, expected_model);
            assert_eq!(config.chat_completions_url().unwrap(), format!(
                "https://{host}/v1/projects/my-project/locations/{location}/endpoints/openapi/chat/completions"
            ));
            assert_eq!(config.max_tokens, 6000);
            assert_eq!(
                PromptMemoryExtractJobConfig::from_dotenv(&source)
                    .unwrap()
                    .max_tokens,
                6000
            );
            assert_eq!(
                PromptMemoryLifecycleJobConfig::from_dotenv(&source)
                    .unwrap()
                    .max_tokens,
                6000
            );
        }
    }

    #[test]
    fn vertex_rejects_missing_credentials_and_malformed_settings() {
        let base = "PROMPT_RUN_DIGEST_BACKEND=vertex\nVERTEX_PROJECT_ID=my-project\nVERTEX_API_KEY=test-secret\nVERTEX_LLM_MODEL=gemini-test\n";
        for (invalid, expected) in [
            ("VERTEX_API_KEY=   ", "VERTEX_API_KEY"),
            ("VERTEX_PROJECT_ID=my-project/other", "VERTEX_PROJECT_ID"),
            ("VERTEX_LOCATION=global.evil.example", "VERTEX_LOCATION"),
            ("VERTEX_LOCATION=", "VERTEX_LOCATION"),
            ("VERTEX_LLM_MODEL=", "VERTEX_LLM_MODEL"),
            ("VERTEX_LLM_MODEL=other/model", "VERTEX_LLM_MODEL"),
            (
                "VERTEX_LLM_MODEL=google/deepseek-v4.1-flash-maas",
                "VERTEX_LLM_MODEL",
            ),
            (
                "VERTEX_LLM_MODEL=deepseek-ai/gemini-test",
                "VERTEX_LLM_MODEL",
            ),
            ("VERTEX_LLM_MODEL=deepseek-v4.1-flash", "VERTEX_LLM_MODEL"),
            (
                "VERTEX_LLM_MODEL=deepseek-ai/deepseek-test/other-maas",
                "VERTEX_LLM_MODEL",
            ),
            (
                "VERTEX_LLM_MODEL=deepseek-ai/deepseek-test?x=1-maas",
                "VERTEX_LLM_MODEL",
            ),
            ("VERTEX_LLM_MAX_TOKENS=0", "VERTEX_LLM_MAX_TOKENS"),
            ("VERTEX_LLM_TIMEOUT_SECONDS=0", "VERTEX_LLM_TIMEOUT_SECONDS"),
            ("VERTEX_LLM_TEMPERATURE=NaN", "VERTEX_LLM_TEMPERATURE"),
        ] {
            let source = dotenv_from(&format!("{base}{invalid}\n"));
            let error = PromptRunDigestConfig::from_dotenv(&source, PromptRunLogMode::Compact)
                .expect_err(invalid);
            assert!(error.to_string().contains(expected), "{error}");
        }
        let source = dotenv_from(&base.replace("VERTEX_API_KEY=test-secret\n", ""));
        assert!(
            PromptRunDigestConfig::from_dotenv(&source, PromptRunLogMode::Compact)
                .unwrap_err()
                .to_string()
                .contains("VERTEX_API_KEY")
        );
    }

    fn dotenv_from(content: &str) -> DotenvConfig {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time after epoch")
            .as_nanos();
        let counter = DOTENV_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("shrimp-memory-digest-test-{nonce}-{counter}.env"));
        fs::write(&path, content).expect("write test dotenv");
        let source = DotenvConfig::from_file(&path).expect("parse test dotenv");
        let _ = fs::remove_file(path);
        source
    }
}
