use anyhow::Result;

use crate::{
    storage::model::{
        PromptRunDigestUpdateModel, PromptRunInsertModel, PromptRunMemoryBindingModel,
        PromptRunMemoryExtractedModel, PromptRunPoolRefRowModel, PromptRunProjectRowModel,
        PromptRunRowModel, PromptRunUnboundPoolModel, PromptRunUnboundProjectScanModel,
    },
    storage::query::PromptRunReadQuery,
};

/// `prompt_runs` 表的 SQL 映射器。
///
/// 负责提示词执行记录的建表、插入和条件查询。
pub(crate) struct PromptRunMapper;

impl PromptRunMapper {
    pub(crate) async fn query(
        rb: &dyn rbatis::executor::Executor,
        query: &PromptRunReadQuery,
    ) -> Result<Vec<PromptRunRowModel>, rbatis::Error> {
        Self::read(rb, query, false).await
    }

    pub(crate) async fn recall_query(
        rb: &dyn rbatis::executor::Executor,
        query: &PromptRunReadQuery,
    ) -> Result<Vec<PromptRunRowModel>, rbatis::Error> {
        Self::read(rb, query, true).await
    }
}

#[rbatis::html_sql("src/storage/mapper/prompt_run_mapper.html")]
impl PromptRunMapper {
    /// Covering-index scan with the same eligibility, cursor and ordering as full runs.
    pub(crate) async fn find_unbound_oldest_pool_refs_by_project(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptRunUnboundPoolModel,
    ) -> Result<Vec<PromptRunPoolRefRowModel>, rbatis::Error> {
        rbatis::impled!()
    }

    /// 初始化 `prompt_runs` 表。
    pub(crate) async fn bootstrap(
        rb: &dyn rbatis::executor::Executor,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    /// 插入一条提示词执行记录。
    pub(crate) async fn insert(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptRunInsertModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    /// 补写 LLM digest 生成的摘要和 metadata。
    pub(crate) async fn update_digest(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptRunDigestUpdateModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    /// 兼容回填执行记录的主归属提示记忆（不覆盖已有值）。
    pub(crate) async fn bind_prompt_memory(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptRunMemoryBindingModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    /// 标记执行记录已完成记忆提取，用于将 job 扫描进度与来源绑定解耦。
    pub(crate) async fn mark_memory_extracted(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptRunMemoryExtractedModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    /// 按提示记忆、会话、项目等条件读取执行记录。
    async fn read(
        rb: &dyn rbatis::executor::Executor,
        query: &PromptRunReadQuery,
        recall: bool,
    ) -> Result<Vec<PromptRunRowModel>, rbatis::Error> {
        rbatis::impled!()
    }

    /// 读取未绑定 run 数量达到归纳门槛的项目，供自动归纳 worker 使用。
    pub(crate) async fn find_unbound_projects(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptRunUnboundProjectScanModel,
    ) -> Result<Vec<PromptRunProjectRowModel>, rbatis::Error> {
        rbatis::impled!()
    }

    /// 按项目读取最早尚未绑定 prompt_memory 的执行记录，供自动归纳 worker 使用。
    pub(crate) async fn find_unbound_oldest_by_project(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptRunUnboundPoolModel,
    ) -> Result<Vec<PromptRunRowModel>, rbatis::Error> {
        rbatis::impled!()
    }
}
