use anyhow::Result;

use crate::{
    storage::model::{PromptMemorySourceRowModel, PromptMemorySourceUpsertModel},
    storage::query::PromptMemorySourceReadQuery,
};

/// `prompt_memory_sources` 表的 SQL 映射器。
pub(crate) struct PromptMemorySourceMapper;

#[rbatis::html_sql("src/storage/mapper/prompt_memory_source_mapper.html")]
impl PromptMemorySourceMapper {
    pub(crate) async fn bootstrap(
        rb: &dyn rbatis::executor::Executor,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn upsert(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptMemorySourceUpsertModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn query(
        rb: &dyn rbatis::executor::Executor,
        query: &PromptMemorySourceReadQuery,
    ) -> Result<Vec<PromptMemorySourceRowModel>, rbatis::Error> {
        rbatis::impled!()
    }
}
