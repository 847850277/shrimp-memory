pub(crate) const UNCLASSIFIED_TOPIC_KEY: &str = "unclassified";
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

/// 记忆话题对象。
///
/// 同一话题下包含多张独立、完整、可原地更新的知识卡片；
/// “话题相同”不代表“内容重复”。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct MemoryTopic {
    /// 话题主键（按 project + topic_key 确定性生成）。
    pub id: Uuid,
    /// 所属项目标识。
    pub project: String,
    /// 归一化话题键，例如 `llm-backend`、`memory-extraction-policy`。
    pub topic_key: String,
    /// 人类可读的话题名称，例如 `LLM 后端配置`。
    pub title: String,
    /// 话题范围说明。
    pub description: Option<String>,
    /// 状态：`active` / `archived`。
    pub status: String,
    /// 扩展元数据。
    pub metadata: Value,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
}

/// 按项目与归一化 topic_key 生成确定性话题 ID，便于重复归纳幂等复用。
/// 历史命名空间前缀属于持久化 ID 协议，公开名称变更时必须保留。
pub(crate) fn deterministic_memory_topic_id(project: &str, topic_key: &str) -> Uuid {
    let seed = format!(
        "shrimp-memory-rs/memory-topic/{}/{}",
        project.trim().to_ascii_lowercase(),
        normalize_topic_key(topic_key)
    );
    Uuid::new_v5(&Uuid::NAMESPACE_URL, seed.as_bytes())
}

/// 归一化 topic_key：仅保留小写 ASCII 字母、数字、`-`、`_`，最长 128 字符。
pub(crate) fn normalize_topic_key(raw: &str) -> String {
    let mut normalized = String::with_capacity(raw.len().min(128));
    let mut last_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            normalized.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if matches!(ch, '-' | '_' | '/' | ':' | '.' | ' ') {
            if !normalized.is_empty() && !last_dash {
                normalized.push('-');
                last_dash = true;
            }
        }
        if normalized.len() >= 128 {
            break;
        }
    }
    let trimmed = normalized.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "general".to_string()
    } else {
        trimmed
    }
}

/// 从旧版 `scope_key`（例如 `project/shrimp-memory/llm-backend/gcp-vertex-ai`）推导默认 topic_key。
pub(crate) fn derive_topic_key_from_scope_key(scope_key: &str) -> String {
    let segments = scope_key
        .split('/')
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    let candidate = if segments.len() >= 3 && segments[0].eq_ignore_ascii_case("project") {
        segments[2]
    } else if let Some(last) = segments.last() {
        last
    } else {
        "general"
    };
    normalize_topic_key(candidate)
}

/// Older memories may only have a stage-one key in metadata or in the scope.
pub(crate) fn fallback_topic_key(metadata_key: Option<&str>, scope_key: &str) -> String {
    metadata_key
        .filter(|key| !key.trim().is_empty())
        .map(normalize_topic_key)
        .unwrap_or_else(|| derive_topic_key_from_scope_key(scope_key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_derives_topic_keys() {
        assert_eq!(
            normalize_topic_key("LLM Backend / Vertex AI"),
            "llm-backend-vertex-ai"
        );
        assert_eq!(
            derive_topic_key_from_scope_key("project/shrimp-memory/llm-backend/gcp-vertex-ai"),
            "llm-backend"
        );
        assert_eq!(
            deterministic_memory_topic_id("shrimp-memory", "llm-backend"),
            deterministic_memory_topic_id("shrimp-memory", "LLM Backend")
        );
    }

    #[test]
    fn legacy_topic_uuid_survives_public_package_renames() {
        // 已发布项目的兼容回归向量：项目输入与固定 UUID 都不能随品牌名改动。
        assert_eq!(
            deterministic_memory_topic_id(" Shrimp-Memory-RS ", "LLM Backend").to_string(),
            "c3e60b07-0814-52a6-93e0-d2fc93266eb1"
        );
    }
}
