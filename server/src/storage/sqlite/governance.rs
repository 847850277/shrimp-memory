use std::collections::HashSet;

use anyhow::{bail, ensure, Result};
use chrono::Utc;
use rusqlite::{named_params, params, Connection, OptionalExtension};
use uuid::Uuid;

use super::{rows, timestamp};
use crate::domain::{
    deterministic_memory_topic_id,
    governance::{
        curated_topic_fields, missing, unassigned_topics, CurateMemory, MergeTopics,
        TopicMergeResult, UnassignedMemory,
    },
    PromptMemory,
};

/// Resolve aliases inside the same write transaction as insertion. An extractor
/// that started before a merge can finish safely after the curator commits.
pub(super) fn resolve_topic(db: &Connection, memory: &PromptMemory) -> Result<Option<Uuid>> {
    const SQL: &str = "SELECT status, json_extract(metadata, '$.merged_into_topic_id')
        FROM memory_topics WHERE id = ? AND project = ?";
    let mut topic = memory.topic_id;
    let mut seen = HashSet::new();
    while let Some(id) = topic {
        ensure!(seen.insert(id), "cycle in merged topics");
        let alias = db
            .query_row(SQL, params![id.to_string(), memory.project], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .optional()?;
        match alias {
            Some((status, Some(next))) if status == "archived" => topic = Some(next.parse()?),
            Some((status, _)) if status != "active" => {
                bail!("topic is archived without a merge target")
            }
            None if seen.len() > 1 => bail!("missing merged topic in project"),
            _ => break,
        }
    }
    Ok(topic)
}

fn activate_topic(
    db: &Connection,
    project: &str,
    key: &str,
    title: Option<&str>,
    description: Option<&str>,
) -> Result<Uuid> {
    const SQL: &str = "INSERT INTO memory_topics
        (id, project, topic_key, title, description, status, metadata, created_at, updated_at)
        VALUES (?1, ?2, ?3, coalesce(?4, ?3), ?5, 'active', ?6, utc_now(), utc_now())
        ON CONFLICT(project, topic_key) DO UPDATE SET title = coalesce(?4, title), description = coalesce(?5, description),
            status = 'active', metadata = json_patch(CASE WHEN json_type(metadata, '$.merged_into_topic_id') IS NULL
                THEN metadata ELSE json_remove(metadata, '$.merged_into_topic_id', '$.reason') END, excluded.metadata), updated_at = utc_now()
        WHERE status <> 'active' OR json_type(metadata, '$.merged_into_topic_id') IS NOT NULL
           OR (?4 IS NOT NULL AND (title COLLATE BINARY IS NOT ?4 OR json_extract(metadata, '$.curated_title') IS NOT 1))
           OR (?5 IS NOT NULL AND (description IS NOT ?5 OR json_extract(metadata, '$.curated_description') IS NOT 1))";
    let id = deterministic_memory_topic_id(project, key);
    let fields = serde_json::to_string(&curated_topic_fields(title, description))?;
    db.execute(
        SQL,
        params![id.to_string(), project, key, title, description, fields],
    )?;
    let actual: String = db.query_row(
        "SELECT id FROM memory_topics WHERE project = ? AND topic_key = ?",
        params![project, key],
        |row| row.get(0),
    )?;
    ensure!(
        actual == id.to_string(),
        "topic has an inconsistent deterministic ID"
    );
    Ok(id)
}

pub(super) fn curate(db: &Connection, id: Uuid, patch: CurateMemory) -> Result<PromptMemory> {
    const SQL: &str = "UPDATE prompt_memories SET
        status = coalesce(:status, status),
        invalid_at = CASE WHEN :status IS NULL THEN invalid_at ELSE :invalid_at END,
        superseded_by = CASE WHEN :status IS NULL THEN superseded_by ELSE :replacement END,
        verification_status = coalesce(:verification, verification_status),
        environment = coalesce(:environment, environment),
        remark = CASE WHEN :set_remark THEN :remark ELSE remark END,
        topic_id = coalesce(:topic, topic_id), revision_no = revision_no + 1, updated_at = utc_now()
        WHERE id = :id RETURNING *";
    let get = |id: Uuid| {
        db.query_row(
            "SELECT * FROM prompt_memories WHERE id = ?",
            [id.to_string()],
            rows::prompt_memory,
        )
        .optional()
    };
    let mut memory = get(id)?.ok_or_else(|| missing("记忆", id))?;
    let replacement = patch.superseded_by.map(get).transpose()?.flatten();
    patch.check_replacement(&memory, replacement.as_ref())?;
    let topic = patch
        .topic_key
        .as_deref()
        .map(|key| {
            activate_topic(
                db,
                patch.project_for_move(&memory)?,
                key,
                patch.topic_title.as_deref(),
                None,
            )
        })
        .transpose()?;
    patch.apply(&mut memory, topic, Utc::now());
    Ok(db.query_row(
        SQL,
        named_params! {
            ":status": patch.status,
            ":invalid_at": memory.invalid_at.map(timestamp),
            ":replacement": memory.superseded_by.map(|id| id.to_string()),
            ":verification": patch.verification_status,
            ":environment": patch.environment,
            ":set_remark": patch.remark.is_some(),
            ":remark": memory.remark,
            ":topic": topic.map(|id| id.to_string()),
            ":id": id.to_string(),
        },
        rows::prompt_memory,
    )?)
}

pub(super) fn merge(db: &Connection, req: MergeTopics) -> Result<TopicMergeResult> {
    const UNASSIGNED: &str = "SELECT id, scope_key, CASE WHEN json_type(metadata, '$.topic_key')='text'
            THEN json_extract(metadata, '$.topic_key') END, CASE WHEN json_type(metadata, '$.topic_title')='text'
            THEN json_extract(metadata, '$.topic_title') END
        FROM prompt_memories WHERE project = ? AND nullif(topic_id, '') IS NULL ORDER BY created_at, id";
    const MOVE_REGISTERED: &str = "UPDATE prompt_memories SET revision_no = revision_no + 1, topic_id = ?, updated_at = utc_now() WHERE project = ? AND topic_id = ?";
    const ARCHIVE: &str = "UPDATE memory_topics
        SET status = 'archived', metadata = json_set(metadata, '$.merged_into_topic_id', ?1, '$.reason', ?2),
            updated_at = utc_now()
        WHERE project = ?3 AND id = ?4 AND (status <> 'archived'
            OR json_extract(metadata, '$.merged_into_topic_id') IS NOT ?1
            OR json_type(metadata, '$.reason') IS NULL OR json_extract(metadata, '$.reason') IS NOT ?2)";
    let topics = rows(
        db,
        "SELECT id,topic_key FROM memory_topics WHERE project=?",
        [&req.project],
        |r| Ok((rows::uuid(r, "id")?, r.get::<_, String>("topic_key")?)),
    )?;
    let legacy = rows(db, UNASSIGNED, [&req.project], |r| {
        Ok(UnassignedMemory {
            id: rows::uuid(r, "id")?,
            scope_key: r.get(1)?,
            metadata_key: r.get(2)?,
            metadata_title: r.get(3)?,
        })
    })?;
    let inferred = unassigned_topics(&req.project, legacy);
    let sources = req.source_ids(
        inferred
            .iter()
            .map(|(id, t)| (*id, t.key.as_str()))
            .chain(topics.iter().map(|(id, k)| (*id, k.as_str()))),
        deterministic_memory_topic_id(&req.project, &req.target_topic_key),
    )?;
    let target = activate_topic(
        db,
        &req.project,
        &req.target_topic_key,
        req.target_topic_title.as_deref(),
        req.target_description.as_deref(),
    )?;
    let target_text = target.to_string();
    let mut moved = 0;
    let mut move_legacy = db
        .prepare_cached("UPDATE prompt_memories SET topic_id=?, updated_at=utc_now() WHERE id=?")?;
    for id in &sources {
        if let Some(legacy) = inferred.get(id) {
            if !topics.iter().any(|(known, _)| known == id) {
                activate_topic(db, &req.project, &legacy.key, legacy.title.as_deref(), None)?;
            }
            for memory in &legacy.memories {
                moved += move_legacy.execute(params![target_text, memory.to_string()])?;
            }
        }
        moved += db.execute(
            MOVE_REGISTERED,
            params![target_text, req.project, id.to_string()],
        )?;
        db.execute(
            ARCHIVE,
            params![target_text, req.reason, req.project, id.to_string()],
        )?;
    }
    Ok(TopicMergeResult {
        target_topic_id: target,
        source_topic_ids: sources,
        moved_memories: moved as u64,
    })
}
