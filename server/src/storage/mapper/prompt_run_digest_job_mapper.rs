use anyhow::Result;

use crate::storage::model::{
    PromptRunDigestJobClaimModel, PromptRunDigestJobCompleteModel, PromptRunDigestJobFailModel,
    PromptRunDigestJobInsertModel, PromptRunDigestJobRowModel, PromptRunDigestJobStartModel,
    PromptRunDigestMissingTagScanModel, PromptRunRowModel,
};

/// `prompt_run_digest_jobs` 表的 SQL 映射器。
///
/// 负责记录 digest/tag 生成任务、认领兜底任务和查询缺失标签的 prompt_runs。
pub(crate) struct PromptRunDigestJobMapper;

#[rbatis::html_sql("src/storage/mapper/prompt_run_digest_job_mapper.html")]
impl PromptRunDigestJobMapper {
    pub(crate) async fn bootstrap(
        rb: &dyn rbatis::executor::Executor,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn upsert(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptRunDigestJobInsertModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn start(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptRunDigestJobStartModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn claim_due(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptRunDigestJobClaimModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn query_claimed(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptRunDigestJobClaimModel,
    ) -> Result<Vec<PromptRunDigestJobRowModel>, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn mark_succeeded(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptRunDigestJobCompleteModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn mark_failed(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptRunDigestJobFailModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn find_prompt_runs_without_active_tags(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptRunDigestMissingTagScanModel,
    ) -> Result<Vec<PromptRunRowModel>, rbatis::Error> {
        rbatis::impled!()
    }
}
