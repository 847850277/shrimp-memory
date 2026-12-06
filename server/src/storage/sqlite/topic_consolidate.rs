use super::{rows, timestamp};
use crate::{
    domain::MemoryTopic,
    storage::{TopicConsolidation, TopicSnapshot},
};
use anyhow::Result;
use rusqlite::{params, params_from_iter, Connection};

pub(super) fn projects(db: &Connection) -> Result<Vec<String>> {
    Ok(db.prepare("SELECT DISTINCT project FROM memory_topics WHERE status='active' AND trim(project)<>'' ORDER BY project")?
        .query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn load(db: &Connection, project: &str) -> Result<(TopicSnapshot, Vec<MemoryTopic>)> {
    let topics = db.prepare("SELECT id,project,topic_key,title,description,status,metadata,created_at FROM memory_topics WHERE project=? ORDER BY id")?
        .query_map([project], rows::memory_topic)?.collect::<rusqlite::Result<Vec<_>>>()?;
    let memories = db.prepare(&format!("SELECT {} FROM prompt_memories WHERE project=? AND topic_id IS NOT NULL AND status='active' AND invalid_at IS NULL ORDER BY id", rows::MEMORY_COLUMNS))?
        .query_map([project], rows::prompt_memory)?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((
        TopicSnapshot::new(project, topics.clone(), memories),
        topics,
    ))
}

/// Called only inside SqliteStore::write's IMMEDIATE transaction.
pub(super) fn apply(db: &Connection, plan: &TopicConsolidation) -> Result<()> {
    let project = &plan.snapshot.project;
    let (current, all_topics) = load(db, project)?;
    plan.validate_current(&current, &all_topics)?;
    if !plan.changed {
        for topic in &plan.topics {
            db.execute("UPDATE memory_topics SET metadata=?,updated_at=updated_at WHERE project=? AND id=?",
                params![topic.metadata.to_string(),project,topic.id.to_string()])?;
        }
        return Ok(());
    }
    let ids: Vec<_> = plan
        .snapshot
        .topics
        .iter()
        .map(|t| t.id.to_string())
        .collect();
    // Bounded placeholder lists work even with SQLite's older variable limit.
    for chunk in ids.chunks(500) {
        let slots = vec!["?"; chunk.len()].join(",");
        db.execute(&format!("UPDATE prompt_memories SET topic_id=NULL,updated_at=updated_at WHERE project=? AND topic_id IN ({slots})"),
            params_from_iter(std::iter::once(project).chain(chunk.iter())))?;
    }
    for chunk in ids.chunks(500) {
        let slots = vec!["?"; chunk.len()].join(",");
        db.execute(
            &format!("DELETE FROM memory_topics WHERE project=? AND id IN ({slots})"),
            params_from_iter(std::iter::once(project).chain(chunk.iter())),
        )?;
    }
    for topic in &plan.topics {
        db.execute("INSERT INTO memory_topics(id,project,topic_key,title,description,status,metadata,created_at,updated_at) VALUES(?,?,?,?,?,'active',?,?,utc_now()) ON CONFLICT DO UPDATE SET title=excluded.title,description=excluded.description,status=excluded.status,metadata=excluded.metadata,updated_at=excluded.updated_at",
            params![topic.id.to_string(),project,topic.topic_key,topic.title,topic.description,topic.metadata.to_string(),timestamp(topic.created_at)])?;
    }
    for (memory, topic) in &plan.bindings {
        let count = db.execute(
            "UPDATE prompt_memories SET topic_id=?,updated_at=updated_at WHERE project=? AND id=?",
            params![topic.to_string(), project, memory.to_string()],
        )?;
        anyhow::ensure!(count == 1, "snapshot memory disappeared during apply");
    }
    Ok(())
}
