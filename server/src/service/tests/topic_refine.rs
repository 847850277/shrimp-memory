use super::*;
use crate::{
    config::{MysqlConfig, PromptMemoryTopicJobConfig, SqliteConfig, StorageConfig},
    service::prompt_memory_topic_refine::{build_prompt, parse_assignments, MemoryTopicRefiner},
    storage::{build_timeline_stores, PromptMemoryTopicAssignment, TimelineStores},
};
use std::sync::atomic::{AtomicUsize, Ordering};

struct GroupingRefiner {
    calls: AtomicUsize,
}
#[async_trait::async_trait]
impl MemoryTopicRefiner for GroupingRefiner {
    async fn refine(
        &self,
        project: &str,
        topics: &[MemoryTopic],
        counts: &HashMap<Uuid, u64>,
        memories: &[PromptMemory],
    ) -> Result<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let input: serde_json::Value =
            serde_json::from_str(&build_prompt(project, topics, counts, memories))?;
        assert!(input.get("digest_cards").is_none());
        assert!(input.get("prompt_runs").is_none());
        assert!(memories.len() >= 1);
        Ok(json!({"assignments":memories.iter().map(|m|json!({"memory_id":m.id,"topic_key":"tag-system","topic_title":"提示词标签系统","topic_description":"标签生成、修正、异步补算与查询"})).collect::<Vec<_>>()} ).to_string())
    }
}
fn topic(project: &str, key: &str) -> MemoryTopic {
    MemoryTopic {
        id: Uuid::new_v4(),
        project: project.into(),
        topic_key: key.into(),
        title: "已有业务域".into(),
        description: Some("已有人工说明".into()),
        status: "active".into(),
        metadata: json!({"curated_title":true}),
        created_at: Utc::now(),
    }
}
fn card(project: &str, n: usize) -> PromptMemory {
    let mut m = sample_prompt_memory(
        Uuid::new_v4(),
        &format!("project/{project}/tags/{n}"),
        "标签系统的独立知识卡片",
        "保留原始规则兜底、人工修正和完整配置路径 /app/.env。",
    );
    m.project = Some(project.into());
    m.topic_id = None;
    m
}
fn change(m: &PromptMemory) -> PromptMemoryCandidate {
    PromptMemoryCandidate {
        id: Uuid::new_v4(),
        scope_key: m.scope_key.clone(),
        project: m.project.clone(),
        title: m.title.clone(),
        prompt: format!("{} 新增语义分类与失败回退。", m.prompt),
        rationale: m.rationale.clone(),
        remark: m.remark.clone(),
        source_prompt_run_ids: vec![],
        source_prompt_run_tag_ids: vec![],
        confidence: None,
        metadata: json!({}),
        source_documents: Vec::new(),
        created_at: Utc::now(),
    }
}
fn unchanged_except_topic(before: &PromptMemory, after: &PromptMemory) {
    let mut a = serde_json::to_value(before).unwrap();
    let mut b = serde_json::to_value(after).unwrap();
    a.as_object_mut().unwrap().remove("topic_id");
    b.as_object_mut().unwrap().remove("topic_id");
    assert_eq!(a, b);
}

enum Backend {
    Sqlite(std::path::PathBuf),
    Mysql(String),
}
async fn regroup(backend: &Backend, project: &str) -> Result<()> {
    ensure!(project.starts_with("__contract_test_"));
    match backend {
        Backend::Sqlite(path) => {
            let mut c = rusqlite::Connection::open(path)?;
            let tx = c.transaction()?;
            tx.execute(
                "UPDATE prompt_memories SET topic_id=NULL WHERE project=?",
                [project],
            )?;
            tx.execute("DELETE FROM memory_topics WHERE project=?", [project])?;
            tx.commit()?;
        }
        Backend::Mysql(url) => {
            let parsed = reqwest::Url::parse(url)?;
            ensure!(
                parsed.host_str() == Some("127.0.0.1") && parsed.path() == "/shrimp_memory_test"
            );
            let db = rbatis::RBatis::new();
            db.link(rbdc_mysql::MysqlDriver {}, url).await?;
            let tx = db.acquire_begin().await?;
            tx.exec(
                "UPDATE prompt_memories SET topic_id=NULL,updated_at=updated_at WHERE project=?",
                vec![project.into()],
            )
            .await?;
            tx.exec(
                "DELETE FROM memory_topics WHERE project=?",
                vec![project.into()],
            )
            .await?;
            tx.commit().await?;
        }
    }
    Ok(())
}

async fn topic_contract(stores: TimelineStores, backend: Backend) -> Result<()> {
    use crate::storage::{PromptMemoryReadQuery, TimelineReadStoreExt};
    let reader = stores.reader.clone();
    let db = stores.writer;
    db.bootstrap().await?;
    let project = format!("__contract_test_{}", Uuid::new_v4());
    let catalog = topic(&project, "tag-system");
    db.upsert_memory_topic(&catalog).await?;
    // One card is enough to schedule classification, without any raw runs or tags.
    let first = card(&project, 1);
    db.insert_prompt_memory(&first).await?;
    assert!(db
        .find_unclassified_memory_projects()
        .await?
        .contains(&project));
    let before = db.get_prompt_memory(first.id).await?.unwrap();
    let pending = reader
        .fetch(PromptMemoryReadQuery {
            topic_key: Some("unclassified".into()),
            project: Some(project.clone()),
            id: None,
            topic_id: None,
            scope_key: None,
            status: None,
            include_inactive: false,
            limit: 20,
        })
        .await?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, first.id);
    let refiner = GroupingRefiner {
        calls: AtomicUsize::new(0),
    };
    let service = MemoryService::new(db.clone());
    // Direct project scope avoids touching existing B projects during a live contract run.
    assert_eq!(
        service
            .refine_memory_topic_project(&project, 20, &refiner)
            .await?,
        1
    );
    let classified = db.get_prompt_memory(first.id).await?.unwrap();
    assert_eq!(classified.topic_id, Some(catalog.id));
    unchanged_except_topic(&before, &classified);
    assert_eq!(
        db.find_memory_topics_for_project(&project).await?[0].title,
        catalog.title
    );
    assert_eq!(
        db.find_memory_topic_counts(&project)
            .await?
            .get(&catalog.id),
        Some(&1)
    );
    assert_eq!(
        service
            .refine_memory_topic_project(&project, 20, &refiner)
            .await?,
        0
    );
    assert_eq!(refiner.calls.load(Ordering::SeqCst), 1);
    // Topic assignment racing an in-flight content update is not a content revision conflict.
    let updated = db
        .update_prompt_memory_in_place(&before, Some(&change(&before)), &[], &[])
        .await?;
    assert_eq!(updated.topic_id, Some(catalog.id));
    assert_eq!(updated.revision_no, 2);
    assert_eq!(
        updated.metadata["history"][0]["topic_id"],
        json!(catalog.id)
    );
    // A stale classification must not attach a topic to a newly revised card.
    let second = card(&project, 2);
    db.insert_prompt_memory(&second).await?;
    let second = db.get_prompt_memory(second.id).await?.unwrap();
    let new_second = db
        .update_prompt_memory_in_place(&second, Some(&change(&second)), &[], &[])
        .await?;
    let stale = PromptMemoryTopicAssignment {
        memory_id: second.id,
        expected_revision_no: 1,
        topic: catalog.clone(),
    };
    assert!(db
        .bind_prompt_memory_topics(&project, &[stale])
        .await?
        .is_empty());
    assert_eq!(
        db.get_prompt_memory(second.id).await?.unwrap().topic_id,
        None
    );
    let mut foreign_topic = catalog.clone();
    foreign_topic.project = "foreign".into();
    let invalid = PromptMemoryTopicAssignment {
        memory_id: second.id,
        expected_revision_no: new_second.revision_no,
        topic: foreign_topic,
    };
    let valid = PromptMemoryTopicAssignment {
        memory_id: second.id,
        expected_revision_no: new_second.revision_no,
        topic: catalog.clone(),
    };
    assert_eq!(
        db.bind_prompt_memory_topics(&project, &[invalid, valid.clone()])
            .await?,
        vec![(second.id, catalog.id)]
    );
    assert!(db
        .bind_prompt_memory_topics(&project, &[valid])
        .await?
        .is_empty());
    let foreign_project = format!("__contract_test_{}", Uuid::new_v4());
    let foreign = card(&foreign_project, 1);
    db.insert_prompt_memory(&foreign).await?;
    let foreign_before = db.get_prompt_memory(foreign.id).await?.unwrap();
    let wrong_project = PromptMemoryTopicAssignment {
        memory_id: foreign.id,
        expected_revision_no: 1,
        topic: catalog.clone(),
    };
    assert!(db
        .bind_prompt_memory_topics(&project, &[wrong_project])
        .await?
        .is_empty());
    unchanged_except_topic(
        &foreign_before,
        &db.get_prompt_memory(foreign.id).await?.unwrap(),
    );
    assert_eq!(
        db.get_prompt_memory(foreign.id).await?.unwrap().topic_id,
        None
    );
    let inactive = card(&project, 3);
    let mut inactive = inactive;
    inactive.status = "deprecated".into();
    db.insert_prompt_memory(&inactive).await?;
    assert!(db
        .find_unclassified_prompt_memories(&project, 20)
        .await?
        .is_empty());
    // Clear ONLY classification and rebuild from cards. No runs/tags or content revisions needed.
    let first_final = db.get_prompt_memory(first.id).await?.unwrap();
    let second_final = db.get_prompt_memory(second.id).await?.unwrap();
    regroup(&backend, &project).await?;
    assert_eq!(
        db.find_unclassified_prompt_memories(&project, 1)
            .await?
            .len(),
        1
    );
    assert_eq!(
        service
            .refine_memory_topic_project(&project, 20, &refiner)
            .await?,
        2
    );
    let a = db.get_prompt_memory(first.id).await?.unwrap();
    let b = db.get_prompt_memory(second.id).await?.unwrap();
    assert_eq!(a.topic_id, b.topic_id);
    assert_ne!(a.topic_id, Some(catalog.id));
    unchanged_except_topic(&first_final, &a);
    unchanged_except_topic(&second_final, &b);
    assert_eq!(db.find_memory_topics_for_project(&project).await?.len(), 1);
    assert_eq!(
        db.find_memory_topic_counts(&project)
            .await?
            .get(&a.topic_id.unwrap()),
        Some(&2)
    );
    Ok(())
}

#[tokio::test]
async fn sqlite_topic_classification_is_independent_atomic_reusable_and_regroupable() -> Result<()>
{
    let path = std::env::temp_dir().join(format!("shrimp-topic-{}.sqlite", Uuid::new_v4()));
    let stores = build_timeline_stores(&StorageConfig::Sqlite(SqliteConfig {
        path: path.to_string_lossy().into(),
    }))
    .await?;
    let result = topic_contract(stores, Backend::Sqlite(path.clone())).await;
    let _ = std::fs::remove_file(&path);
    result
}
#[tokio::test]
async fn mysql_topic_contract() -> Result<()> {
    let Ok(url) = std::env::var("SHRIMP_TEST_MYSQL_URL") else {
        return Ok(());
    };
    let parsed = reqwest::Url::parse(&url)?;
    ensure!(
        parsed.host_str() == Some("127.0.0.1") && parsed.path() == "/shrimp_memory_test",
        "refusing production DB"
    );
    let stores =
        build_timeline_stores(&StorageConfig::Mysql(MysqlConfig { url: url.clone() })).await?;
    topic_contract(stores, Backend::Mysql(url)).await
}

#[test]
fn topic_parser_isolates_bad_rows_duplicates_unknown_ids_and_projects() {
    let project = "p";
    let catalog = topic(project, "tag-system");
    let a = card(project, 1);
    let b = card(project, 2);
    let c = card(project, 3);
    let foreign = card("foreign", 1);
    let input = json!({"assignments":[{"memory_id":a.id,"topic_key":"tag-system","topic_title":"不能覆盖原标题"},{"memory_id":"bad-id","topic_key":"x"},{"memory_id":b.id,"topic_key":"new-domain","topic_title":"新增独立业务域"},{"memory_id":c.id,"topic_key":"one","topic_title":"一"},{"memory_id":c.id,"topic_key":"two","topic_title":"二"},{"memory_id":foreign.id,"topic_key":"tag-system"},{"memory_id":Uuid::new_v4(),"topic_key":"tag-system"}]});
    let result = parse_assignments(
        &input.to_string(),
        project,
        &[catalog.clone()],
        &[a.clone(), b.clone(), c, foreign],
    )
    .unwrap();
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].topic.id, catalog.id);
    assert_eq!(result[0].topic.title, catalog.title);
    assert_eq!(result[1].memory_id, b.id);
    assert!(parse_assignments("not json", project, &[], &[]).is_err());
    let bad = json!({"assignments":[{"memory_id":a.id,"topic_key":"general","topic_title":"策略设计权衡"}]});
    assert!(parse_assignments(&bad.to_string(), project, &[], &[a])
        .unwrap()
        .is_empty());
}

#[test]
fn topic_catalog_is_complete_project_scoped_and_contains_counts_without_raw_runs() {
    let topics = (0..305)
        .map(|i| topic("p", &format!("domain-{i}")))
        .chain([topic("foreign", "other")])
        .collect::<Vec<_>>();
    let counts = HashMap::from([(topics[0].id, 7)]);
    let input: serde_json::Value =
        serde_json::from_str(&build_prompt("p", &topics, &counts, &[card("p", 1)])).unwrap();
    assert_eq!(input["existing_topics"].as_array().unwrap().len(), 305);
    assert_eq!(input["existing_topics"][0]["memory_count"], 7);
    assert_eq!(input["unclassified_memories"].as_array().unwrap().len(), 1);
    for absent in [
        "prompt_runs",
        "prompt_run_tags",
        "selected_card_ids",
        "environment",
        "verification_status",
        "fact_time",
        "history",
    ] {
        assert!(!input.to_string().contains(absent));
    }
}

struct PartialRefiner {
    calls: AtomicUsize,
}
#[async_trait::async_trait]
impl MemoryTopicRefiner for PartialRefiner {
    async fn refine(
        &self,
        _: &str,
        _: &[MemoryTopic],
        _: &HashMap<Uuid, u64>,
        memories: &[PromptMemory],
    ) -> Result<String> {
        let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
        Ok(json!({"assignments":memories.iter().enumerate().map(|(i,m)| if first && i==0 {json!({"memory_id":m.id,"topic_key":"new-domain","topic_title":""})} else {json!({"memory_id":m.id,"topic_key":"tag-system","topic_title":"标签系统"})}).collect::<Vec<_>>()} ).to_string())
    }
}

#[tokio::test]
async fn partial_model_output_retries_only_unclassified_cards_without_blocking_the_batch(
) -> Result<()> {
    let stores = build_timeline_stores(&StorageConfig::Sqlite(SqliteConfig {
        path: ":memory:".into(),
    }))
    .await?;
    stores.writer.bootstrap().await?;
    for i in 0..3 {
        stores.writer.insert_prompt_memory(&card("p", i)).await?;
    }
    let service = MemoryService::new(stores.writer.clone());
    let refiner = PartialRefiner {
        calls: AtomicUsize::new(0),
    };
    let config = PromptMemoryTopicJobConfig {
        batch_size: 2,
        ..Default::default()
    };
    assert_eq!(
        service.refine_memory_topics_once(&config, &refiner).await?,
        1
    );
    assert_eq!(
        stores
            .writer
            .find_unclassified_prompt_memories("p", 20)
            .await?
            .len(),
        2
    );
    assert_eq!(
        service.refine_memory_topics_once(&config, &refiner).await?,
        2
    );
    assert!(stores
        .writer
        .find_unclassified_memory_projects()
        .await?
        .is_empty());
    assert_eq!(
        stores
            .writer
            .find_memory_topics_for_project("p")
            .await?
            .len(),
        1
    );
    assert_eq!(
        service.refine_memory_topics_once(&config, &refiner).await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn null_topic_memories_are_recalled_in_all_tools_and_the_console_pending_group() -> Result<()>
{
    use crate::storage::{TimelineReadQuery, TimelineReadResult};
    use crate::web::AppState;
    let stores = build_timeline_stores(&StorageConfig::Sqlite(SqliteConfig {
        path: ":memory:".into(),
    }))
    .await?;
    stores.writer.bootstrap().await?;
    let a = card("pending-project", 1);
    let b = card("pending-project", 2);
    stores.writer.insert_prompt_memory(&a).await?;
    stores.writer.insert_prompt_memory(&b).await?;
    let state = Arc::new(AppState {
        config: test_config(),
        memory_service: Arc::new(MemoryService::new(stores.writer.clone())),
        timeline_reader: stores.reader.clone(),
    });
    let registry = crate::mcp::McpToolRegistry::new();
    for (tool, args) in [
        (
            "memory_find_similar_work",
            json!({"project":"pending-project","query":"标签系统 规则兜底 人工修正 /app/.env","limit":10}),
        ),
        (
            "memory_get_current_project_context",
            json!({"project":"pending-project","limit":10}),
        ),
        (
            "memory_get_topic_knowledge",
            json!({"project":"pending-project","topic_key":"unclassified","limit":10}),
        ),
    ] {
        let result = registry.call(state.clone(), tool, Some(args)).await;
        assert_ne!(result.is_error, Some(true), "{tool}: {:?}", result.content);
        let json = result.structured_content.unwrap();
        let payload = json.get("project_context").unwrap_or(&json);
        let groups = payload
            .get("topics")
            .or_else(|| payload.get("matched_topics"))
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(groups.len(), 1, "{tool} {json}");
        assert_eq!(groups[0]["topic_title"], "待归类");
        assert_eq!(groups[0]["memories"].as_array().unwrap().len(), 2);
        assert!(groups[0]["topic_id"].is_null());
        for memory in groups[0]["memories"].as_array().unwrap() {
            for field in [
                "environment",
                "verification_status",
                "fact_time",
                "history",
                "versions",
            ] {
                assert!(memory.get(field).is_none(), "{tool}: unexpected {field}");
            }
        }
    }
    let TimelineReadResult::ProjectTree(tree) = stores
        .reader
        .query(TimelineReadQuery::ProjectTree {
            project: "pending-project".into(),
            include_inactive: false,
            q: String::new(),
        })
        .await?
    else {
        panic!("tree")
    };
    assert_eq!(tree.topics.len(), 1);
    assert_eq!(tree.topics[0].topic.title, "待归类");
    assert_eq!(tree.topics[0].topic.metadata["virtual"], true);
    assert_eq!(tree.topics[0].memories.len(), 2);
    assert!(tree.topics[0]
        .memories
        .iter()
        .all(|m| m.memory.topic_id.is_none()));
    Ok(())
}
