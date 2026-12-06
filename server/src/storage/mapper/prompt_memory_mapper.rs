use anyhow::Result;

use crate::{
    storage::model::{
        PromptMemoryActiveProjectScanModel, PromptMemoryInsertModel,
        PromptMemoryLifecycleUpdateModel, PromptMemoryProjectRowModel, PromptMemoryRowModel,
    },
    storage::query::{PromptMemoryReadQuery, RecallMemoryQuery},
};

/// `prompt_memories` 表的 SQL 映射器。
///
/// 负责提示记忆对象的建表、插入和条件查询。
pub(crate) struct PromptMemoryMapper;

impl PromptMemoryMapper {
    pub(crate) async fn recall_candidates(
        rb: &dyn rbatis::executor::Executor,
        query: &RecallMemoryQuery,
    ) -> Result<Vec<PromptMemoryRowModel>, rbatis::Error> {
        let patterns: Vec<_> = query
            .search_terms
            .iter()
            .filter(|s| !s.is_empty())
            .take(16)
            .map(|s| literal_like_pattern(s))
            .collect();
        Self::recall(rb, query, &patterns, query.keyword_limit()).await
    }
}

// The mapper uses ESCAPE '!' so literal backslashes also work with NO_BACKSLASH_ESCAPES.
fn literal_like_pattern(term: &str) -> String {
    let mut pattern = String::from("%");
    for ch in term.chars() {
        if matches!(ch, '!' | '%' | '_' | '\\') {
            pattern.push('!');
        }
        pattern.push(ch);
    }
    pattern.push('%');
    pattern
}

impl PromptMemoryMapper {
    pub(crate) async fn query(
        rb: &dyn rbatis::executor::Executor,
        query: &PromptMemoryReadQuery,
    ) -> Result<Vec<PromptMemoryRowModel>, rbatis::Error> {
        Self::read(rb, query, false).await
    }

    pub(crate) async fn recall_query(
        rb: &dyn rbatis::executor::Executor,
        query: &PromptMemoryReadQuery,
    ) -> Result<Vec<PromptMemoryRowModel>, rbatis::Error> {
        Self::read(rb, query, true).await
    }
}

#[rbatis::html_sql("src/storage/mapper/prompt_memory_mapper.html")]
impl PromptMemoryMapper {
    /// 初始化 `prompt_memories` 表。
    pub(crate) async fn bootstrap(
        rb: &dyn rbatis::executor::Executor,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    /// 插入一条原始提示记忆记录。
    pub(crate) async fn insert(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptMemoryInsertModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    /// 更新提示记忆生命周期字段。
    pub(crate) async fn update_lifecycle(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptMemoryLifecycleUpdateModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    async fn recall(
        rb: &dyn rbatis::executor::Executor,
        query: &RecallMemoryQuery,
        patterns: &[String],
        keyword_limit: u64,
    ) -> Result<Vec<PromptMemoryRowModel>, rbatis::Error> {
        rbatis::impled!()
    }

    /// 按 scope、项目等条件读取提示记忆。
    async fn read(
        rb: &dyn rbatis::executor::Executor,
        query: &PromptMemoryReadQuery,
        recall: bool,
    ) -> Result<Vec<PromptMemoryRowModel>, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn unclassified(
        rb: &dyn rbatis::executor::Executor,
        project: &str,
        limit: u64,
    ) -> Result<Vec<PromptMemoryRowModel>, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn lock_card(
        rb: &dyn rbatis::executor::Executor,
        id: &str,
    ) -> Result<Vec<PromptMemoryRowModel>, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn topic_key_page(
        rb: &dyn rbatis::executor::Executor,
        query: &PromptMemoryReadQuery,
        before_time: Option<&str>,
        before_id: Option<&str>,
        page_size: u64,
        recall: bool,
    ) -> Result<Vec<PromptMemoryRowModel>, rbatis::Error> {
        rbatis::impled!()
    }

    /// 扫描存在 active 提示记忆的项目。
    pub(crate) async fn find_active_projects(
        rb: &dyn rbatis::executor::Executor,
        args: &PromptMemoryActiveProjectScanModel,
    ) -> Result<Vec<PromptMemoryProjectRowModel>, rbatis::Error> {
        rbatis::impled!()
    }
}
