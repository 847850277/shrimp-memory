use super::*;
use crate::{domain::governance::CurateMemory, storage::sqlite::SqliteStore};

const PROJECT: &str = "shrimp-memory-rs";

fn topic(key: &str) -> MemoryTopic {
    MemoryTopic {
        id: Uuid::new_v4(),
        project: PROJECT.into(),
        topic_key: key.into(),
        title: key.into(),
        description: None,
        status: "active".into(),
        metadata: json!({}),
        created_at: Utc::now(),
    }
}

fn candidate(key: &str) -> PromptMemoryCandidate {
    PromptMemoryCandidate {
        id: Uuid::new_v4(),
        project: Some(PROJECT.into()),
        topic_key: Some(key.into()),
        topic_title: None,
        topic_description: None,
        scope_key: format!("project/{PROJECT}/{key}/detail"),
        title: "结论".into(),
        prompt: "补充细节".into(),
        rationale: None,
        remark: None,
        environment: Some("unknown".into()),
        fact_time: None,
        verification_status: "unknown".into(),
        source_prompt_run_ids: vec![],
        source_prompt_run_tag_ids: vec![],
        confidence: None,
        metadata: json!({"preserved":true}),
        created_at: Utc::now(),
    }
}

fn relation(
    candidate: PromptMemoryCandidate,
    target: Uuid,
    decision: &str,
) -> PromptMemoryPoolExtraction {
    match decision {
        "new_version" => PromptMemoryPoolExtraction::CreateVersion(PromptMemoryVersionCandidate {
            candidate,
            target_prompt_memory_id: target,
            reason: None,
            confidence: None,
        }),
        "parallel" => PromptMemoryPoolExtraction::CreateParallel(PromptMemoryParallelCandidate {
            candidate,
            related_prompt_memory_id: Some(target),
            reason: None,
            confidence: None,
        }),
        "conflict" => PromptMemoryPoolExtraction::CreateConflict(PromptMemoryConflictCandidate {
            candidate,
            target_prompt_memory_id: target,
            reason: None,
            confidence: None,
        }),
        _ => panic!("unsupported test relation"),
    }
}

async fn store(sqlite: bool) -> Arc<dyn TimelineWriteStore> {
    let store: Arc<dyn TimelineWriteStore> = if sqlite {
        Arc::new(SqliteStore::open(":memory:").await.unwrap())
    } else {
        Arc::new(RecordingTimelineStore::default())
    };
    store.bootstrap().await.unwrap();
    store
}

async fn apply(
    service: &MemoryService,
    store: &dyn TimelineWriteStore,
    candidate: PromptMemoryCandidate,
    target: &PromptMemory,
    decision: &str,
) -> PromptMemory {
    let id = candidate.id;
    let job = build_prompt_memory_extract_job(
        PROJECT,
        &[PromptRunPoolRef {
            id: Uuid::new_v4(),
            created_at: Utc::now(),
        }],
        &Default::default(),
        Utc::now(),
    );
    service
        .apply_prompt_memory_pool_extraction(
            "test",
            PROJECT,
            &job,
            std::slice::from_ref(target),
            relation(candidate, target.id, decision),
        )
        .await
        .unwrap();
    store.get_prompt_memory(id).await.unwrap().unwrap()
}

#[tokio::test]
async fn persistence_rechecks_every_relation_including_legacy_and_cross_project_targets() {
    for sqlite in [false, true] {
        let store = store(sqlite).await;
        let service = MemoryService::new(store.clone());
        let explicit = topic("backend");
        store.upsert_memory_topic(&explicit).await.unwrap();
        for legacy in [false, true] {
            let mut target = sample_prompt_memory(Uuid::new_v4(), "general", "旧结论", "正文");
            target.topic_id = (!legacy).then_some(explicit.id);
            target.metadata = json!({"topic_key":"backend"});
            store.insert_prompt_memory(&target).await.unwrap();
            for decision in ["new_version", "parallel", "conflict"] {
                for key in ["general", "纯中文", "another-topic"] {
                    let saved =
                        apply(&service, store.as_ref(), candidate(key), &target, decision).await;
                    assert_eq!(saved.relation_type, "initial");
                    assert_eq!(saved.related_memory_id, None);
                    assert_eq!(saved.previous_version_id, None);
                    assert_eq!(saved.knowledge_series_id, Some(saved.id));
                    assert_ne!(saved.topic_id, Some(explicit.id));
                    assert_eq!(
                        saved.metadata["topic_boundary_downgrade"]["target_prompt_memory_id"],
                        json!(target.id)
                    );
                    assert_eq!(saved.metadata["preserved"], true);
                }
                let saved = apply(
                    &service,
                    store.as_ref(),
                    candidate("backend"),
                    &target,
                    decision,
                )
                .await;
                assert_eq!(saved.related_memory_id, Some(target.id));
                assert_eq!(saved.topic_id, Some(explicit.id));
                assert_eq!(
                    saved.relation_type,
                    if decision == "new_version" {
                        "version_update"
                    } else {
                        decision
                    }
                );
            }
        }
        let mut foreign = sample_prompt_memory(Uuid::new_v4(), "general", "其他项目", "正文");
        foreign.project = Some("other-project".into());
        foreign.metadata = json!({"topic_key":"backend"});
        store.insert_prompt_memory(&foreign).await.unwrap();
        for decision in ["new_version", "parallel", "conflict"] {
            let saved = apply(
                &service,
                store.as_ref(),
                candidate("backend"),
                &foreign,
                decision,
            )
            .await;
            assert_eq!(saved.relation_type, "initial");
            assert_eq!(saved.related_memory_id, None);
            assert_eq!(
                saved.metadata["topic_boundary_downgrade"]["reason"],
                "project_mismatch"
            );
        }
    }
}

#[tokio::test]
async fn persistence_reads_target_again_after_governance_and_drops_missing_targets() {
    for sqlite in [false, true] {
        let store = store(sqlite).await;
        let service = MemoryService::new(store.clone());
        let original = topic("backend");
        store.upsert_memory_topic(&original).await.unwrap();
        let mut target = sample_prompt_memory(Uuid::new_v4(), "general", "旧结论", "正文");
        target.topic_id = Some(original.id);
        store.insert_prompt_memory(&target).await.unwrap();
        service
            .curate_prompt_memory(
                target.id,
                CurateMemory {
                    topic_key: Some("moved-topic".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        // Pass the stale pre-move snapshot to simulate an in-flight LLM result.
        for decision in ["new_version", "parallel", "conflict"] {
            let saved = apply(
                &service,
                store.as_ref(),
                candidate("backend"),
                &target,
                decision,
            )
            .await;
            assert_eq!(saved.relation_type, "initial");
            assert_eq!(saved.related_memory_id, None);
            assert_eq!(saved.topic_id, Some(original.id));
            let missing = PromptMemory {
                id: Uuid::new_v4(),
                ..target.clone()
            };
            let saved = apply(
                &service,
                store.as_ref(),
                candidate("backend"),
                &missing,
                decision,
            )
            .await;
            assert_eq!(saved.relation_type, "initial");
            assert_eq!(
                saved.metadata["topic_boundary_downgrade"]["reason"],
                "target_missing"
            );
        }
    }
}

#[tokio::test]
async fn topic_ensure_and_related_writes_use_real_ids_and_follow_multiple_merges() {
    for sqlite in [false, true] {
        let store = store(sqlite).await;
        let service = MemoryService::new(store.clone());
        let canonical = topic("backend");
        let mut middle = topic("previous-backend");
        middle.status = "archived".into();
        middle.metadata = json!({"merged_into_topic_id":canonical.id});
        let mut old = topic("old-backend");
        old.status = "archived".into();
        old.metadata = json!({"merged_into_topic_id":middle.id});
        for t in [&old, &middle, &canonical] {
            store.upsert_memory_topic(t).await.unwrap();
        }
        // The unique key keeps the imported UUID even when upsert proposes a deterministic one.
        store
            .upsert_memory_topic(&MemoryTopic {
                id: deterministic_memory_topic_id(PROJECT, "backend"),
                ..canonical.clone()
            })
            .await
            .unwrap();
        for (key, inherited) in [
            ("backend", None),
            ("old-backend", None),
            ("backend", Some(old.id)),
        ] {
            assert_eq!(
                service
                    .ensure_topic_for_candidate(PROJECT, &candidate(key), inherited)
                    .await
                    .unwrap(),
                canonical.id
            );
        }
        let fresh = candidate("fresh-topic");
        let created = service
            .ensure_topic_for_candidate(PROJECT, &fresh, None)
            .await
            .unwrap();
        assert_eq!(
            created,
            deterministic_memory_topic_id(PROJECT, "fresh-topic")
        );
        let catalog = store
            .find_memory_topics_for_extraction(PROJECT)
            .await
            .unwrap();
        assert_eq!(catalog.len(), 4);
        assert!(catalog.iter().any(|t| t.id == created));
        assert!(!catalog
            .iter()
            .any(|t| t.id == deterministic_memory_topic_id(PROJECT, "backend")));
        let mut target = sample_prompt_memory(Uuid::new_v4(), "general", "旧结论", "正文");
        target.topic_id = Some(old.id);
        store.insert_prompt_memory(&target).await.unwrap();
        for decision in ["new_version", "parallel", "conflict"] {
            let saved = apply(
                &service,
                store.as_ref(),
                candidate("old-backend"),
                &target,
                decision,
            )
            .await;
            assert_eq!(saved.topic_id, Some(canonical.id));
            assert_eq!(saved.related_memory_id, Some(target.id));
        }
    }
}

#[tokio::test]
async fn extraction_catalog_retains_old_aliases_beyond_the_active_display_budget() {
    for sqlite in [false, true] {
        let store = store(sqlite).await;
        let mut alias = topic("old-topic");
        let canonical = topic("canonical");
        alias.status = "archived".into();
        alias.metadata = json!({"merged_into_topic_id":canonical.id});
        store.upsert_memory_topic(&alias).await.unwrap();
        store.upsert_memory_topic(&canonical).await.unwrap();
        for index in 0..305 {
            store
                .upsert_memory_topic(&topic(&format!("topic-{index}")))
                .await
                .unwrap();
        }
        let service = MemoryService::new(store.clone());
        assert_eq!(
            store
                .find_memory_topics_for_extraction(PROJECT)
                .await
                .unwrap()
                .len(),
            307
        );
        assert_eq!(
            service
                .ensure_topic_for_candidate(PROJECT, &candidate("old-topic"), None)
                .await
                .unwrap(),
            canonical.id
        );
    }
}
