use super::{rows, timestamp};
use crate::{domain::PromptMemory, storage::PromptMemoryTopicAssignment};
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use uuid::Uuid;

pub(super) fn projects(db: &mut Connection) -> Result<Vec<String>> {
    Ok(db.prepare("SELECT DISTINCT project FROM prompt_memories WHERE topic_id IS NULL AND status='active' AND invalid_at IS NULL AND project IS NOT NULL AND trim(project)<>'' ORDER BY project")?
        .query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(super) fn memories(db: &Connection, project: &str, limit: u64) -> Result<Vec<PromptMemory>> {
    Ok(db.prepare(&format!("SELECT {} FROM prompt_memories WHERE project=? AND topic_id IS NULL AND status='active' AND invalid_at IS NULL ORDER BY updated_at,id LIMIT ?", rows::MEMORY_COLUMNS))?
        .query_map(params![project,limit], rows::prompt_memory)?.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(super) fn counts(db: &Connection, project: &str) -> Result<HashMap<Uuid, u64>> {
    Ok(db.prepare("SELECT topic_id,COUNT(*) AS count FROM prompt_memories WHERE project=? AND topic_id IS NOT NULL AND status='active' AND invalid_at IS NULL GROUP BY topic_id")?
        .query_map([project], |r| Ok((rows::uuid(r,"topic_id")?,r.get(1)?)))?.collect::<rusqlite::Result<HashMap<_,_>>>()?)
}

pub(super) fn bind(
    db: &Connection,
    project: &str,
    assignments: &[PromptMemoryTopicAssignment],
) -> Result<Vec<(Uuid, Uuid)>> {
    let mut bound = Vec::new();
    for a in assignments {
        if a.topic.project != project
            || a.topic.status != "active"
            || a.topic.topic_key.trim().is_empty()
            || a.topic.title.trim().is_empty()
        {
            continue;
        }
        let eligible: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM prompt_memories WHERE id=? AND project=? AND topic_id IS NULL AND status='active' AND invalid_at IS NULL AND revision_no=?)",
            params![a.memory_id.to_string(),project,a.expected_revision_no], |r| r.get(0))?;
        if !eligible {
            continue;
        }
        // A pre-existing (project,key) can have a different UUID. Never overwrite its title/curation.
        db.execute("INSERT INTO memory_topics(id,project,topic_key,title,description,status,metadata,created_at,updated_at) VALUES(?,?,?,?,?,'active',?,?,?) ON CONFLICT DO NOTHING",
            params![a.topic.id.to_string(),project,a.topic.topic_key,a.topic.title,a.topic.description,a.topic.metadata.to_string(),timestamp(a.topic.created_at),timestamp(a.topic.created_at)])?;
        let topic: Option<String> = db
            .query_row(
                "SELECT id FROM memory_topics WHERE project=? AND topic_key=? AND status='active'",
                params![project, a.topic.topic_key],
                |r| r.get(0),
            )
            .optional()?;
        let Some(topic) = topic else {
            continue;
        };
        let n=db.execute("UPDATE prompt_memories SET topic_id=? WHERE id=? AND project=? AND topic_id IS NULL AND status='active' AND invalid_at IS NULL AND revision_no=?",
            params![topic,a.memory_id.to_string(),project,a.expected_revision_no])?;
        if n == 1 {
            bound.push((a.memory_id, topic.parse()?));
        }
    }
    Ok(bound)
}
