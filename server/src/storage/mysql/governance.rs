use std::collections::HashSet;

use super::*;
use crate::domain::{
    deterministic_memory_topic_id,
    governance::{
        curated_topic_fields, missing, unassigned_topics, CurateMemory, MergeTopics,
        TopicMergeResult, UnassignedMemory,
    },
};
use crate::storage::model::{deserialize_optional_uuid, format_mysql_datetime};
use rbatis::executor::RBatisTxExecutorGuard;

fn nullable(value: Option<impl Into<Value>>) -> Value {
    value.map(Into::into).unwrap_or(Value::Null)
}

impl MysqlStore {
    pub(super) async fn transaction(&self) -> Result<RBatisTxExecutorGuard, rbatis::Error> {
        Ok(self.rb.acquire_begin().await?.defer_async(|tx| async move {
            if !tx.done() {
                let _ = tx.rollback().await;
            }
        }))
    }

    pub(super) async fn curate(&self, id: Uuid, patch: &CurateMemory) -> Result<PromptMemory> {
        let tx = self.transaction().await?;
        let memory = curate_in_transaction(&tx, id, patch).await?;
        tx.commit().await?;
        Ok(memory)
    }

    pub(super) async fn merge(&self, request: &MergeTopics) -> Result<TopicMergeResult> {
        let tx = self.transaction().await?;
        let result = merge_in_transaction(&tx, request).await?;
        tx.commit().await?;
        Ok(result)
    }

    // A worker may still hold a pre-merge topic ID after an LLM call. Resolve the
    // alias and keep its row lock until insertion, so a concurrent merge includes it.
    pub(super) async fn insert_with_current_topic(
        &self,
        memory: &PromptMemory,
    ) -> Result<Option<Uuid>, rbatis::Error> {
        let tx = self.transaction().await?;
        let saved = insert_in_transaction(&tx, memory).await?;
        tx.commit().await?;
        Ok(saved)
    }
}

pub(super) async fn insert_in_transaction(
    tx: &dyn Executor,
    memory: &PromptMemory,
) -> Result<Option<Uuid>, rbatis::Error> {
    let mut record = memory.clone();
    let mut seen = HashSet::new();
    while let Some(id) = record.topic_id {
        if !seen.insert(id) {
            return Err(rbatis::Error::from("cycle in merged topics"));
        }
        #[derive(Deserialize)]
        struct TopicAlias {
            status: String,
            #[serde(deserialize_with = "deserialize_optional_uuid")]
            next_id: Option<Uuid>,
        }
        let rows: Vec<TopicAlias> = rbatis::decode(
            tx.query(
                "SELECT status, CASE WHEN status = 'archived' THEN
            JSON_UNQUOTE(JSON_EXTRACT(metadata, '$.merged_into_topic_id')) END AS next_id
            FROM memory_topics WHERE id = ? AND project = ? FOR SHARE",
                vec![id.to_string().into(), nullable(memory.project.clone())],
            )
            .await?,
        )?;
        match rows.first() {
            Some(TopicAlias {
                next_id: Some(next),
                ..
            }) => record.topic_id = Some(*next),
            Some(row) if row.status != "active" => {
                return Err(rbatis::Error::from(
                    "topic is archived without a merge target",
                ))
            }
            None if seen.len() > 1 => {
                return Err(rbatis::Error::from("missing merged topic in project"))
            }
            _ => break,
        }
    }
    let args = PromptMemoryInsertModel::from_domain(&record)
        .map_err(|e| rbatis::Error::from(e.to_string()))?;
    PromptMemoryMapper::insert(tx, &args).await?;
    #[derive(Deserialize)]
    struct SavedTopic {
        #[serde(deserialize_with = "deserialize_optional_uuid")]
        topic_id: Option<Uuid>,
    }
    // An idempotent insert may encounter a memory already moved by a curator.
    let rows: Vec<SavedTopic> = rbatis::decode(
        tx.query(
            "SELECT topic_id FROM prompt_memories WHERE id = ?",
            vec![memory.id.to_string().into()],
        )
        .await?,
    )?;
    let saved = rows
        .first()
        .ok_or_else(|| rbatis::Error::from("missing inserted memory"))?
        .topic_id;
    Ok(saved)
}

pub(super) async fn curate_in_transaction(
    tx: &dyn Executor,
    id: Uuid,
    patch: &CurateMemory,
) -> Result<PromptMemory> {
    // Lock both records before the first consistent read, in a fixed order.
    let mut ids = vec![id];
    ids.extend(patch.superseded_by);
    ids.sort();
    for locked in ids {
        tx.query(
            "SELECT id FROM prompt_memories WHERE id = ? FOR UPDATE",
            vec![locked.to_string().into()],
        )
        .await?;
    }
    let mut memory = read_memory(tx, id)
        .await?
        .ok_or_else(|| missing("记忆", id))?;
    let replacement = match patch.superseded_by {
        Some(other) => read_memory(tx, other).await?,
        None => None,
    };
    patch.check_replacement(&memory, replacement.as_ref())?;
    let topic = match patch.topic_key.as_deref() {
        Some(key) => Some(
            activate_topic(
                tx,
                patch.project_for_move(&memory)?,
                key,
                patch.topic_title.as_deref(),
                None,
            )
            .await?,
        ),
        None => None,
    };
    patch.apply(&mut memory, topic, Utc::now());
    let status_changed = patch.status.is_some();
    let args = vec![
        nullable(patch.status.as_deref()),
        status_changed.into(),
        nullable(memory.invalid_at.map(format_mysql_datetime)),
        status_changed.into(),
        nullable(memory.superseded_by.map(|u| u.to_string())),
        nullable(patch.verification_status.as_deref()),
        nullable(patch.environment.as_deref()),
        patch.remark.is_some().into(),
        nullable(memory.remark.as_deref()),
        nullable(topic.map(|u| u.to_string())),
        id.to_string().into(),
    ];
    tx.exec(
        "UPDATE prompt_memories SET status = COALESCE(?, status), invalid_at = IF(?, ?, invalid_at),
           superseded_by = IF(?, ?, superseded_by), verification_status = COALESCE(?, verification_status),
           environment = COALESCE(?, environment), remark = IF(?, ?, remark), topic_id = COALESCE(?, topic_id), revision_no = revision_no + 1
         WHERE id = ?",
        args,
    ).await?;
    let memory = read_memory(tx, id)
        .await?
        .ok_or_else(|| missing("记忆", id))?;
    Ok(memory)
}

pub(super) async fn merge_in_transaction(
    tx: &dyn Executor,
    request: &MergeTopics,
) -> Result<TopicMergeResult> {
    #[derive(Deserialize)]
    struct CatalogRow {
        id: Uuid,
        topic_key: String,
    }
    let topics: Vec<CatalogRow> = rbatis::decode(
        tx.query(
            "SELECT id, topic_key FROM memory_topics WHERE project = ? ORDER BY id FOR UPDATE",
            vec![request.project.clone().into()],
        )
        .await?,
    )?;
    let target = deterministic_memory_topic_id(&request.project, &request.target_topic_key);
    let legacy_rows: Vec<UnassignedMemory> = rbatis::decode(
        tx.query(
            "SELECT id, scope_key,
             CASE WHEN JSON_TYPE(JSON_EXTRACT(metadata, '$.topic_key')) = 'STRING'
                  THEN JSON_UNQUOTE(JSON_EXTRACT(metadata, '$.topic_key')) END AS metadata_key,
             CASE WHEN JSON_TYPE(JSON_EXTRACT(metadata, '$.topic_title')) = 'STRING'
                  THEN JSON_UNQUOTE(JSON_EXTRACT(metadata, '$.topic_title')) END AS metadata_title
         FROM prompt_memories WHERE project = ? AND (topic_id IS NULL OR topic_id = '')
         ORDER BY created_at, id FOR UPDATE",
            vec![request.project.as_str().into()],
        )
        .await?,
    )?;
    let inferred = unassigned_topics(&request.project, legacy_rows);
    let catalog = inferred
        .iter()
        .map(|(id, t)| (*id, t.key.as_str()))
        .chain(topics.iter().map(|t| (t.id, t.topic_key.as_str())));
    let source_ids = request.source_ids(catalog, target)?;
    activate_topic(
        tx,
        &request.project,
        &request.target_topic_key,
        request.target_topic_title.as_deref(),
        request.target_description.as_deref(),
    )
    .await?;
    let mut moved = 0;
    for id in &source_ids {
        if let Some(legacy) = inferred.get(id) {
            if !topics.iter().any(|t| t.id == *id) {
                activate_topic(
                    tx,
                    &request.project,
                    &legacy.key,
                    legacy.title.as_deref(),
                    None,
                )
                .await?;
            }
            for batch in legacy.memories.chunks(500) {
                let placeholders = vec!["?"; batch.len()].join(", ");
                let sql = format!("UPDATE prompt_memories SET revision_no = revision_no + 1, topic_id = ? WHERE project = ? AND (topic_id IS NULL OR topic_id = '') AND id IN ({placeholders})");
                let mut args = vec![target.to_string().into(), request.project.as_str().into()];
                args.extend(batch.iter().map(|id| Value::from(id.to_string())));
                moved += tx.exec(&sql, args).await?.rows_affected;
            }
        }
        moved += tx
            .exec(
                "UPDATE prompt_memories SET revision_no = revision_no + 1, topic_id = ? WHERE project = ? AND topic_id = ?",
                vec![
                    target.to_string().into(),
                    request.project.clone().into(),
                    id.to_string().into(),
                ],
            )
            .await?
            .rows_affected;
        tx.exec(
            "UPDATE memory_topics SET status = 'archived',
                     metadata = JSON_SET(metadata, '$.merged_into_topic_id', ?, '$.reason', ?)
                     WHERE project = ? AND id = ?",
            vec![
                target.to_string().into(),
                nullable(request.reason.clone()),
                request.project.clone().into(),
                id.to_string().into(),
            ],
        )
        .await?;
    }
    Ok(TopicMergeResult {
        target_topic_id: target,
        source_topic_ids: source_ids,
        moved_memories: moved,
    })
}

async fn read_memory(tx: &dyn Executor, id: Uuid) -> Result<Option<PromptMemory>> {
    PromptMemoryMapper::query(tx, &PromptMemoryReadQuery::by_id(id.to_string()))
        .await?
        .into_iter()
        .next()
        .map(|row| row.into_domain())
        .transpose()
}

async fn activate_topic(
    tx: &dyn Executor,
    project: &str,
    key: &str,
    title: Option<&str>,
    description: Option<&str>,
) -> Result<Uuid> {
    let id = deterministic_memory_topic_id(project, key);
    let fields = serde_json::to_string(&curated_topic_fields(title, description))?;
    tx.exec(
        "INSERT INTO memory_topics (id, project, topic_key, title, description, status, metadata, created_at)
         VALUES (?, ?, ?, ?, ?, 'active', ?, ?)
         ON DUPLICATE KEY UPDATE title = COALESCE(?, title), description = COALESCE(?, description),
             status = 'active', metadata = JSON_MERGE_PATCH(
                IF(JSON_CONTAINS_PATH(metadata, 'one', '$.merged_into_topic_id'),
                   JSON_REMOVE(metadata, '$.merged_into_topic_id', '$.reason'), metadata), VALUES(metadata))",
        vec![
            id.to_string().into(), project.into(), key.into(), title.unwrap_or(key).into(),
            nullable(description), fields.into(), format_mysql_datetime(Utc::now()).into(),
            nullable(title), nullable(description),
        ],
    ).await?;
    // A legacy unique-key collision must not leave a dangling deterministic ID.
    #[derive(Deserialize)]
    struct TopicId {
        id: Uuid,
    }
    let actual: Vec<TopicId> = rbatis::decode(
        tx.query(
            "SELECT id FROM memory_topics WHERE project = ? AND topic_key = ? FOR UPDATE",
            vec![project.into(), key.into()],
        )
        .await?,
    )?;
    anyhow::ensure!(
        actual.first().is_some_and(|r| r.id == id),
        "topic has an inconsistent deterministic ID"
    );
    Ok(id)
}

/// Every mutation and evidence marker commits or rolls back together.
pub(super) async fn update_card(
    tx: &dyn Executor,
    expected: &PromptMemory,
    next: &PromptMemory,
    run_ids: &[Uuid],
    tag_ids: &[Uuid],
    updating: bool,
) -> Result<()> {
    let changed = tx
        .exec(
            "UPDATE prompt_memories SET title=?, prompt=?, rationale=?, remark=?,
        environment=?, fact_time=?, verification_status=?, metadata=?, revision_no=?, updated_at=?
        WHERE id=? AND revision_no=? AND project <=> ? AND status='active' AND invalid_at IS NULL",
            vec![
                next.title.clone().into(),
                next.prompt.clone().into(),
                nullable(next.rationale.clone()),
                nullable(next.remark.clone()),
                nullable(next.environment.clone()),
                nullable(next.fact_time.map(format_mysql_datetime)),
                next.verification_status.clone().into(),
                next.metadata.to_string().into(),
                next.revision_no.into(),
                format_mysql_datetime(next.updated_at).into(),
                expected.id.to_string().into(),
                expected.revision_no.into(),
                nullable(expected.project.clone()),
            ],
        )
        .await?;
    anyhow::ensure!(
        changed.rows_affected == 1,
        "revision conflict or target moved/inactive"
    );
    for id in run_ids {
        #[derive(Deserialize)]
        struct Run {
            project: Option<String>,
        }
        let rows: Vec<Run> = rbatis::decode(
            tx.query(
                "SELECT project FROM prompt_runs WHERE id=?",
                vec![id.to_string().into()],
            )
            .await?,
        )?;
        anyhow::ensure!(
            rows.first().is_some_and(|run| run.project == next.project),
            "source run missing or project mismatch"
        );
        let source = PromptMemorySource {
            id: crate::domain::deterministic_prompt_memory_source_id(next.id, *id),
            prompt_memory_id: next.id,
            prompt_run_id: *id,
            project: next.project.clone(),
            relation_role: if updating { "update" } else { "confirmation" }.into(),
            created_at: next.updated_at,
        };
        PromptMemorySourceMapper::upsert(tx, &PromptMemorySourceUpsertModel::from_domain(&source))
            .await?;
        tx.exec("UPDATE prompt_runs SET prompt_memory_id=COALESCE(prompt_memory_id,?), memory_extracted_at=? WHERE id=?",
            vec![next.id.to_string().into(), format_mysql_datetime(next.updated_at).into(), id.to_string().into()]).await?;
    }
    for id in tag_ids {
        #[derive(Deserialize)]
        struct Tag {
            project: Option<String>,
            prompt_run_id: String,
        }
        let rows: Vec<Tag> = rbatis::decode(
            tx.query(
                "SELECT project,prompt_run_id FROM prompt_run_tags WHERE id=?",
                vec![id.to_string().into()],
            )
            .await?,
        )?;
        anyhow::ensure!(
            rows.first().is_some_and(|tag| tag.project == next.project
                && run_ids.iter().any(|id| id.to_string() == tag.prompt_run_id)),
            "source tag missing or outside selected project/runs"
        );
        tx.exec(
            "UPDATE prompt_run_tags SET prompt_memory_id=COALESCE(prompt_memory_id,?) WHERE id=?",
            vec![next.id.to_string().into(), id.to_string().into()],
        )
        .await?;
    }
    Ok(())
}
