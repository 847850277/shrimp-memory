use anyhow::Result;

use crate::{
    storage::model::{MemoryTopicRowModel, MemoryTopicUpsertModel},
    storage::query::MemoryTopicReadQuery,
};

/// `memory_topics` 表的 SQL 映射器。
pub(crate) struct MemoryTopicMapper;

#[rbatis::html_sql("src/storage/mapper/memory_topic_mapper.html")]
impl MemoryTopicMapper {
    pub(crate) async fn bootstrap(
        rb: &dyn rbatis::executor::Executor,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn upsert(
        rb: &dyn rbatis::executor::Executor,
        args: &MemoryTopicUpsertModel,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }

    pub(crate) async fn query(
        rb: &dyn rbatis::executor::Executor,
        query: &MemoryTopicReadQuery,
    ) -> Result<Vec<MemoryTopicRowModel>, rbatis::Error> {
        rbatis::impled!()
    }
}
