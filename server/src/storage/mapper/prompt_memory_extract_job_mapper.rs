use anyhow::Result;

use crate::storage::model::{
    PromptMemoryExtractJobClaimModel, PromptMemoryExtractJobCompleteModel,
    PromptMemoryExtractJobFailModel, PromptMemoryExtractJobInsertModel,
    PromptMemoryExtractJobRowModel, PromptMemoryExtractJobSkipModel,
    PromptMemoryExtractPoolFingerprintRowModel,
};

/// `prompt_memory_extract_jobs` 表的 SQL 映射器。
///
/// 负责记录 prompt_memory 自动归纳候选池窗口的处理状态。
pub(crate) struct PromptMemoryExtractJobMapper;

#[rbatis::html_sql("src/storage/mapper/prompt_memory_extract_job_mapper.html")]
impl PromptMemoryExtractJobMapper {
    pub(crate) async fn find_terminal_pool_fingerprints_by_project(
        rb: &dyn rbatis::executor::Executor,
        project: &str,
    ) -> Result<Vec<PromptMemoryExtractPoolFingerprintRowModel>, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn bootstrap(
        rb: &dyn rbatis::executor::Executor,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn upsert(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptMemoryExtractJobInsertModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn claim(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptMemoryExtractJobClaimModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn query_claimed(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptMemoryExtractJobClaimModel,
    ) -> Result<Vec<PromptMemoryExtractJobRowModel>, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn mark_succeeded(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptMemoryExtractJobCompleteModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn mark_skipped(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptMemoryExtractJobSkipModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn mark_failed(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptMemoryExtractJobFailModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }
}
