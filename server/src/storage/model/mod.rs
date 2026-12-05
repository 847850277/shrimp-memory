// `model/` 负责定义存储层使用的入库模型和回读模型。
// 这些结构体屏蔽了领域对象与 MySQL 列类型之间的序列化细节。
mod common;
pub(crate) use common::{
    deserialize_optional_uuid, format_mysql_datetime, parse_mysql_datetime_from_east8,
};
mod memory_topic;
mod prompt_memory;
mod prompt_memory_extract_job;
mod prompt_memory_source;
mod prompt_run;
mod prompt_run_digest_job;
mod prompt_run_tag;

pub(crate) use memory_topic::{MemoryTopicRowModel, MemoryTopicUpsertModel};
pub(crate) use prompt_memory::{
    PromptMemoryActiveProjectScanModel, PromptMemoryInsertModel, PromptMemoryLifecycleUpdateModel,
    PromptMemoryProjectRowModel, PromptMemoryRowModel,
};
pub(crate) use prompt_memory_extract_job::{
    PromptMemoryExtractJobClaimModel, PromptMemoryExtractJobCompleteModel,
    PromptMemoryExtractJobFailModel, PromptMemoryExtractJobInsertModel,
    PromptMemoryExtractJobRowModel, PromptMemoryExtractJobSkipModel,
    PromptMemoryExtractPoolFingerprintRowModel,
};
pub(crate) use prompt_memory_source::{PromptMemorySourceRowModel, PromptMemorySourceUpsertModel};
pub(crate) use prompt_run::{
    PromptRunDigestUpdateModel, PromptRunInsertModel, PromptRunMemoryBindingModel,
    PromptRunMemoryExtractedModel, PromptRunPoolRefRowModel, PromptRunProjectRowModel,
    PromptRunRowModel, PromptRunUnboundPoolModel, PromptRunUnboundProjectScanModel,
};
pub(crate) use prompt_run_digest_job::{
    PromptRunDigestJobClaimModel, PromptRunDigestJobCompleteModel, PromptRunDigestJobFailModel,
    PromptRunDigestJobInsertModel, PromptRunDigestJobRowModel, PromptRunDigestJobStartModel,
    PromptRunDigestMissingTagScanModel,
};
pub(crate) use prompt_run_tag::{
    PromptRunTagInsertModel, PromptRunTagMemoryBindingModel, PromptRunTagRowModel,
};
