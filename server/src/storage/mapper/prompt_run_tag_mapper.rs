use anyhow::Result;

use crate::{
    storage::model::{
        PromptRunTagInsertModel, PromptRunTagMemoryBindingModel, PromptRunTagRowModel,
    },
    storage::query::PromptRunTagReadQuery,
};

/// `prompt_run_tags` 表的 SQL 映射器。
pub(crate) struct PromptRunTagMapper;

#[rbatis::html_sql("src/storage/mapper/prompt_run_tag_mapper.html")]
impl PromptRunTagMapper {
    pub(crate) async fn bootstrap(
        rb: &dyn rbatis::executor::Executor,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn upsert(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptRunTagInsertModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn bind_prompt_memory(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptRunTagMemoryBindingModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn query(
        rb: &dyn rbatis::executor::Executor,
        query: &PromptRunTagReadQuery,
    ) -> Result<Vec<PromptRunTagRowModel>, rbatis::Error> {
        rbatis::impled!()
    }
}
