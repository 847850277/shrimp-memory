use super::{console_routes::Routes, *};
use crate::{
    config::{MysqlConfig, SqliteConfig, StorageConfig},
    storage::{
        build_timeline_stores,
        query::{RecallMemoryQuery, RecallRunQuery, RecallTopicMemoryQuery},
        PromptMemoryReadQuery, PromptRunReadQuery, TimelineReadStoreExt,
    },
    web::AppState,
};
use salvo::http::StatusCode;
use serde_json::Value;

fn assert_public_card(value: &Value) {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                assert!(
                    !["history", "environment", "fact_time", "verification_status"]
                        .contains(&key.as_str())
                );
                assert_public_card(value);
            }
        }
        Value::Array(values) => values.iter().for_each(assert_public_card),
        _ => {}
    }
}

async fn contract(storage: StorageConfig) -> Result<()> {
    let stores = build_timeline_stores(&storage).await?;
    stores.writer.bootstrap().await?;
    let old = Utc::now() - ChronoDuration::days(365);
    let history = json!((0..20)
        .map(|n| json!({"revision_no":n,"prompt":"历史快照正文".repeat(1000)}))
        .collect::<Vec<_>>());
    let fixtures = [
        (
            "ledger",
            "precision",
            "事务重算与成本规则",
            "事务重算完成后更新成本。价格精度必须保留小数。\n完整正文：中文 café 🚀\r\n尾行。",
            "事务重算、成本和价格精度",
        ),
        (
            "client",
            "lifecycle",
            "请求取消与执行器",
            "RequestExecutor 负责请求取消；异步任务遵守生命周期契约。",
            "取消与异步生命周期、RequestExecutor",
        ),
        (
            "audit",
            "risk",
            "代币审计与交易过滤",
            "交易过滤必须检查流动性。代币审计识别资产风险。",
            "交易过滤与代币审计",
        ),
    ];
    let mut expected = Vec::new();
    for (project, key, title, body, _) in fixtures {
        let mut m = sample_prompt_memory(
            Uuid::new_v4(),
            &format!("project/{project}/{key}"),
            title,
            body,
        );
        m.project = Some(project.into());
        m.created_at = old;
        m.updated_at = old;
        m.metadata = json!({"topic_key":key,"history":history,"keep":"preserved"});
        stores.writer.insert_prompt_memory(&m).await?;
        expected.push(m);
    }
    // More equally matching cards than the keyword window, all in one project.
    for n in 0..160 {
        let mut m = sample_prompt_memory(
            Uuid::new_v4(),
            "project/busy/activity",
            "近期交易过滤",
            "交易过滤；近期例行巡检。",
        );
        m.project = Some("busy".into());
        m.created_at = Utc::now() + ChronoDuration::seconds(n);
        m.updated_at = m.created_at;
        stores.writer.insert_prompt_memory(&m).await?;
    }
    let candidates = stores
        .reader
        .fetch(RecallMemoryQuery {
            memory_id: None,
            project: None,
            search_terms: vec!["交易过滤".into()],
            limit: 20,
            context_order: false,
        })
        .await?;
    assert!(
        candidates.iter().any(|m| m.id == expected[2].id),
        "busy project displaced old equal match"
    );
    assert!(candidates.len() <= 120);
    assert!(candidates
        .iter()
        .all(|m| m.metadata.get("history").is_none()));

    let mut config = test_config();
    config.storage = storage;
    let routes = Routes::with_state(Arc::new(AppState {
        config,
        memory_service: Arc::new(MemoryService::new(stores.writer.clone())),
        timeline_reader: stores.reader.clone(),
    }));
    for (i, (project, _, _, _, query)) in fixtures.iter().enumerate() {
        for args in [
            json!({"query":query}),
            json!({"query":query,"project":project}),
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
            assert_eq!(
                result["similar_prompt_memories"][0]["prompt_memory"]["id"],
                json!(expected[i].id),
                "{result}"
            );
            assert_eq!(
                result["similar_prompt_memories"][0]["prompt_memory"]["prompt"]
                    .as_str()
                    .unwrap()
                    .as_bytes(),
                expected[i].prompt.as_bytes()
            );
            assert_public_card(result);
        }
    }
    let irrelevant = routes.rpc("tools/call", json!({"name":"memory_find_similar_work","arguments":{"query":"quartznebula orbital astronomy"}}), &[], StatusCode::OK).await;
    assert_eq!(
        irrelevant["result"]["structuredContent"]["similar_prompt_memories"],
        json!([])
    );
    let topic = routes
        .rpc(
            "tools/call",
            json!({"name":"memory_get_topic_knowledge","arguments":{"topic_key":"risk","limit":1}}),
            &[],
            StatusCode::OK,
        )
        .await;
    assert_eq!(
        topic["result"]["structuredContent"]["topics"][0]["memories"][0]["id"],
        json!(expected[2].id)
    );
    assert_public_card(&topic["result"]["structuredContent"]);
    let lean = stores
        .reader
        .fetch(RecallTopicMemoryQuery(PromptMemoryReadQuery::by_id(
            expected[0].id.to_string(),
        )))
        .await?;
    assert!(lean[0].metadata.get("history").is_none());
    assert_eq!(lean[0].metadata["keep"], "preserved");
    let full = stores
        .writer
        .get_prompt_memory(expected[0].id)
        .await?
        .unwrap();
    assert_eq!(full.metadata["history"], history);
    assert_eq!(full.prompt.as_bytes(), expected[0].prompt.as_bytes());

    let mut run = PromptRun {
        id: Uuid::new_v4(),
        prompt_memory_id: None,
        project: Some("client".into()),
        source: "test".into(),
        session_id: None,
        request_text: "完整请求。".repeat(1000),
        response_text: Some("完整响应。".repeat(1000)),
        response_summary: Some("摘要".into()),
        feedback: None,
        outcome: Some("success".into()),
        duration_seconds: None,
        metadata: json!({
            "tool_call_count":9,
            "tool_calls":[{"input":{"path":"目录/源码.rs"},"output":"large".repeat(10000)},{},{}],
            "cwd":"/workspace/client", "model":"captured-model",
            "request_capture_status":"captured",
            "custom_context":{"nested":["原始值🚀",null,42]},
            "prompt_run_digest":{"one_line_summary":"派生摘要"}
        }),
        created_at: Utc::now(),
        memory_extracted_at: None,
    };
    for (summary, count, expected_count) in [
        (Some("摘要"), json!(9), 9),
        (Some(""), json!(1), 3),
        (None, Value::Null, 3),
        (None, json!(-9), 3),
        (None, json!(9.5), 3),
        (None, json!("9"), 3),
    ] {
        run.id = Uuid::new_v4();
        run.response_summary = summary.map(str::to_owned);
        run.metadata["tool_call_count"] = count;
        stores.writer.insert_prompt_run(&run).await?;
        let recalled = stores
            .reader
            .fetch(RecallRunQuery(PromptRunReadQuery::by_id(
                run.id.to_string(),
            )))
            .await?;
        assert_eq!(recalled[0].request_text, run.request_text);
        assert_eq!(recalled[0].response_summary, run.response_summary);
        assert_eq!(
            recalled[0].response_text,
            if run.response_summary.is_some() {
                None
            } else {
                run.response_text.clone()
            }
        );
        assert_eq!(recalled[0].metadata, json!({"tool_call_count":expected_count}));
        let original = stores
            .reader
            .fetch(PromptRunReadQuery::by_id(run.id.to_string()))
            .await?;
        assert_eq!(original[0].metadata, run.metadata);
        assert_eq!(original[0].response_text, run.response_text);
        let detail = routes
            .rpc(
                "tools/call",
                json!({"name":"memory_get_prompt_run_detail","arguments":{
                    "prompt_run_id":run.id,"include_prompt_memory":false
                }}),
                &[],
                StatusCode::OK,
            )
            .await;
        let detail = &detail["result"]["structuredContent"]["prompt_run_detail"];
        assert_eq!(detail["prompt_run"]["request_text"], json!(run.request_text));
        assert_eq!(detail["prompt_run"]["response_text"], json!(run.response_text));
        assert_eq!(detail["prompt_run"]["metadata"], run.metadata);
        assert_eq!(detail["tool_calls"], run.metadata["tool_calls"]);
        assert_eq!(detail["tool_call_count"], expected_count);
        assert_public_card(detail);
    }
    Ok(())
}

#[tokio::test]
async fn sqlite_cross_project_recall_and_lean_projections() -> Result<()> {
    contract(StorageConfig::Sqlite(SqliteConfig {
        path: ":memory:".into(),
    }))
    .await
}

#[tokio::test]
async fn mysql_cross_project_recall_and_lean_projections() -> Result<()> {
    let Ok(url) = std::env::var("SHRIMP_TEST_MYSQL_URL") else {
        return Ok(());
    };
    let mut parsed = reqwest::Url::parse(&url)?;
    anyhow::ensure!(
        parsed.host_str() == Some("127.0.0.1") && parsed.path() == "/shrimp_memory_test",
        "refusing production database"
    );
    let admin = rbatis::RBatis::new();
    admin.link(rbdc_mysql::MysqlDriver {}, &url).await?;
    let name = format!("shrimp_recall_test_{}", Uuid::new_v4().simple());
    admin
        .exec(
            &format!("CREATE DATABASE `{name}` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci"),
            vec![],
        )
        .await?;
    parsed.set_path(&format!("/{name}"));
    let result = contract(StorageConfig::Mysql(MysqlConfig {
        url: parsed.to_string(),
    }))
    .await;
    admin
        .exec(&format!("DROP DATABASE `{name}`"), vec![])
        .await?;
    result
}
