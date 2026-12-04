use anyhow::Result;

/// 保留旧版冻结表的建表入口，供已有数据库兼容使用。
pub(crate) struct PromptMemoryExtractClusterFreezeMapper;

#[rbatis::html_sql("src/storage/mapper/prompt_memory_extract_cluster_freeze_mapper.html")]
impl PromptMemoryExtractClusterFreezeMapper {
    pub(crate) async fn bootstrap(
        rb: &dyn rbatis::executor::Executor,
    ) -> Result<rbatis::rbdc::db::ExecResult, rbatis::Error> {
        rbatis::impled!()
    }
}
