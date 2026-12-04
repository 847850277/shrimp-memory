pub(crate) mod governance;
pub(crate) mod project_tree;
// `domain/` 定义记忆系统的核心领域对象。
// 这一层不关心存储细节，只描述话题 / 知识点 / 执行记录主线对象。
mod memory_topic;
mod prompt_memory;
mod prompt_memory_candidate;
mod prompt_memory_extract_job;
mod prompt_memory_source;
mod prompt_run;
mod prompt_run_digest_job;
mod prompt_run_tag;

pub(crate) use memory_topic::{
    derive_topic_key_from_scope_key, deterministic_memory_topic_id, fallback_topic_key,
    normalize_topic_key, MemoryTopic,
};
pub(crate) use prompt_memory::{
    normalize_environment, normalize_relation_type, normalize_verification_status,
    verification_rank, PromptMemory,
};
pub(crate) use prompt_memory_candidate::PromptMemoryCandidate;
pub(crate) use prompt_memory_extract_job::PromptMemoryExtractJob;
pub(crate) use prompt_memory_source::{
    deterministic_prompt_memory_source_id, normalize_source_relation_role, PromptMemorySource,
};
pub(crate) use prompt_run::PromptRun;
pub(crate) use prompt_run_digest_job::PromptRunDigestJob;
pub(crate) use prompt_run_tag::PromptRunTag;
