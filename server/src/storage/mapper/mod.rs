// `mapper/` 负责把 Rust 模型方法映射到 HTML SQL 模板。
// 每个 mapper 都对应一张表的建表、写入和读取动作。
mod memory_topic_mapper;
mod prompt_memory_extract_cluster_freeze_mapper;
mod prompt_memory_extract_job_mapper;
mod prompt_memory_mapper;
mod prompt_memory_source_mapper;
mod prompt_run_digest_job_mapper;
mod prompt_run_mapper;
mod prompt_run_tag_mapper;

pub(crate) use memory_topic_mapper::MemoryTopicMapper;
pub(crate) use prompt_memory_extract_cluster_freeze_mapper::PromptMemoryExtractClusterFreezeMapper;
pub(crate) use prompt_memory_extract_job_mapper::PromptMemoryExtractJobMapper;
pub(crate) use prompt_memory_mapper::PromptMemoryMapper;
pub(crate) use prompt_memory_source_mapper::PromptMemorySourceMapper;
pub(crate) use prompt_run_digest_job_mapper::PromptRunDigestJobMapper;
pub(crate) use prompt_run_mapper::PromptRunMapper;
pub(crate) use prompt_run_tag_mapper::PromptRunTagMapper;
