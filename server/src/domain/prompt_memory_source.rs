use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

/// 知识点与原始 `prompt_run` 的多对多来源关联。
///
/// 一条 `prompt_run` 可以同时支撑多个知识点；同一知识点也可以由多条 runs 提供证据或确认。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct PromptMemorySource {
    /// 关联主键（按 prompt_memory_id + prompt_run_id 确定性生成）。
    pub id: Uuid,
    /// 知识点主键。
    pub prompt_memory_id: Uuid,
    /// 来源执行记录主键。
    pub prompt_run_id: Uuid,
    /// 所属项目快照。
    pub project: Option<String>,
    /// 来源角色：`evidence` / `confirmation` / `update`。
    pub relation_role: String,
    /// 关联创建时间。
    pub created_at: DateTime<Utc>,
}

/// 按 `(prompt_memory_id, prompt_run_id)` 生成确定性关联 ID，保证重试幂等。
/// 历史命名空间前缀须保持不变，以兼容已有线上来源关联 ID。
pub(crate) fn deterministic_prompt_memory_source_id(
    prompt_memory_id: Uuid,
    prompt_run_id: Uuid,
) -> Uuid {
    let seed = format!(
        "shrimp-memory-rs/prompt-memory-source/{}/{}",
        prompt_memory_id, prompt_run_id
    );
    Uuid::new_v5(&Uuid::NAMESPACE_URL, seed.as_bytes())
}

/// 归一化来源角色。
pub(crate) fn normalize_source_relation_role(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "confirmation" | "confirm" | "merge" => "confirmation",
        "update" => "update",
        _ => "evidence",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_source_uuid_survives_public_package_renames() {
        // 固定已发布算法的输出，防止重命名生成第二套来源关联 ID。
        assert_eq!(
            deterministic_prompt_memory_source_id(Uuid::from_u128(1), Uuid::from_u128(2)).to_string(),
            "d2ce9977-da71-5439-86df-b425beff6035"
        );
    }
}
