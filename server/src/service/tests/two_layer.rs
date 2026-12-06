use super::console_routes::Routes;
use super::*;
use crate::{
    config::{MysqlConfig, SqliteConfig, StorageConfig},
    storage::{
        build_timeline_stores, PromptMemoryReadQuery, PromptMemorySourceReadQuery,
        PromptRunReadQuery, PromptRunTagReadQuery, TimelineReadStore, TimelineReadStoreExt,
    },
    web::AppState,
};
use salvo::http::{Method, StatusCode};

fn candidate(memory: &PromptMemory, prompt: String) -> PromptMemoryCandidate {
    PromptMemoryCandidate {
        id: Uuid::new_v4(),
        scope_key: memory.scope_key.clone(),
        project: memory.project.clone(),
        title: "完整新知识卡片".into(),
        prompt,
        rationale: None,
        remark: None,
        source_prompt_run_ids: vec![],
        source_prompt_run_tag_ids: vec![],
        confidence: Some(0.99),
        metadata: json!({}),
        created_at: Utc::now(),
    }
}

async fn atomic_contract(
    writer: Arc<dyn TimelineWriteStore>,
    reader: Arc<dyn TimelineReadStore>,
) -> Result<()> {
    writer.bootstrap().await?;
    let project = format!("__contract_test_{}", Uuid::new_v4());
    let topic = MemoryTopic {
        id: deterministic_memory_topic_id(&project, "atomic-card"),
        project: project.clone(),
        topic_key: "atomic-card".into(),
        title: "原地更新".into(),
        description: None,
        status: "active".into(),
        metadata: json!({}),
        created_at: Utc::now(),
    };
    writer.upsert_memory_topic(&topic).await?;
    let mut old = sample_prompt_memory(Uuid::new_v4(), &format!("project/{project}/atomic-card"), "旧完整卡片",
        &format!("前提：只对 B 环境生效；生产 A 不得修改。{}尾部保留：回滚路径、配置值 7880 和例外条件。", "仍有效的操作步骤与边界。".repeat(200)));
    old.project = Some(project.clone());
    old.topic_id = Some(topic.id);
    old.environment = Some("production".into());
    old.remark = Some("保留备注".into());
    old.rationale = Some("部署与排障依据".into());
    old.fact_time = Some(Utc::now());
    old.verification_status = "verified_production".into();
    writer.insert_prompt_memory(&old).await?;
    let mut runs = Vec::new();
    for i in 0..4 {
        let run=serde_json::from_value::<crate::api::CreatePromptRunRequest>(json!({"id":Uuid::new_v4(),"source":"contract-test","project":if i==3 {"foreign"} else {&project},"request_text":"验收原地更新"}))?.into_domain();
        writer.insert_prompt_run(&run).await?;
        runs.push(run);
    }
    let tag = PromptRunTag {
        id: Uuid::new_v4(),
        prompt_run_id: runs[0].id,
        prompt_memory_id: None,
        project: Some(project.clone()),
        tag_type: "topic".into(),
        tag_value: "atomic-card".into(),
        label: None,
        evidence: None,
        confidence: None,
        source: "test".into(),
        status: "active".into(),
        metadata: json!({}),
        created_at: Utc::now(),
    };
    writer.upsert_prompt_run_tag(&tag).await?;
    let new_text = format!("{}\n新增：间隔改为 30 秒，保守并发为 1。", old.prompt);
    let change = candidate(&old, new_text.clone());
    let saved = writer
        .update_prompt_memory_in_place(&old, Some(&change), &[runs[0].id], &[tag.id])
        .await?;
    assert_eq!(saved.id, old.id);
    assert_eq!(saved.revision_no, 2);
    assert_eq!(saved.prompt, new_text);
    assert_eq!(saved.environment, old.environment);
    assert_eq!(
        saved.fact_time.map(|t| t.timestamp_micros()),
        old.fact_time.map(|t| t.timestamp_micros())
    );
    assert_eq!(saved.verification_status, old.verification_status);
    assert_eq!(saved.remark, old.remark);
    assert_eq!(saved.rationale, old.rationale);
    let actual = writer.get_prompt_memory(old.id).await?.unwrap();
    assert_eq!(actual.metadata["history"][0]["prompt"], old.prompt);
    assert!(actual.metadata["history"][0]["metadata"]
        .get("history")
        .is_none());
    assert_eq!(
        reader
            .fetch(PromptRunReadQuery::by_id(runs[0].id.to_string()))
            .await?[0]
            .prompt_memory_id,
        Some(old.id)
    );
    assert!(reader
        .fetch(PromptRunReadQuery::by_id(runs[0].id.to_string()))
        .await?[0]
        .memory_extracted_at
        .is_some());
    assert_eq!(
        reader
            .fetch(PromptRunTagReadQuery::all_by_prompt_run(
                runs[0].id.to_string()
            ))
            .await?[0]
            .prompt_memory_id,
        Some(old.id)
    );
    // Stale CAS cannot append evidence or consume a run.
    assert!(writer
        .update_prompt_memory_in_place(&old, Some(&change), &[runs[1].id], &[])
        .await
        .is_err());
    assert!(reader
        .fetch(PromptRunReadQuery::by_id(runs[1].id.to_string()))
        .await?[0]
        .memory_extracted_at
        .is_none());
    // Failure after the CAS and after a valid source rolls back the WHOLE transaction.
    assert!(writer
        .update_prompt_memory_in_place(&saved, Some(&change), &[runs[1].id, runs[3].id], &[])
        .await
        .is_err());
    assert_eq!(
        writer.get_prompt_memory(old.id).await?.unwrap().revision_no,
        2
    );
    assert!(reader
        .fetch(PromptRunReadQuery::by_id(runs[1].id.to_string()))
        .await?[0]
        .memory_extracted_at
        .is_none());
    let empty = candidate(&saved, " ".into());
    assert!(writer
        .update_prompt_memory_in_place(&saved, Some(&empty), &[], &[])
        .await
        .is_err());
    let shrunk = candidate(&saved, "删除细节后的过短摘要".into());
    assert!(writer
        .update_prompt_memory_in_place(&saved, Some(&shrunk), &[], &[])
        .await
        .is_err());
    let first_ids = [runs[1].id];
    let second_ids = [runs[2].id];
    let (a, b) = tokio::join!(
        writer.update_prompt_memory_in_place(&saved, Some(&change), &first_ids, &[]),
        writer.update_prompt_memory_in_place(&saved, Some(&change), &second_ids, &[])
    );
    assert_ne!(a.is_ok(), b.is_ok(), "only one concurrent revision may win");
    let mut current = writer.get_prompt_memory(old.id).await?.unwrap();
    for i in 0..22 {
        let update = candidate(&current, format!("{}\n已确认补充 {i}。", current.prompt));
        current = writer
            .update_prompt_memory_in_place(&current, Some(&update), &[], &[])
            .await?;
    }
    let history = current.metadata["history"].as_array().unwrap();
    assert_eq!(history.len(), 20);
    assert!(history
        .iter()
        .all(|h| h["metadata"].get("history").is_none()));
    assert_eq!(
        history.last().unwrap()["revision_no"],
        current.revision_no - 1
    );
    let merged = writer
        .update_prompt_memory_in_place(&current, None, &[runs[0].id], &[tag.id])
        .await?;
    assert_eq!(merged.prompt, current.prompt);
    assert_eq!(merged.metadata, current.metadata);
    let cards = reader
        .fetch(PromptMemoryReadQuery {
            id: None,
            project: Some(project.clone()),
            topic_id: None,
            topic_key: None,
            scope_key: None,
            status: None,
            include_inactive: true,
            limit: 100,
        })
        .await?;
    assert_eq!(cards.len(), 1);
    let links = reader
        .fetch(PromptMemorySourceReadQuery {
            prompt_memory_ids: vec![old.id.to_string()],
            prompt_memory_id: None,
            prompt_run_id: None,
            project: Some(project),
            relation_role: None,
            limit: 100,
        })
        .await?;
    assert_eq!(links.len(), 2);
    Ok(())
}

#[tokio::test]
async fn sqlite_atomic_updates_keep_facts_bound_evidence_and_optimistic_lock() -> Result<()> {
    let stores = build_timeline_stores(&StorageConfig::Sqlite(SqliteConfig {
        path: ":memory:".into(),
    }))
    .await?;
    atomic_contract(stores.writer, stores.reader).await
}

// Optional live run, explicitly restricted to a disposable local test database.
#[tokio::test]
async fn mysql_atomic_contract() -> Result<()> {
    let Ok(url) = std::env::var("SHRIMP_TEST_MYSQL_URL") else {
        return Ok(());
    };
    let parsed = reqwest::Url::parse(&url)?;
    ensure!(
        parsed.host_str() == Some("127.0.0.1") && parsed.path() == "/shrimp_memory_test",
        "refusing to test against a production database"
    );
    let stores = build_timeline_stores(&StorageConfig::Mysql(MysqlConfig { url })).await?;
    atomic_contract(stores.writer, stores.reader).await
}

#[tokio::test]
async fn read_only_routes_block_all_write_tools_and_management_but_worker_writes() -> Result<()> {
    let mut config = test_config();
    config.mcp_read_only = true;
    config.storage = StorageConfig::Sqlite(SqliteConfig {
        path: ":memory:".into(),
    });
    let stores = build_timeline_stores(&config.storage).await?;
    let service = Arc::new(MemoryService::new(stores.writer.clone()));
    service.bootstrap().await?;
    let routes = Routes::with_state(Arc::new(AppState {
        config,
        memory_service: service.clone(),
        timeline_reader: stores.reader,
    }));
    let list = routes
        .rpc("tools/list", json!({}), &[], StatusCode::OK)
        .await;
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 8);
    assert!(tools.iter().all(|t| !matches!(
        t["name"].as_str().unwrap(),
        "memory_record_prompt_run"
            | "memory_tag_prompt_run"
            | "memory_curate_prompt_memory"
            | "memory_merge_topics"
    )));
    for name in [
        "memory_record_prompt_run",
        "memory_tag_prompt_run",
        "memory_curate_prompt_memory",
        "memory_merge_topics",
        "future_write_tool",
    ] {
        let reply = routes
            .rpc(
                "tools/call",
                json!({"name":name,"arguments":{}}),
                &[],
                StatusCode::OK,
            )
            .await;
        assert_eq!(reply["result"]["isError"], true);
        assert!(reply.to_string().contains("MCP_READ_ONLY"));
    }
    for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
        let (status, _, text) = routes
            .send(method, "/api/v1/topics/merge", Some(json!({})), &[])
            .await;
        assert!(matches!(
            status,
            StatusCode::FORBIDDEN | StatusCode::METHOD_NOT_ALLOWED
        ));
        if status == StatusCode::FORBIDDEN {
            assert!(text.contains("MCP_READ_ONLY"));
        }
    }
    routes
        .json(Method::GET, "/api/v1/projects", None, &[], StatusCode::OK)
        .await;
    let memory = sample_prompt_memory(Uuid::new_v4(), "worker/card", "后台可写", "完整卡片");
    service.save_prompt_memory(memory.clone()).await?;
    assert!(stores.writer.get_prompt_memory(memory.id).await?.is_some());
    Ok(())
}
