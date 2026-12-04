use super::*;
use crate::domain::project_tree::{ProjectStats, ProjectTree, SourceRun};
use crate::storage::model::parse_mysql_datetime_from_east8;
use crate::storage::query::UNBOUNDED_SQL_LIMIT;
use std::collections::HashMap;

impl MysqlStore {
    pub(super) async fn project_stats(&self) -> Result<Vec<ProjectStats>> {
        Ok(self.rb.exec_decode(
            "SELECT project,
                CAST(SUM(topics) AS UNSIGNED) AS topic_count,
                CAST(SUM(memories) AS UNSIGNED) AS active_memory_count,
                CAST(SUM(runs) AS UNSIGNED) AS total_runs,
                CAST(SUM(pending) AS UNSIGNED) AS pending_runs
             FROM (
                 SELECT project, SUM(status = 'active') AS topics,
                     0 AS memories, 0 AS runs, 0 AS pending FROM memory_topics GROUP BY project
                 UNION ALL
                 SELECT project, 0, SUM(status = 'active' AND invalid_at IS NULL), 0, 0
                     FROM prompt_memories GROUP BY project
                 UNION ALL
                 SELECT project, 0, 0, COUNT(*), SUM(memory_extracted_at IS NULL)
                     FROM prompt_runs GROUP BY project
             ) AS counts WHERE project IS NOT NULL AND project <> '' GROUP BY project ORDER BY project", vec![]).await?)
    }

    pub(super) async fn project_tree(
        &self,
        project: &str,
        include_inactive: bool,
        q: &str,
    ) -> Result<ProjectTree> {
        let tx = self.transaction().await?;
        let tree = project_tree_in_transaction(&tx, project, include_inactive, q).await?;
        tx.commit().await?;
        Ok(tree)
    }
}

pub(super) async fn project_tree_in_transaction(
    tx: &dyn Executor,
    project: &str,
    include_inactive: bool,
    q: &str,
) -> Result<ProjectTree> {
    let topics = read_topics(tx, project).await?;
    let memories = PromptMemoryMapper::query(
        tx,
        &PromptMemoryReadQuery {
            topic_key: None,
            id: None,
            topic_id: None,
            knowledge_series_id: None,
            scope_key: None,
            project: Some(project.into()),
            status: None,
            include_inactive,
            limit: UNBOUNDED_SQL_LIMIT,
        },
    )
    .await?
    .into_iter()
    .map(|row| row.into_domain())
    .collect::<Result<Vec<_>>>()?;
    #[derive(Deserialize)]
    struct EvidenceRow {
        memory_id: String,
        id: String,
        source: String,
        summary: String,
        outcome: Option<String>,
        created_at: String,
    }
    // Include the original one-to-one binding as well as many-to-many evidence.
    // Project only summaries, never whole conversations, for the tree.
    let rows: Vec<EvidenceRow> = rbatis::decode(tx.query(
        "SELECT links.memory_id, r.id, r.source, COALESCE(NULLIF(r.response_summary, ''), LEFT(r.request_text, 240)) AS summary,
            r.outcome, DATE_FORMAT(r.created_at, '%Y-%m-%d %H:%i:%s.%f') AS created_at
         FROM (
            SELECT m.id AS memory_id, s.prompt_run_id AS run_id FROM prompt_memories m
             JOIN prompt_memory_sources s ON m.id = s.prompt_memory_id WHERE m.project = ?
            UNION
            SELECT m.id, r0.id FROM prompt_memories m
             JOIN prompt_runs r0 ON m.id = r0.prompt_memory_id WHERE m.project = ?
         ) AS links JOIN prompt_runs r ON r.id = links.run_id",
        vec![project.into(), project.into()]).await?)?;
    let mut sources = HashMap::<Uuid, Vec<SourceRun>>::new();
    for row in rows {
        sources
            .entry(row.memory_id.parse()?)
            .or_default()
            .push(SourceRun {
                id: row.id.parse()?,
                source: row.source,
                summary: row.summary,
                outcome: row.outcome,
                created_at: parse_mysql_datetime_from_east8(&row.created_at)?,
            });
    }
    Ok(ProjectTree::build(
        project,
        topics,
        memories,
        sources,
        include_inactive,
        q,
    ))
}

async fn read_topics(tx: &dyn Executor, project: &str) -> Result<Vec<MemoryTopic>> {
    MemoryTopicMapper::query(
        tx,
        &MemoryTopicReadQuery {
            ids: Vec::new(),
            id: None,
            project: Some(project.into()),
            topic_key: None,
            status: None,
            limit: UNBOUNDED_SQL_LIMIT,
        },
    )
    .await?
    .into_iter()
    .map(|row| row.into_domain())
    .collect()
}
