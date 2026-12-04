// Exercise the production store, service, MCP dispatch and HTTP router together.
// Only the model's card selection is simulated.
use super::{
    console_routes::Routes,
    extraction_sweep::{select_theme, MockExtractor},
    governance::uid,
    *,
};
use crate::{
    api::CreatePromptRunRequest,
    config::{SqliteConfig, StorageConfig},
    storage::{
        build_timeline_stores, query::RecallMemoryQuery, sqlite::SqliteStore,
        PromptMemorySourceReadQuery, PromptRunReadQuery, TimelineReadStoreExt,
    },
    web::AppState,
};
use salvo::http::{Method, StatusCode};

fn run(n: u128, project: &str, message: &str) -> PromptRun {
    serde_json::from_value::<CreatePromptRunRequest>(json!({"id":uid(n),"project":project,
        "source":"test","session_id":"local","request_text":message,"response_text":"完整响应",
        "outcome":"success","metadata":{"nested":["中文",42]},"created_at":"2025-01-20T23:02:03.123456Z"})).unwrap().into_domain()
}

async fn tag(service: &MemoryService, run: &PromptRun) -> Result<PromptRunTag> {
    service
        .save_prompt_run_tag(prompt_run_tagging::build_prompt_run_tag(
            None,
            run,
            "topic",
            "edition",
            None,
            "human".into(),
            None,
            None,
            "active".into(),
            json!({}),
            run.created_at,
        )?)
        .await
}

#[tokio::test]
async fn sqlite_half_window_extracts_four_boundary_runs_and_never_replays_skips() -> Result<()> {
    let db = Arc::new(SqliteStore::open(":memory:").await?);
    let service = MemoryService::new(db.clone());
    service.bootstrap().await?;
    for n in 1..=18 {
        let r = service
            .save_prompt_run(run(n, "editor", if n < 15 { "other" } else { "raw" }))
            .await?;
        tag(&service, &r).await?;
    }
    // The shared timestamp makes the second window depend on the ID tie-breaker.
    let windows = Mutex::new(Vec::new());
    let extractor = MockExtractor(|runs: &[PromptRun], tags: &[PromptRunTag]| {
        windows
            .lock()
            .unwrap()
            .push(runs.iter().map(|r| r.id.as_u128()).collect::<Vec<_>>());
        select_theme(runs, tags, "raw")
    });
    let config = PromptMemoryExtractJobConfig {
        full_sweep: true,
        ..Default::default()
    };
    service
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "sqlite-test")
        .await?;
    assert_eq!(
        *windows.lock().unwrap(),
        vec![
            (1..=16).collect::<Vec<_>>(),
            (9..=18).collect(),
            (1..=14).collect()
        ]
    );
    windows.lock().unwrap().clear();
    service
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "sqlite-test")
        .await?;
    assert!(windows.lock().unwrap().is_empty());
    let pending = db
        .find_oldest_prompt_runs_without_prompt_memory_by_project("editor", None, 201)
        .await?;
    assert_eq!(pending.len(), 14);
    assert!(pending
        .iter()
        .all(|r| r.memory_extracted_at.is_none() && r.prompt_memory_id.is_none()));
    let memories = db
        .find_active_prompt_memories_by_project("editor", 100)
        .await?;
    assert_eq!(memories.len(), 1);
    let evidence = db
        .fetch(PromptRunReadQuery::by_prompt_memory(
            memories[0].id.to_string(),
            200,
        ))
        .await?;
    assert_eq!(
        evidence.iter().map(|r| r.id.as_u128()).collect::<Vec<_>>(),
        [18, 17, 16, 15]
    );
    assert!(evidence.iter().all(|r| r.memory_extracted_at.is_some()));
    let sources = db
        .fetch(PromptMemorySourceReadQuery {
            prompt_memory_ids: vec![memories[0].id.to_string()],
            prompt_memory_id: None,
            prompt_run_id: None,
            project: Some("editor".into()),
            relation_role: Some("evidence".into()),
            limit: 100,
        })
        .await?;
    assert_eq!(sources.len(), 4);
    for n in [19, 20, 21] {
        let r = service.save_prompt_run(run(n, "editor", "raw")).await?;
        tag(&service, &r).await?;
    }
    service
        .run_prompt_memory_extract_job_sweep(&config, &extractor, "sqlite-test")
        .await?;
    assert!(db
        .get_prompt_run(uid(21))
        .await?
        .unwrap()
        .memory_extracted_at
        .is_some());
    Ok(())
}

#[tokio::test]
async fn sqlite_file_reopens_service_writes_and_routes_share_governance_and_evidence() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("nested/store.sqlite");
    let mut config = test_config();
    config.storage = StorageConfig::Sqlite(SqliteConfig {
        path: path.to_str().unwrap().to_owned(),
    });
    config.admin_token = Some("local-test".into());
    {
        let stores = build_timeline_stores(&config.storage).await?;
        let service = MemoryService::new(stores.writer);
        service.bootstrap().await?;
        let mut r = run(50, "editor", "原始请求");
        r.duration_seconds = Some("123456.7895".parse()?);
        let original = service.save_prompt_run(r.clone()).await?;
        r.request_text = "duplicate must preserve original".into();
        let duplicate = service.save_prompt_run(r).await?;
        assert_eq!(duplicate.request_text, original.request_text);
        assert_eq!(
            duplicate.duration_seconds.as_ref().unwrap().to_string(),
            "123456.790"
        );
        assert_eq!(duplicate.metadata, json!({"nested":["中文",42]}));
        let t = tag(&service, &original).await?;
        for n in [1, 2] {
            let mut m = sample_prompt_memory(uid(n), "project/editor/raw", "编辑器", "结论");
            m.project = Some("editor".into());
            m.knowledge_series_id = Some(uid(1));
            m.version_no = n as u32;
            if n == 2 {
                m.relation_type = "version_update".into();
                m.previous_version_id = Some(uid(1));
            }
            service
                .save_prompt_memory_with_source_bindings(m, vec![uid(50)], vec![t.id], true)
                .await?;
        }
    }
    let stores = build_timeline_stores(&config.storage).await?;
    stores.writer.bootstrap().await?;
    let routes = Routes::with_state(Arc::new(AppState {
        config,
        memory_service: Arc::new(MemoryService::new(stores.writer.clone())),
        timeline_reader: stores.reader.clone(),
    }));
    assert_eq!(
        routes.send(Method::GET, "/", None, &[]).await.0,
        StatusCode::OK
    );
    let stats = routes
        .json(Method::GET, "/api/v1/projects", None, &[], StatusCode::OK)
        .await;
    assert_eq!(
        stats["projects"][0],
        json!({"project":"editor","active_memory_count":2,"total_runs":1,"pending_runs":0,"topic_count":0})
    );
    let run_path = format!("/api/v1/runs/{}", uid(50));
    let detail = routes
        .json(Method::GET, &run_path, None, &[], StatusCode::OK)
        .await;
    assert_eq!(detail["run"]["response_text"], "完整响应");
    assert_eq!(detail["tags"][0]["tag_type"], "topic");
    let tree = "/api/v1/projects/editor/tree";
    let view = routes
        .json(Method::GET, tree, None, &[], StatusCode::OK)
        .await;
    let versions = view["topics"][0]["series"][0]["versions"]
        .as_array()
        .unwrap();
    assert_eq!(versions.len(), 2);
    assert!(versions
        .iter()
        .all(|v| v["sources"][0]["id"] == json!(uid(50))
            && v["sources"].as_array().unwrap().len() == 1));
    let auth = [("x-admin-token", "local-test")];
    let curate = format!("/api/v1/memories/{}/curate", uid(1));
    let patch = json!({"status":"superseded","superseded_by":uid(2),"remark":"归档首版"});
    routes
        .json(
            Method::POST,
            &curate,
            Some(patch.clone()),
            &[],
            StatusCode::UNAUTHORIZED,
        )
        .await;
    let edited = routes
        .json(Method::POST, &curate, Some(patch), &auth, StatusCode::OK)
        .await;
    assert_eq!(edited["memory"]["superseded_by"], json!(uid(2)));
    assert!(edited["memory"]["invalid_at"].is_string());
    let result=routes.rpc("tools/call",json!({"name":"memory_curate_prompt_memory","arguments":{
        "prompt_memory_id":uid(1),"status":"active","topic_key":"transport","verification_status":"verified_local","environment":"local"
    }}),&auth,StatusCode::OK).await;
    let restored = &result["result"]["structuredContent"]["memory"];
    assert_eq!(restored["verification_status"], "verified_local");
    assert!(restored["invalid_at"].is_null() && restored["superseded_by"].is_null());
    // One registered topic and one inferred from a legacy scope move together.
    let merge = json!({"project":"editor","source_topic_keys":["transport","raw"],"target_topic_key":"input",
        "target_topic_title":"输入","reason":"统一编辑器话题"});
    let merged = routes
        .json(
            Method::POST,
            "/api/v1/topics/merge",
            Some(merge.clone()),
            &auth,
            StatusCode::OK,
        )
        .await;
    assert_eq!(merged["moved_memories"], 2);
    let replay = routes
        .rpc(
            "tools/call",
            json!({"name":"memory_merge_topics","arguments":merge}),
            &auth,
            StatusCode::OK,
        )
        .await;
    assert_eq!(replay["result"]["structuredContent"]["moved_memories"], 0);
    let active = stores
        .writer
        .find_memory_topics_by_project("editor", 20)
        .await?;
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].title, "输入");
    let history = routes
        .json(
            Method::GET,
            &format!("{tree}?include_inactive=true"),
            None,
            &[],
            StatusCode::OK,
        )
        .await;
    assert_eq!(
        history["topics"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["status"] == "archived"
                && t["metadata"]["merged_into_topic_id"] == json!(active[0].id))
            .count(),
        2
    );
    let topic = routes
        .rpc(
            "tools/call",
            json!({"name":"memory_get_topic_knowledge","arguments":{"topic_key":"input"}}),
            &[],
            StatusCode::OK,
        )
        .await;
    let knowledge = &topic["result"]["structuredContent"];
    assert_eq!(knowledge["source_runs"][0]["id"], json!(uid(50)));
    assert_eq!(knowledge["knowledge_count"], 2);
    let context = routes
        .rpc(
            "tools/call",
            json!({"name":"memory_get_current_project_context","arguments":{"project":"editor"}}),
            &[],
            StatusCode::OK,
        )
        .await;
    assert_eq!(
        context["result"]["structuredContent"]["project_context"]["active_prompt_memories"][0]
            ["id"],
        json!(uid(2))
    );
    assert_eq!(
        routes.send(Method::DELETE, "/mcp", None, &[]).await.0,
        StatusCode::NO_CONTENT
    );
    Ok(())
}

#[tokio::test]
async fn sqlite_mcp_recall_union_finds_old_versions_and_keeps_project_heads_isolated() -> Result<()>
{
    let mut config = test_config();
    config.storage = StorageConfig::Sqlite(SqliteConfig {
        path: ":memory:".into(),
    });
    let stores = build_timeline_stores(&config.storage).await?;
    let service = MemoryService::new(stores.writer.clone());
    service.bootstrap().await?;
    let old = Utc::now() - ChronoDuration::days(180);
    for (n, owner, version, body) in [
        (1, "finance", 1, "长期主义 持有准则"),
        (2, "finance", 2, "长期主义"),
        (3, "other", 8, "长期主义"),
    ] {
        let mut m = sample_prompt_memory(uid(n), "old/principles", "原则", body);
        m.project = Some(owner.into());
        m.knowledge_series_id = Some(uid(1));
        m.version_no = version;
        m.metadata = json!({"topic_key":"Project Principles"});
        m.created_at = old + ChronoDuration::seconds(n as i64);
        if n == 2 {
            m.verification_status = "verified_production".into();
        }
        service.save_prompt_memory(m).await?;
    }
    for n in 10..70 {
        let mut m = sample_prompt_memory(uid(n), "queue", "flush", "queue");
        m.project = Some(if n % 2 == 0 { "finance" } else { "other" }.into());
        service.save_prompt_memory(m).await?;
        service.save_prompt_run(run(n, "finance", "queue")).await?;
    }
    let routes = Routes::with_state(Arc::new(AppState {
        config,
        memory_service: Arc::new(service),
        timeline_reader: stores.reader.clone(),
    }));
    for (args, expected_hits) in [
        (json!({"query":"长期主义"}), 3),
        (json!({"query":"长期主义","project":"finance"}), 2),
    ] {
        let response = routes
            .rpc(
                "tools/call",
                json!({"name":"memory_find_similar_work","arguments":args}),
                &[],
                StatusCode::OK,
            )
            .await;
        let result = &response["result"]["structuredContent"];
        assert_eq!(result["analyzed_run_count"], 20);
        let hits = result["similar_prompt_memories"].as_array().unwrap();
        assert_eq!(hits.len(), expected_hits);
        let finance: Vec<_> = hits
            .iter()
            .filter(|v| v["prompt_memory"]["project"] == "finance")
            .collect();
        assert_eq!(finance[0]["prompt_memory"]["id"], json!(uid(2)));
        assert!(finance[0]["match_reasons"]
            .to_string()
            .contains("最新版本 v2"));
        if expected_hits == 3 {
            assert!(hits
                .iter()
                .any(|v| v["prompt_memory"]["project"] == "other"));
        }
    }
    let tip = stores
        .reader
        .fetch(RecallMemoryQuery {
            memory_id: Some(uid(1).to_string()),
            project: None,
            limit: 1,
            context_order: false,
            search_terms: vec!["持有准则".into()],
        })
        .await?;
    assert_eq!(tip[0].1, 2);
    let key=routes.rpc("tools/call",json!({"name":"memory_get_topic_knowledge","arguments":{"topic_key":"project-principles","limit":3}}),&[],StatusCode::OK).await;
    assert_eq!(key["result"]["structuredContent"]["knowledge_count"], 3);
    Ok(())
}

#[tokio::test]
async fn sqlite_service_persists_background_digest_and_tags_on_first_insert() -> Result<()> {
    let db = Arc::new(SqliteStore::open(":memory:").await?);
    let service =
        MemoryService::with_digest_generator(db.clone(), Arc::new(FakePromptRunDigestGenerator));
    service.bootstrap().await?;
    let original = service
        .save_prompt_run(run(77, "local", "engine change"))
        .await?;
    let tags = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let tags = db
                .find_active_prompt_run_tags_for_runs(&[original.id], 10)
                .await?;
            if tags.len() == 3 {
                return anyhow::Ok(tags);
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    assert!(tags.iter().any(|t| t.tag_value == "prompt_run_digest"));
    let mut duplicate = original.clone();
    duplicate.request_text = "replay".into();
    let persisted = service.save_prompt_run(duplicate).await?;
    assert_eq!(persisted.request_text, original.request_text);
    assert_eq!(
        persisted.response_summary.as_deref(),
        Some("测试用 LLM digest 摘要")
    );
    assert!(db
        .find_prompt_runs_without_active_tags(Utc::now(), 100)
        .await?
        .is_empty());
    Ok(())
}
