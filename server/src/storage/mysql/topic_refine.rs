use crate::storage::{
    model::{deserialize_optional_uuid, format_mysql_datetime},
    PromptMemoryTopicAssignment,
};
use anyhow::Result;
use rbatis::executor::Executor;
use serde::Deserialize;
use std::collections::HashMap;
use uuid::Uuid;

pub(super) async fn projects(db: &dyn Executor) -> Result<Vec<String>> {
    #[derive(Deserialize)]
    struct Row {
        project: String,
    }
    let rows:Vec<Row>=rbatis::decode(db.query("SELECT DISTINCT project FROM prompt_memories WHERE topic_id IS NULL AND status='active' AND invalid_at IS NULL AND project IS NOT NULL AND TRIM(project)<>'' ORDER BY project",vec![]).await?)?;
    Ok(rows.into_iter().map(|r| r.project).collect())
}

pub(super) async fn counts(db: &dyn Executor, project: &str) -> Result<HashMap<Uuid, u64>> {
    #[derive(Deserialize)]
    struct Row {
        topic_id: String,
        count: u64,
    }
    let rows:Vec<Row>=rbatis::decode(db.query("SELECT topic_id,COUNT(*) AS count FROM prompt_memories WHERE project=? AND topic_id IS NOT NULL AND status='active' AND invalid_at IS NULL GROUP BY topic_id",vec![project.into()]).await?)?;
    rows.into_iter()
        .map(|r| Ok((r.topic_id.parse()?, r.count)))
        .collect()
}

pub(super) async fn bind(
    tx: &dyn Executor,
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
        #[derive(Deserialize)]
        struct Card {
            project: Option<String>,
            revision_no: u32,
            #[serde(deserialize_with = "deserialize_optional_uuid")]
            topic_id: Option<Uuid>,
        }
        let rows:Vec<Card>=rbatis::decode(tx.query("SELECT project,revision_no,topic_id FROM prompt_memories WHERE id=? AND status='active' AND invalid_at IS NULL FOR UPDATE",vec![a.memory_id.to_string().into()]).await?)?;
        if !rows.first().is_some_and(|r| {
            r.project.as_deref() == Some(project)
                && r.topic_id.is_none()
                && r.revision_no == a.expected_revision_no
        }) {
            continue;
        }
        tx.exec("INSERT INTO memory_topics(id,project,topic_key,title,description,status,metadata,created_at,updated_at) VALUES(?,?,?,?,?,'active',?,?,?) ON DUPLICATE KEY UPDATE id=id",
            vec![a.topic.id.to_string().into(),project.into(),a.topic.topic_key.clone().into(),a.topic.title.clone().into(),a.topic.description.clone().map(Into::into).unwrap_or(rbs::Value::Null),a.topic.metadata.to_string().into(),format_mysql_datetime(a.topic.created_at).into(),format_mysql_datetime(a.topic.created_at).into()]).await?;
        #[derive(Deserialize)]
        struct Topic {
            id: String,
            project: String,
        }
        let topics:Vec<Topic>=rbatis::decode(tx.query("SELECT id,project FROM memory_topics WHERE project=? AND topic_key=? AND status='active' FOR SHARE",vec![project.into(),a.topic.topic_key.clone().into()]).await?)?;
        let Some(topic) = topics.first().filter(|t| t.project == project) else {
            continue;
        };
        // Suppress ON UPDATE CURRENT_TIMESTAMP: classification is not a knowledge revision.
        let n=tx.exec("UPDATE prompt_memories SET topic_id=?,updated_at=updated_at WHERE id=? AND project=? AND topic_id IS NULL AND status='active' AND invalid_at IS NULL AND revision_no=?",
            vec![topic.id.clone().into(),a.memory_id.to_string().into(),project.into(),a.expected_revision_no.into()]).await?;
        if n.rows_affected == 1 {
            bound.push((a.memory_id, topic.id.parse()?));
        }
    }
    Ok(bound)
}
