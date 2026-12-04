use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

/// 提示词记忆（知识点）对象。
///
/// 按话题组织、保留版本演进与适用限定条件（环境、事实时间、验证状态），
/// 供召回阶段由大模型结合当前上下文判断适用性。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct PromptMemory {
    /// 提示记忆主键。
    pub id: Uuid,
    /// 归属话题主键（关联 `memory_topics.id`）。
    pub topic_id: Option<Uuid>,
    /// 同一知识点系列标识（v1 默认等于自身 id，后续版本沿用同一系列 ID）。
    pub knowledge_series_id: Option<Uuid>,
    /// 知识点版本号（从 1 递增）。
    pub version_no: u32,
    /// 前一版本知识点主键。
    pub previous_version_id: Option<Uuid>,
    /// 与已有知识的关系类型：`initial` / `version_update` / `parallel` / `conflict`。
    pub relation_type: String,
    /// 冲突或演进关联的目标知识点主键。
    pub related_memory_id: Option<Uuid>,
    /// 适用环境：`local` / `staging` / `production` / `ci` / `general` / `unknown`。
    pub environment: Option<String>,
    /// 事实发生时间（业务时间）。
    pub fact_time: Option<DateTime<Utc>>,
    /// 验证状态：`planned` / `implemented_local` / `verified_local` / `deployed_unverified` / `verified_production` / `unknown`。
    pub verification_status: String,
    /// 提示记忆作用域键。
    pub scope_key: String,
    /// 可选项目标识。
    pub project: Option<String>,
    /// 提示词标题。
    pub title: String,
    /// 提示词正文。
    pub prompt: String,
    /// 记录原因或摘要说明。
    pub rationale: Option<String>,
    /// 补充备注。
    pub remark: Option<String>,
    /// 生命周期状态，例如 active、deprecated、superseded、rejected。
    pub status: String,
    /// 失效时间；为空表示当前仍有效。
    pub invalid_at: Option<DateTime<Utc>>,
    /// 如果被新记忆替代，记录新提示记忆主键。
    pub superseded_by: Option<Uuid>,
    /// 扩展元数据。
    pub metadata: Value,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
}

/// 归一化适用环境字段。
pub(crate) fn normalize_environment(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim().to_ascii_lowercase();
    if raw.is_empty() {
        return None;
    }
    let normalized = match raw.as_str() {
        "local" | "dev" | "development" | "本地" => "local",
        "staging" | "pre" | "preprod" | "test" | "测试" | "预发" => "staging",
        "production" | "prod" | "online" | "线上" | "生产" => "production",
        "ci" | "cd" | "pipeline" => "ci",
        "general" | "all" | "any" | "通用" => "general",
        "unknown" | "unspecified" | "未知" => "unknown",
        _ => "unknown",
    };
    Some(normalized.to_string())
}

pub(crate) fn verification_rank(status: &str) -> u8 {
    match status {
        "verified_production" => 4,
        "verified_local" => 3,
        "deployed_unverified" => 2,
        "implemented_local" => 1,
        _ => 0,
    }
}

/// 归一化验证状态字段。
pub(crate) fn normalize_verification_status(raw: Option<&str>) -> String {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return "unknown".to_string();
    };
    match raw.to_ascii_lowercase().as_str() {
        "planned" | "plan" | "design" | "计划" | "计划修改" | "规划中" => "planned",
        "implemented_local" | "local_implemented" | "coded" | "本地完成" | "已修改未验证" => {
            "implemented_local"
        }
        "verified_local" | "local_verified" | "tested_local" | "本地验证通过" => {
            "verified_local"
        }
        "deployed_unverified" | "deployed" | "已部署待验证" => "deployed_unverified",
        "verified_production" | "prod_verified" | "online_verified" | "线上验证通过" => {
            "verified_production"
        }
        _ => "unknown",
    }
    .to_string()
}

/// 归一化知识点关系类型字段。
pub(crate) fn normalize_relation_type(raw: Option<&str>) -> String {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return "initial".to_string();
    };
    match raw.to_ascii_lowercase().as_str() {
        "version_update" | "new_version" | "version" => "version_update",
        "parallel" | "coexist" => "parallel",
        "conflict" | "contradiction" => "conflict",
        _ => "initial",
    }
    .to_string()
}
