use super::*;
use crate::storage::sqlite::SqliteStore;

fn candidate(project: &str) -> PromptMemoryCandidate {
    PromptMemoryCandidate {
        id: Uuid::new_v4(),
        project: Some(project.into()),
        scope_key: format!("project/{project}/mechanism"),
        title: "完整机制".into(),
        prompt: "保留旧前提；新增可靠事实".into(),
        rationale: None,
        remark: None,
        source_prompt_run_ids: vec![],
        source_prompt_run_tag_ids: vec![],
        confidence: None,
        metadata: json!({}),
        created_at: Utc::now(),
    }
}

#[tokio::test]
async fn extraction_creates_without_topics_then_updates_and_merges_only_within_project() {
    let db = Arc::new(SqliteStore::open(":memory:").await.unwrap());
    db.bootstrap().await.unwrap();
    let service = MemoryService::new(db.clone());
    let project = "shrimp-memory-rs";
    let job = build_prompt_memory_extract_job(project, &[], &Default::default(), Utc::now());
    let first = candidate(project);
    let id = first.id;
    service
        .apply_prompt_memory_pool_extraction(
            "test",
            project,
            &job,
            &[],
            PromptMemoryPoolExtraction::Create(first),
        )
        .await
        .unwrap();
    let old = db.get_prompt_memory(id).await.unwrap().unwrap();
    assert_eq!(old.topic_id, None);
    assert!(db
        .find_memory_topics_for_project(project)
        .await
        .unwrap()
        .is_empty());
    service
        .apply_prompt_memory_pool_extraction(
            "test",
            project,
            &job,
            &[],
            PromptMemoryPoolExtraction::UpdateMemory(PromptMemoryUpdateCandidate {
                candidate: candidate(project),
                target_prompt_memory_id: id,
                expected_revision_no: old.revision_no,
                reason: None,
                confidence: None,
            }),
        )
        .await
        .unwrap();
    let revised = db.get_prompt_memory(id).await.unwrap().unwrap();
    assert_eq!(revised.revision_no, 2);
    assert_eq!(revised.metadata["history"][0]["prompt"], old.prompt);
    service
        .apply_prompt_memory_pool_extraction(
            "test",
            project,
            &job,
            &[],
            PromptMemoryPoolExtraction::MergeIntoExisting(PromptMemoryMergeCandidate {
                candidate: candidate(project),
                prompt_memory_id: id,
                expected_revision_no: revised.revision_no,
                reason: None,
                confidence: None,
            }),
        )
        .await
        .unwrap();
    let merged = db.get_prompt_memory(id).await.unwrap().unwrap();
    assert_eq!(merged.prompt, revised.prompt);
    assert_eq!(merged.metadata, revised.metadata);
    assert_eq!(merged.topic_id, None);
    let other_job =
        build_prompt_memory_extract_job("foreign", &[], &Default::default(), Utc::now());
    assert!(service
        .apply_prompt_memory_pool_extraction(
            "test",
            "foreign",
            &other_job,
            &[],
            PromptMemoryPoolExtraction::MergeIntoExisting(PromptMemoryMergeCandidate {
                candidate: candidate("foreign"),
                prompt_memory_id: id,
                expected_revision_no: merged.revision_no,
                reason: None,
                confidence: None
            })
        )
        .await
        .is_err());
    assert!(service
        .apply_prompt_memory_pool_extraction(
            "test",
            project,
            &job,
            &[],
            PromptMemoryPoolExtraction::UpdateMemory(PromptMemoryUpdateCandidate {
                candidate: candidate(project),
                target_prompt_memory_id: id,
                expected_revision_no: 1,
                reason: None,
                confidence: None
            })
        )
        .await
        .is_err());
    assert_eq!(
        db.get_prompt_memory(id).await.unwrap().unwrap().prompt,
        merged.prompt
    );
    assert!(db
        .find_memory_topics_for_project(project)
        .await
        .unwrap()
        .is_empty());
}
