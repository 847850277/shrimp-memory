use std::{collections::HashMap, fs, path::Path};

use anyhow::{anyhow, Context, Result};

/// 轻量级 `.env` 配置读取器。
///
/// 负责解析项目内的键值对配置，并为上层配置装配提供统一读取接口。
#[derive(Default)]
pub(crate) struct DotenvConfig {
    values: HashMap<String, String>,
}

impl DotenvConfig {
    /// 从指定文件读取 `.env` 内容并解析为内存映射。
    pub(crate) fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read dotenv file {}", path.display()))?;
        let mut values = HashMap::new();

        for (index, raw_line) in content.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            let line = line.strip_prefix("export ").unwrap_or(line);
            let (key, value) = line.split_once('=').ok_or_else(|| {
                anyhow!(
                    "invalid dotenv entry at {}:{}: expected KEY=VALUE",
                    path.display(),
                    index + 1
                )
            })?;

            let key = key.trim();
            if key.is_empty() {
                return Err(anyhow!(
                    "invalid dotenv entry at {}:{}: key must not be empty",
                    path.display(),
                    index + 1
                ));
            }

            values.insert(key.to_string(), parse_dotenv_value(value.trim()));
        }

        Ok(Self { values })
    }

    /// Local mode can start from process settings when no dotenv file exists.
    pub(super) fn from_optional_file(path: impl AsRef<Path>) -> Result<Self> {
        match Self::from_file(path) {
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
            {
                Ok(Self::default())
            }
            result => result,
        }
    }

    /// 读取必填配置项，不存在时返回错误。
    pub(crate) fn read_required(&self, key: &str) -> Result<String> {
        self.read_optional(key)
            .ok_or_else(|| anyhow!("{key}: value not found in .env"))
    }

    /// 读取可选配置项，不存在时返回 `None`。
    pub(crate) fn read_optional(&self, key: &str) -> Option<String> {
        self.values.get(key).cloned()
    }

    /// Native deployments can supply missing storage and provider settings via the process environment.
    /// Explicit file values, including blanks, take precedence over the same environment variable.
    pub(super) fn inherit_runtime_settings(&mut self, lookup: impl Fn(&str) -> Option<String>) {
        let mut inherit = |key: &str| {
            if !self.values.contains_key(key) {
                if let Some(value) = lookup(key) {
                    self.values.insert(key.to_owned(), value);
                }
            }
        };
        for key in [
            "STORAGE_BACKEND",
            "SQLITE_PATH",
            "SQLITE_URL",
            "MYSQL_URL",
            "POSTGRES_URL",
            "PROMPT_RUN_DIGEST_BACKEND",
            "PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_ENABLED",
            "PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_INTERVAL_SECONDS",
            "PROMPT_MEMORY_TOPIC_CONSOLIDATE_JOB_MIN_TOPICS",
            "PROMPT_MEMORY_TOPIC_JOB_ENABLED",
            "PROMPT_MEMORY_TOPIC_JOB_INTERVAL_SECONDS",
            "PROMPT_MEMORY_TOPIC_JOB_BATCH_SIZE",
        ] {
            inherit(key);
        }
        for suffix in [
            "BASE_URL",
            "API_KEY",
            "MODEL",
            "MAX_TOKENS",
            "TEMPERATURE",
            "TIMEOUT_SECONDS",
        ] {
            inherit(&format!("OPENAI_{suffix}"));
            inherit(&format!("OPENAI_LLM_{suffix}"));
        }
    }
}

/// 解析 `.env` 值，并去掉成对包裹的单引号或双引号。
fn parse_dotenv_value(value: &str) -> String {
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        let first = bytes[0];
        let last = bytes[value.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return value[1..value.len() - 1].to_string();
        }
    }

    value.to_string()
}
