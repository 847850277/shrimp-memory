use super::governance::{app, fixture, uid, PROJECT};
use super::*;

// Both projects use the same topic key and series ID, as can happen with an import.
fn global_fixture() -> Arc<RecordingTimelineStore> {
    let store = fixture();
    let mut state = store.state.lock().unwrap();
    let other = state
        .saved_prompt_memories
        .iter_mut()
        .find(|m| m.id == uid(5))
        .unwrap();
    other.prompt = "quartzsocket".into();
    other.knowledge_series_id = Some(uid(1));
    other.version_no = 7;
    state.saved_prompt_runs[0].request_text = "quartzsocket latency".into();
    let mut run = state.saved_prompt_runs[0].clone();
    run.id = uid(30);
    run.project = Some("other".into());
    run.prompt_memory_id = Some(uid(5));
    state.saved_prompt_runs.push(run);
    let mut source = state.prompt_memory_sources[0].clone();
    source.id = uid(31);
    source.prompt_run_id = uid(30);
    source.prompt_memory_id = uid(5);
    source.project = Some("other".into());
    state.prompt_memory_sources.push(source);
    // A legacy memory can have neither a project nor a catalog topic/series.
    let mut legacy = sample_prompt_memory(uid(40), "old/notes", "quartzsocket", "个人记录");
    legacy.project = None;
    legacy.knowledge_series_id = None;
    legacy.metadata = json!({"topic_key": "Transport"});
    state.saved_prompt_memories.push(legacy);
    drop(state);
    store
}

async fn call(
    store: &Arc<RecordingTimelineStore>,
    tool: &str,
    args: serde_json::Value,
) -> serde_json::Value {
    let result = crate::mcp::McpToolRegistry::new()
        .call(app(store, None), tool, Some(args))
        .await;
    assert_ne!(result.is_error, Some(true), "{:?}", result.content);
    result.structured_content.unwrap()
}

#[tokio::test]
async fn default_recall_finds_half_year_old_versions_without_extending_the_run_window() {
    let store = Arc::new(RecordingTimelineStore::default());
    let project = "demo-notes-app";
    let old = Utc::now() - ChronoDuration::days(180);
    {
        let mut s = store.state.lock().unwrap();
        let mut v1 = sample_prompt_memory(uid(1), "investing/principles", "长期主义", "持有准则");
        v1.created_at = old;
        v1.project = Some(project.into());
        let mut v2 = v1.clone();
        v2.id = uid(2);
        v2.title = "决策记录".into();
        v2.prompt = "长期主义".into();
        v2.version_no = 2;
        v2.previous_version_id = Some(v1.id);
        v2.relation_type = "version_update".into();
        v2.verification_status = "verified_production".into();
        v2.created_at = old + ChronoDuration::days(1);
        let mut deprecated = v2.clone();
        deprecated.id = uid(3);
        deprecated.status = "deprecated".into();
        deprecated.version_no = 9;
        s.saved_prompt_memories.extend([v1, v2, deprecated]);

        let mut old_run = serde_json::from_value::<crate::api::CreatePromptRunRequest>(json!({
            "id":uid(10),"project":project,"source":"test","request_text":"长期主义"
        }))
        .unwrap()
        .into_domain();
        old_run.created_at = old;
        s.saved_prompt_runs.push(old_run.clone());
        for n in 0..50 {
            let owner = if n % 2 == 0 { "attack" } else { project };
            let mut m = sample_prompt_memory(
                uid(100 + n),
                "network/cache",
                "Flush queue",
                "drain buffers",
            );
            m.created_at = old + ChronoDuration::days(100 + n as i64);
            m.project = Some(owner.into());
            if n == 0 {
                m.knowledge_series_id = Some(uid(1));
                m.version_no = 12; // Imported series ID reused by a different project.
            } else if n == 49 {
                m.remark = Some("长期主义".into()); // Present in both candidate windows.
            }
            let mut run = old_run.clone();
            run.id = uid(200 + n);
            run.request_text = "Flush queue".into();
            run.project = m.project.clone();
            run.created_at = m.created_at;
            s.saved_prompt_runs.push(run);
            s.saved_prompt_memories.push(m);
        }
    }
    let tool = "memory_find_similar_work";
    for args in [
        json!({"query":"长期主义"}),
        json!({"query":"长期主义","project":project}),
    ] {
        let response = call(&store, tool, args).await;
        assert_eq!(response["analyzed_prompt_memory_count"], 22);
        assert_eq!(response["analyzed_run_count"], 20);
        assert!(response["similar_runs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["prompt_run"]["id"] != json!(uid(10))));
        let hits = response["similar_prompt_memories"].as_array().unwrap();
        assert_eq!(hits.len(), 3);
        let latest = &hits[0];
        assert_eq!(latest["prompt_memory"]["id"], json!(uid(2)));
        assert_eq!(latest["prompt_memory"]["project"], project);
        assert!(latest["match_reasons"].to_string().contains("最新版本 v2"));
        assert!(latest["match_reasons"]
            .to_string()
            .contains("已通过线上验证"));
        for signal in ["bm25_score", "vector_score", "rrf_score"] {
            assert!(
                latest["hybrid_scores"][signal].as_f64().unwrap() > 0.0,
                "{signal}"
            );
        }
        assert!(response["matched_topics"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|t| t["knowledge_series"].as_array().unwrap())
            .any(|s| s["knowledge_series_id"] == json!(uid(1)) && s["latest_version_no"] == 2));
    }
    // v2 is outside both windows for this query, but v1 still sees the true active head.
    let historical = call(&store, tool, json!({"query":"持有准则"})).await;
    let v1 = &historical["similar_prompt_memories"][0];
    assert_eq!(v1["prompt_memory"]["id"], json!(uid(1)));
    assert!(v1["match_reasons"].to_string().contains("同系列已有 v2"));
    let other = call(
        &store,
        tool,
        json!({"query":"长期主义", "project":"attack"}),
    )
    .await;
    assert_eq!(other["similar_prompt_memories"], json!([]));
}

#[tokio::test]
async fn history_budget_keeps_exact_topic_matches_ahead_of_newer_partial_matches() {
    use crate::storage::{query::RecallMemoryQuery, TimelineReadStoreExt};

    let store = fixture();
    {
        let mut s = store.state.lock().unwrap();
        let topic = s
            .memory_topics
            .iter_mut()
            .find(|t| t.id == deterministic_memory_topic_id(PROJECT, "transport"))
            .unwrap();
        topic.title = "aurora relay".into();
        let old_topic = topic.id;
        let mut foreign = sample_prompt_memory(uid(60), "cache", "Buffer size", "flush");
        foreign.topic_id = Some(old_topic);
        foreign.project = Some("other".into());
        s.saved_prompt_memories.push(foreign);
        for n in 0..125 {
            let title = if n == 124 { "standalone" } else { "aurora" };
            let mut m = sample_prompt_memory(uid(100 + n), "cache", title, "flush");
            m.created_at = Utc::now() + ChronoDuration::days(1) + ChronoDuration::seconds(n as i64);
            s.saved_prompt_memories.push(m);
        }
    }
    let rows = store
        .as_ref()
        .fetch(RecallMemoryQuery {
            memory_id: None,
            project: None,
            search_terms: vec!["aurora relay".into(), "aurora".into(), "relay".into()],
            limit: 20,
            context_order: false,
        })
        .await
        .unwrap();
    let ids: HashSet<_> = rows.iter().map(|(m, _)| m.id).collect();
    assert_eq!(rows.len(), 101); // 100 history hits and one recent nonmatch.
    assert_eq!(ids.len(), rows.len());
    assert!(ids.contains(&uid(1)) && ids.contains(&uid(2)) && ids.contains(&uid(224)));
    assert!(!ids.contains(&uid(60)));
    let response = call(
        &store,
        "memory_find_similar_work",
        json!({"query":"aurora relay"}),
    )
    .await;
    let latest = &response["similar_prompt_memories"][0];
    assert_eq!(latest["prompt_memory"]["id"], json!(uid(2)));
    assert!(latest["hybrid_scores"]["bm25_score"].as_f64().unwrap() > 0.0);
}

#[tokio::test]
async fn similarity_search_honors_scope_and_ranks_each_projects_active_versions() {
    let store = global_fixture();
    let tool = "memory_find_similar_work";
    for args in [
        json!({"query":"quartzsocket latency"}),
        json!({"query":"quartzsocket latency", "project":""}),
        json!({"query":"quartzsocket latency", "project":" \t "}),
        json!({"query":"quartzsocket latency", "project":null}),
    ] {
        let result = call(&store, tool, args).await;
        assert_eq!(result["project"], json!(null));
        let hits = result["similar_prompt_memories"].as_array().unwrap();
        let pos = |n| {
            hits.iter()
                .position(|h| h["prompt_memory"]["id"] == json!(uid(n)))
                .unwrap()
        };
        assert_eq!(hits.len(), 4); // The unrelated, highly verified memory is excluded.
        assert!(pos(2) < pos(1));
        assert!(hits[pos(2)]["match_reasons"]
            .to_string()
            .contains("最新版本 v2"));
        assert!(hits[pos(2)]["match_reasons"]
            .to_string()
            .contains("线上验证"));
        assert!(hits[pos(5)]["match_reasons"]
            .to_string()
            .contains("最新版本 v7"));
        for (n, owner, sources) in [
            (1, json!(PROJECT), json!([uid(10)])),
            (2, json!(PROJECT), json!([uid(10)])),
            (5, json!("other"), json!([uid(30)])),
            (40, json!(null), json!([])),
        ] {
            let memory = &hits[pos(n)]["prompt_memory"];
            assert_eq!(memory.get("project"), Some(&owner));
            assert_eq!(memory["source_run_ids"], sources);
        }
        let runs = result["similar_runs"].as_array().unwrap();
        assert_eq!(runs.len(), 2);
        for (n, owner) in [(10, PROJECT), (30, "other")] {
            assert!(runs
                .iter()
                .any(|r| r["prompt_run"]["id"] == json!(uid(n))
                    && r["prompt_run"]["project"] == owner));
        }
        let topics = result["matched_topics"].as_array().unwrap();
        assert_eq!(
            topics
                .iter()
                .filter(|t| t["topic_key"] == "transport")
                .count(),
            3
        );
    }
    for (owner, count) in [(PROJECT, 2), ("other", 1)] {
        let scoped = call(
            &store,
            tool,
            json!({"project":format!(" {owner} "), "query":"quartzsocket latency"}),
        )
        .await;
        assert_eq!(scoped["project"], owner);
        let memories = scoped["similar_prompt_memories"].as_array().unwrap();
        assert_eq!(memories.len(), count);
        assert!(memories
            .iter()
            .all(|m| m["prompt_memory"]["project"] == owner));
        let runs = scoped["similar_runs"].as_array().unwrap();
        assert!(!runs.is_empty() && runs.iter().all(|r| r["prompt_run"]["project"] == owner));
        assert!(scoped["matched_topics"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["project"] == owner));
    }
}

#[tokio::test]
async fn topic_drilldown_resolves_keys_ids_legacy_roots_and_sources_across_projects() {
    let store = global_fixture();
    let tool = "memory_get_topic_knowledge";
    let by_key = call(&store, tool, json!({"topic_key":"Transport"})).await;
    assert_eq!(by_key["topic_count"], 3);
    assert_eq!(by_key["project"], json!(null));
    for topic in by_key["topics"].as_array().unwrap() {
        assert_eq!(topic["topic_key"], "transport");
        let versions = topic["knowledge_series"][0]["versions"].as_array().unwrap();
        assert!(versions
            .iter()
            .all(|m| m.get("project") == topic.get("project")));
        if topic["project"] == PROJECT {
            assert_eq!(topic["topic_title"], "传输层");
            assert_eq!(versions[0]["id"], json!(uid(2)));
        }
    }
    let runs = by_key["source_runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2);
    assert!(runs
        .iter()
        .any(|r| r["id"] == json!(uid(30)) && r["project"] == "other"));

    let other_id = deterministic_memory_topic_id("other", "transport");
    let by_id = call(&store, tool, json!({"topic_id":other_id})).await;
    assert_eq!(by_id["topics"][0]["project"], "other");
    assert_eq!(by_id["topics"][0]["topic_id"], json!(other_id));
    assert_eq!(by_id["knowledge_count"], 1);
    assert_eq!(by_id["source_runs"][0]["id"], json!(uid(30)));
    let wrong_project = call(&store, tool, json!({"project":PROJECT,"topic_id":other_id})).await;
    assert_eq!(wrong_project["topic_count"], 0);
    assert_eq!(wrong_project["source_runs"], json!([]));

    let series = call(&store, tool, json!({"knowledge_series_id":uid(1)})).await;
    assert_eq!(series["topic_count"], 2);
    assert_eq!(series["knowledge_count"], 3);
    let legacy = call(
        &store,
        tool,
        json!({"knowledge_series_id":uid(40),"project":" "}),
    )
    .await;
    assert_eq!(legacy["knowledge_count"], 1);
    assert_eq!(legacy["topics"][0].get("project"), Some(&json!(null)));
    assert_eq!(legacy["topics"][0]["topic_key"], "transport");

    {
        let mut state = store.state.lock().unwrap();
        state
            .saved_prompt_memories
            .iter_mut()
            .find(|m| m.id == uid(4))
            .unwrap()
            .created_at = Utc::now() + ChronoDuration::days(1);
    }
    let browse = call(&store, tool, json!({"limit":1})).await;
    assert_eq!(browse["knowledge_count"], 1);
    assert_eq!(browse["topic_count"], 1);
    assert_eq!(browse["source_runs"], json!([]));
    assert_eq!(
        browse["topics"][0]["knowledge_series"][0]["versions"][0]["status"],
        "active"
    );
    let history = call(&store, tool, json!({"limit":1,"include_inactive":true})).await;
    assert_eq!(
        history["topics"][0]["knowledge_series"][0]["versions"][0]["id"],
        json!(uid(4))
    );
}

#[tokio::test]
async fn global_lookup_keeps_targeted_metadata_and_does_not_expand_another_projects_series() {
    let store = global_fixture();
    {
        let mut state = store.state.lock().unwrap();
        state
            .saved_prompt_memories
            .iter_mut()
            .find(|m| m.id == uid(2))
            .unwrap()
            .created_at = Utc::now() - ChronoDuration::days(30);
        let mut tag = state.saved_tags[0].clone();
        tag.id = uid(50);
        tag.project = Some("other".into());
        tag.prompt_run_id = uid(30);
        tag.tag_value = "wiretracing".into();
        tag.label = Some("wiretracing".into());
        state.saved_tags.push(tag);
        let mut noisy_tag = state.saved_tags[0].clone();
        let mut noisy_source = state.prompt_memory_sources[0].clone();
        let tomorrow = Utc::now() + ChronoDuration::days(1);
        for n in 0..1001 {
            noisy_source.id = uid(10000 + n);
            noisy_source.prompt_memory_id = uid(20000 + n);
            noisy_source.created_at = tomorrow;
            state.prompt_memory_sources.push(noisy_source.clone());
            if n < 201 {
                noisy_tag.id = uid(30000 + n);
                noisy_tag.prompt_run_id = uid(40000 + n);
                noisy_tag.created_at = tomorrow;
                state.saved_tags.push(noisy_tag.clone());
            }
        }
    }
    let tool = "memory_find_similar_work";
    let exact = call(
        &store,
        tool,
        json!({"query":"quartzsocket","prompt_memory_id":uid(2),"limit":1}),
    )
    .await;
    assert_eq!(
        exact["similar_prompt_memories"][0]["prompt_memory"]["id"],
        json!(uid(2))
    );
    assert_eq!(
        exact["similar_prompt_memories"][0]["prompt_memory"]["source_run_ids"],
        json!([uid(10)])
    );
    let tags = call(&store, tool, json!({"query":"wiretracing"})).await;
    assert_eq!(tags["similar_runs"].as_array().unwrap().len(), 1);
    assert_eq!(tags["similar_runs"][0]["prompt_run"]["project"], "other");
    assert!(tags["similar_runs"][0]["matched_tags"]
        .to_string()
        .contains("wiretracing"));
    let one_project = call(&store, tool, json!({"query":"latency"})).await;
    let groups = one_project["matched_topics"].as_array().unwrap();
    assert!(!groups.is_empty() && groups.iter().all(|t| t["project"] == PROJECT));
}
