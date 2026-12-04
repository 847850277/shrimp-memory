use anyhow::{anyhow, Result};

use super::dotenv::DotenvConfig;

/// prompt_run 相关日志的详细程度。
///
/// compact 适合线上常态观测，只打印长度、key 和短预览；
/// full 适合临时排查，会打印完整 request / response / metadata / LLM body。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PromptRunLogMode {
    Compact,
    Full,
}

impl PromptRunLogMode {
    pub(crate) fn from_dotenv(source: &DotenvConfig) -> Result<Self> {
        match source
            .read_optional("PROMPT_RUN_LOG_MODE")
            .unwrap_or_else(|| "compact".to_string())
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "compact" | "concise" | "summary" => Ok(Self::Compact),
            "full" | "verbose" | "debug" => Ok(Self::Full),
            other => Err(anyhow!(
                "unsupported PROMPT_RUN_LOG_MODE: {other}, expected compact or full"
            )),
        }
    }

    pub(crate) fn is_full(self) -> bool {
        matches!(self, Self::Full)
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Full => "full",
        }
    }
}
