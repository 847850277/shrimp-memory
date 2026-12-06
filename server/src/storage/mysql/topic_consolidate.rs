use crate::{
    domain::MemoryTopic,
    storage::{
        model::{format_mysql_datetime, MemoryTopicRowModel, PromptMemoryRowModel},
        TopicConsolidation, TopicSnapshot,
    },
};
use anyhow::Result;
use rbatis::executor::Executor;
use rbs::Value;
use serde::Deserialize;

pub(super) async fn projects(db: &dyn Executor) -> Result<Vec<String>> {
    #[derive(Deserialize)]
    struct Row {
        project: String,
    }
    let rows: Vec<Row> = rbatis::decode(db.query("SELECT DISTINCT project FROM memory_topics WHERE status='active' AND TRIM(project)<>'' ORDER BY project",vec![]).await?)?;
    Ok(rows.into_iter().map(|r| r.project).collect())
}

pub(super) async fn load(
    db: &dyn Executor,
    project: &str,
    lock: bool,
) -> Result<(TopicSnapshot, Vec<MemoryTopic>)> {
    let suffix = if lock { " FOR UPDATE" } else { "" };
    let topics: Vec<MemoryTopicRowModel> = rbatis::decode(db.query(&format!("SELECT id,project,topic_key,title,description,status,CAST(metadata AS CHAR) AS metadata,DATE_FORMAT(created_at,'%Y-%m-%d %H:%i:%s.%f') AS created_at FROM memory_topics WHERE project=? ORDER BY id{suffix}"),vec![project.into()]).await?)?;
    let topics = topics
        .into_iter()
        .map(|t| t.into_domain())
        .collect::<Result<Vec<_>>>()?;
    let memories: Vec<PromptMemoryRowModel> = rbatis::decode(db.query(&format!("SELECT id,topic_id,revision_no,scope_key,project,title,prompt,rationale,remark,status,DATE_FORMAT(invalid_at,'%Y-%m-%d %H:%i:%s.%f') AS invalid_at,superseded_by,CAST(metadata AS CHAR) AS metadata,DATE_FORMAT(created_at,'%Y-%m-%d %H:%i:%s.%f') AS created_at,DATE_FORMAT(updated_at,'%Y-%m-%d %H:%i:%s.%f') AS updated_at FROM prompt_memories WHERE project=? AND topic_id IS NOT NULL AND status='active' AND invalid_at IS NULL ORDER BY id{suffix}"),vec![project.into()]).await?)?;
    let memories = memories
        .into_iter()
        .map(|m| m.into_domain())
        .collect::<Result<Vec<_>>>()?;
    Ok((
        TopicSnapshot::new(project, topics.clone(), memories),
        topics,
    ))
}

/// The caller owns a rollback-on-drop transaction. Validate under row/range locks
/// before clearing any binding; concurrent additions outside the snapshot survive.
pub(super) async fn apply(tx: &dyn Executor, plan: &TopicConsolidation) -> Result<()> {
    let project = &plan.snapshot.project;
    let (current, all_topics) = load(tx, project, true).await?;
    plan.validate_current(&current, &all_topics)?;
    if !plan.changed {
        for topic in &plan.topics {
            tx.exec("UPDATE memory_topics SET metadata=?,updated_at=updated_at WHERE project=? AND id=?",
                vec![topic.metadata.to_string().into(),project.clone().into(),topic.id.to_string().into()]).await?;
        }
        return Ok(());
    }
    let ids: Vec<_> = plan
        .snapshot
        .topics
        .iter()
        .map(|t| t.id.to_string())
        .collect();
    for chunk in ids.chunks(500) {
        let slots = vec!["?"; chunk.len()].join(",");
        let args = std::iter::once(project)
            .chain(chunk.iter())
            .cloned()
            .map(Value::from)
            .collect();
        tx.exec(&format!("UPDATE prompt_memories SET topic_id=NULL,updated_at=updated_at WHERE project=? AND topic_id IN ({slots})"),args).await?;
    }
    for chunk in ids.chunks(500) {
        let slots = vec!["?"; chunk.len()].join(",");
        let args = std::iter::once(project)
            .chain(chunk.iter())
            .cloned()
            .map(Value::from)
            .collect();
        tx.exec(
            &format!("DELETE FROM memory_topics WHERE project=? AND id IN ({slots})"),
            args,
        )
        .await?;
    }
    for topic in &plan.topics {
        tx.exec("INSERT INTO memory_topics(id,project,topic_key,title,description,status,metadata,created_at,updated_at) VALUES(?,?,?,?,?,'active',?,?,CURRENT_TIMESTAMP(6)) ON DUPLICATE KEY UPDATE title=VALUES(title),description=VALUES(description),status=VALUES(status),metadata=VALUES(metadata),updated_at=VALUES(updated_at)",
            vec![topic.id.to_string().into(),project.clone().into(),topic.topic_key.clone().into(),topic.title.clone().into(),topic.description.clone().map(Into::into).unwrap_or(Value::Null),topic.metadata.to_string().into(),format_mysql_datetime(topic.created_at).into()]).await?;
        // MySQL's accent-insensitive unique key can collide with legacy keys
        // that Rust's ASCII comparison cannot detect. Roll back any such upsert.
        #[derive(Deserialize)]
        struct Inserted {
            id: String,
            topic_key: String,
        }
        let saved: Vec<Inserted> = rbatis::decode(
            tx.query(
                "SELECT id,topic_key FROM memory_topics WHERE project=? AND topic_key=? FOR SHARE",
                vec![project.clone().into(), topic.topic_key.clone().into()],
            )
            .await?,
        )?;
        anyhow::ensure!(
            saved.len() == 1
                && saved[0].id == topic.id.to_string()
                && saved[0].topic_key == topic.topic_key,
            "output key collided with a topic outside snapshot"
        );
    }
    for (memory, topic) in &plan.bindings {
        let result = tx.exec("UPDATE prompt_memories SET topic_id=?,updated_at=updated_at WHERE project=? AND id=?",
            vec![topic.to_string().into(),project.clone().into(),memory.to_string().into()]).await?;
        anyhow::ensure!(
            result.rows_affected == 1,
            "snapshot memory disappeared during apply"
        );
    }
    Ok(())
}
