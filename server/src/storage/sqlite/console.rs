use std::collections::HashMap;

use anyhow::Result;
use rusqlite::Connection;

use super::{read, rows};
use crate::domain::project_tree::{ProjectStats, ProjectTree, SourceRun};
use crate::storage::{MemoryTopicReadQuery, PromptMemoryReadQuery};

pub(super) fn stats(db: &Connection) -> Result<Vec<ProjectStats>> {
    const SQL: &str = "SELECT project, sum(topics), sum(memories), sum(runs), sum(pending) FROM (
        SELECT project, sum(status='active') AS topics, 0 AS memories, 0 AS runs, 0 AS pending FROM memory_topics GROUP BY project
        UNION ALL SELECT project, 0, sum(status='active' AND invalid_at IS NULL), 0, 0 FROM prompt_memories GROUP BY project
        UNION ALL SELECT project, 0, 0, count(*), sum(memory_extracted_at IS NULL) FROM prompt_runs GROUP BY project
        ) WHERE project IS NOT NULL AND project<>'' GROUP BY project ORDER BY project";
    rows(db, SQL, [], |r| {
        Ok(ProjectStats {
            project: r.get(0)?,
            topic_count: r.get(1)?,
            active_memory_count: r.get(2)?,
            total_runs: r.get(3)?,
            pending_runs: r.get(4)?,
        })
    })
}

pub(super) fn tree(
    db: &Connection,
    project: &str,
    include_inactive: bool,
    q: &str,
) -> Result<ProjectTree> {
    const SQL: &str = "WITH links(memory_id, run_id) AS (
        SELECT m.id, s.prompt_run_id FROM prompt_memories m JOIN prompt_memory_sources s ON m.id = s.prompt_memory_id WHERE m.project = ?1
        UNION SELECT m.id, r.id FROM prompt_memories m JOIN prompt_runs r ON r.prompt_memory_id = m.id WHERE m.project = ?1)
        SELECT links.memory_id, r.id, r.source, coalesce(nullif(r.response_summary, ''), substr(r.request_text, 1, 240)) AS summary,
            r.outcome, r.created_at FROM links JOIN prompt_runs r ON r.id = links.run_id";
    let topics = read::topics(
        db,
        &MemoryTopicReadQuery {
            ids: vec![],
            id: None,
            project: Some(project.into()),
            topic_key: None,
            status: None,
            limit: u64::MAX,
        },
    )?;
    let memories = read::memories(
        db,
        &PromptMemoryReadQuery {
            topic_key: None,
            id: None,
            topic_id: None,
            knowledge_series_id: None,
            scope_key: None,
            project: Some(project.into()),
            status: None,
            include_inactive,
            limit: u64::MAX,
        },
    )?;
    let evidence = rows(db, SQL, [project], |r| {
        Ok((
            rows::uuid(r, "memory_id")?,
            SourceRun {
                id: rows::uuid(r, "id")?,
                source: r.get("source")?,
                summary: r.get("summary")?,
                outcome: r.get("outcome")?,
                created_at: r.get("created_at")?,
            },
        ))
    })?;
    let mut sources = HashMap::<_, Vec<_>>::new();
    for (memory, run) in evidence {
        sources.entry(memory).or_default().push(run);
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
