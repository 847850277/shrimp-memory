use super::*;
use crate::{
    config::{MysqlConfig, PromptMemoryTopicConsolidateJobConfig, SqliteConfig, StorageConfig},
    service::{
        prompt_memory_topic_consolidate::{build_prompt, parse_plan, MemoryTopicConsolidator},
        prompt_memory_topic_refine::MemoryTopicRefiner,
    },
    storage::{build_timeline_stores, TimelineStores, TopicSnapshot},
};
use serde_json::Value;
use std::sync::atomic::{AtomicUsize, Ordering};

fn topic(project: &str, key: &str) -> MemoryTopic {
    MemoryTopic {
        id: deterministic_memory_topic_id(project, key),
        project: project.into(),
        topic_key: key.into(),
        title: key.into(),
        description: Some(format!("domain {key}")),
        status: "active".into(),
        metadata: json!({"kept":"original"}),
        created_at: "2020-01-02T03:04:05Z".parse().unwrap(),
    }
}
fn card(project: &str, key: &str, classified: bool) -> PromptMemory {
    let mut m = sample_prompt_memory(
        Uuid::new_v4(),
        &format!("project/{project}/{key}"),
        key,
        "完整知识正文。必须保留原文、历史、版本与来源。",
    );
    m.project = Some(project.into());
    m.topic_id = classified.then(|| deterministic_memory_topic_id(project, key));
    m.metadata = json!({"history":[{"prompt":"old content","revision_no":1}],"keep":"unchanged"});
    m
}
fn merged(snapshot: &TopicSnapshot) -> String {
    json!({"topics":[{"topic_key":"a","title":"合并业务域","description":"稳定的共同范围","memory_card_ids":(1..=snapshot.memories.len()).collect::<Vec<_>>()}]}).to_string()
}
fn unchanged(snapshot: &TopicSnapshot) -> String {
    json!({"topics":snapshot.topics.iter().map(|t|json!({"topic_key":t.topic_key,"title":t.title,"description":t.description,"memory_card_ids":snapshot.memories.iter().enumerate().filter(|(_,m)|m.topic_id==Some(t.id)).map(|(i,_)|i+1).collect::<Vec<_>>()})).collect::<Vec<_>>()} ).to_string()
}
struct Reviewer {
    calls: AtomicUsize,
    noop: bool,
    failures: usize,
}
impl Reviewer {
    fn new(noop: bool, failures: usize) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            noop,
            failures,
        }
    }
}
#[async_trait::async_trait]
impl MemoryTopicConsolidator for Reviewer {
    async fn consolidate(&self, s: &TopicSnapshot, feedback: Option<&str>) -> Result<String> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if self.failures > 0 && n == 1 {
            assert!(feedback.unwrap().contains("validation_error"));
        }
        if n < self.failures {
            return Ok(json!({"topics":[]}).to_string());
        }
        Ok(if self.noop { unchanged(s) } else { merged(s) })
    }
}
struct Classifier;
#[async_trait::async_trait]
impl MemoryTopicRefiner for Classifier {
    async fn refine(
        &self,
        _: &str,
        _: &[MemoryTopic],
        _: &HashMap<Uuid, u64>,
        cards: &[PromptMemory],
    ) -> Result<String> {
        Ok(json!({"assignments":cards.iter().map(|m|json!({"memory_id":m.id,"topic_key":"c","topic_title":"新业务域 C","topic_description":"新知识"})).collect::<Vec<_>>()} ).to_string())
    }
}

enum Backend {
    Sqlite(std::path::PathBuf),
    Mysql(rbatis::RBatis),
}
impl Backend {
    async fn exec(&self, sql: &str) -> Result<()> {
        match self {
            Self::Sqlite(path) => {
                rusqlite::Connection::open(path)?.execute_batch(sql)?;
            }
            Self::Mysql(db) => {
                db.exec(sql, vec![]).await?;
            }
        }
        Ok(())
    }
    async fn dump(&self, table: &str, project: &str) -> Result<Value> {
        assert!(["memory_topics", "prompt_memories", "prompt_memory_sources"].contains(&table));
        let sql = format!("SELECT * FROM {table} WHERE project=? ORDER BY id");
        match self {
            Self::Sqlite(path) => {
                let db = rusqlite::Connection::open(path)?;
                let mut stmt = db.prepare(&sql)?;
                let columns = stmt
                    .column_names()
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                let rows = stmt
                    .query_map([project], |r| {
                        let mut out = serde_json::Map::new();
                        for (i, name) in columns.iter().enumerate() {
                            use rusqlite::types::ValueRef;
                            out.insert(
                                name.clone(),
                                match r.get_ref(i)? {
                                    ValueRef::Null => Value::Null,
                                    ValueRef::Integer(v) => json!(v),
                                    ValueRef::Real(v) => json!(v),
                                    ValueRef::Text(v) | ValueRef::Blob(v) => {
                                        json!(String::from_utf8_lossy(v))
                                    }
                                },
                            );
                        }
                        Ok(Value::Object(out))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(json!(rows))
            }
            Self::Mysql(db) => {
                let value = serde_json::to_value(db.query(&sql, vec![project.into()]).await?)?;
                let rows = value.as_array().unwrap();
                // RBatis drivers return a header followed by value arrays.
                if rows.first().is_some_and(|r| r.is_array()) {
                    let columns = rows[0].as_array().unwrap();
                    Ok(json!(rows
                        .iter()
                        .skip(1)
                        .map(|r| columns
                            .iter()
                            .zip(r.as_array().unwrap())
                            .map(|(k, v)| (k.as_str().unwrap().to_owned(), v.clone()))
                            .collect::<serde_json::Map<_, _>>())
                        .collect::<Vec<_>>()))
                } else {
                    Ok(value)
                }
            }
        }
    }
    async fn fail_binding(&self, enabled: bool) -> Result<()> {
        self.exec("DROP TRIGGER IF EXISTS consolidation_failure")
            .await?;
        if enabled {
            self.exec(match self {
                Self::Sqlite(_)=>"CREATE TRIGGER consolidation_failure BEFORE UPDATE OF topic_id ON prompt_memories WHEN NEW.topic_id IS NOT NULL BEGIN SELECT RAISE(ABORT,'injected binding failure'); END",
                Self::Mysql(_)=>"CREATE TRIGGER consolidation_failure BEFORE UPDATE ON prompt_memories FOR EACH ROW BEGIN IF NEW.topic_id IS NOT NULL THEN SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT='injected binding failure'; END IF; END",
            }).await?;
        }
        Ok(())
    }
}
fn content_only(mut value: Value) -> Value {
    for row in value.as_array_mut().unwrap() {
        row.as_object_mut().unwrap().remove("topic_id");
    }
    value
}
async fn seed(stores: &TimelineStores, project: &str) -> Result<()> {
    for key in ["a", "b"] {
        stores
            .writer
            .upsert_memory_topic(&topic(project, key))
            .await?;
        let m = card(project, key, true);
        stores.writer.insert_prompt_memory(&m).await?;
        stores
            .writer
            .upsert_prompt_memory_sources(&[PromptMemorySource {
                id: Uuid::new_v4(),
                prompt_memory_id: m.id,
                prompt_run_id: Uuid::new_v4(),
                project: Some(project.into()),
                relation_role: "evidence".into(),
                created_at: Utc::now(),
            }])
            .await?;
    }
    Ok(())
}

async fn contract(stores: TimelineStores, backend: Backend, config: StorageConfig) -> Result<()> {
    let db = &stores.writer;
    db.bootstrap().await?;
    let p = format!("__contract_test_{}", Uuid::new_v4());
    seed(&stores, &p).await?;
    let before = backend.dump("prompt_memories", &p).await?;
    let sources = backend.dump("prompt_memory_sources", &p).await?;
    let snapshot = db.load_topic_snapshot(&p).await?;
    assert_eq!(snapshot.topics.len(), 2);
    assert!(db.find_topic_consolidation_projects().await?.contains(&p));
    let input: Value = serde_json::from_str(&build_prompt(&snapshot))?;
    assert_eq!(input["memory_cards"][0]["card_id"], 1);
    assert!(!input
        .to_string()
        .contains(&snapshot.memories[0].id.to_string()));
    let plan = parse_plan(&merged(&snapshot), &snapshot)?;
    assert!(plan.changed);
    // Concurrent extra topic/card created after the model's snapshot.
    db.upsert_memory_topic(&topic(&p, "extra")).await?;
    let extra = card(&p, "extra", true);
    db.insert_prompt_memory(&extra).await?;
    let extra_before = serde_json::to_value(db.get_prompt_memory(extra.id).await?)?;
    let extra_topic_before = serde_json::to_value(
        db.find_memory_topics_for_project(&p)
            .await?
            .into_iter()
            .find(|t| t.topic_key == "extra"),
    )?;
    let archived = MemoryTopic {
        status: "archived".into(),
        ..topic(&p, "archived")
    };
    db.upsert_memory_topic(&archived).await?;
    db.apply_topic_consolidation(&plan).await?;
    let next = db.load_topic_snapshot(&p).await?;
    assert_eq!((next.topics.len(), next.memories.len()), (2, 3));
    assert!(!next.reviewed());
    assert_ne!(snapshot.fingerprint(), next.fingerprint());
    assert!(!next.topics.iter().any(|t| t.topic_key == "b"));
    let a = next.topics.iter().find(|t| t.topic_key == "a").unwrap();
    assert_eq!(a.id, deterministic_memory_topic_id(&p, "a"));
    assert_eq!(
        a.created_at,
        snapshot
            .topics
            .iter()
            .find(|t| t.topic_key == "a")
            .unwrap()
            .created_at
    );
    assert_eq!(a.metadata["kept"], "original");
    assert_eq!(
        extra_before,
        serde_json::to_value(db.get_prompt_memory(extra.id).await?)?
    );
    assert_eq!(
        extra_topic_before,
        serde_json::to_value(
            db.find_memory_topics_for_project(&p)
                .await?
                .into_iter()
                .find(|t| t.topic_key == "extra")
        )?
    );
    assert!(db
        .find_memory_topics_for_project(&p)
        .await?
        .iter()
        .any(|t| t.id == archived.id));
    let after = backend.dump("prompt_memories", &p).await?;
    for row in before.as_array().unwrap() {
        let current = after
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == row["id"])
            .unwrap();
        assert_eq!(content_only(json!([row])), content_only(json!([current])));
        assert_eq!(current["topic_id"], a.id.to_string());
    }
    assert_eq!(sources, backend.dump("prompt_memory_sources", &p).await?);
    // Previously consolidated A and concurrently added extra are reviewed together.
    let service = MemoryService::new(db.clone());
    let reviewer = Reviewer::new(false, 0);
    assert!(
        service
            .consolidate_memory_topic_project(&p, 2, &reviewer)
            .await?
    );
    assert!(db.load_topic_snapshot(&p).await?.reviewed());
    assert!(
        !service
            .consolidate_memory_topic_project(&p, 2, &reviewer)
            .await?
    );
    // Worker 1 creates C from one newly extracted unclassified card; round 3 sees A+C.
    db.insert_prompt_memory(&card(&p, "new-card", false))
        .await?;
    assert_eq!(
        service
            .refine_memory_topic_project(&p, 20, &Classifier)
            .await?,
        1
    );
    let new_round = db.load_topic_snapshot(&p).await?;
    assert_eq!((new_round.topics.len(), new_round.memories.len()), (2, 4));
    assert!(!new_round.reviewed());
    assert!(
        service
            .consolidate_memory_topic_project(&p, 2, &reviewer)
            .await?
    );
    assert_eq!(reviewer.calls.load(Ordering::SeqCst), 2);
    assert_eq!(sources, backend.dump("prompt_memory_sources", &p).await?);

    // No-op changes only topic metadata; it remains skipped on a fresh DB connection/service.
    let p2 = format!("__contract_test_{}", Uuid::new_v4());
    seed(&stores, &p2).await?;
    let old_topics = backend.dump("memory_topics", &p2).await?;
    let old_cards = backend.dump("prompt_memories", &p2).await?;
    let noop = Reviewer::new(true, 0);
    assert!(
        service
            .consolidate_memory_topic_project(&p2, 2, &noop)
            .await?
    );
    let mut old = old_topics;
    let mut new = backend.dump("memory_topics", &p2).await?;
    for rows in [&mut old, &mut new] {
        for row in rows.as_array_mut().unwrap() {
            row.as_object_mut().unwrap().remove("metadata");
        }
    }
    assert_eq!(old, new);
    assert_eq!(old_cards, backend.dump("prompt_memories", &p2).await?);
    let reopened = build_timeline_stores(&config).await?;
    let restarted = MemoryService::new(reopened.writer.clone());
    assert!(reopened.writer.load_topic_snapshot(&p2).await?.reviewed());
    assert!(
        !restarted
            .consolidate_memory_topic_project(&p2, 2, &noop)
            .await?
    );
    assert_eq!(noop.calls.load(Ordering::SeqCst), 1);
    // One new classified card, without a new topic, invalidates the persisted marker.
    let mut added = card(&p2, "a", true);
    added.scope_key.push_str("/added");
    db.insert_prompt_memory(&added).await?;
    assert!(
        restarted
            .consolidate_memory_topic_project(&p2, 2, &noop)
            .await?
    );
    assert_eq!(noop.calls.load(Ordering::SeqCst), 2);

    // Repeated invalid coverage has exactly one corrective retry and zero writes.
    let p3 = format!("__contract_test_{}", Uuid::new_v4());
    seed(&stores, &p3).await?;
    let old_topics = backend.dump("memory_topics", &p3).await?;
    let old_cards = backend.dump("prompt_memories", &p3).await?;
    let invalid = Reviewer::new(false, 2);
    assert!(
        !service
            .consolidate_memory_topic_project(&p3, 2, &invalid)
            .await?
    );
    assert_eq!(invalid.calls.load(Ordering::SeqCst), 2);
    assert_eq!(old_topics, backend.dump("memory_topics", &p3).await?);
    assert_eq!(old_cards, backend.dump("prompt_memories", &p3).await?);
    let s = db.load_topic_snapshot(&p3).await?;
    let plan = parse_plan(&merged(&s), &s)?;
    // Fault occurs at binding, AFTER clear, delete, and insert: all must roll back.
    backend.fail_binding(true).await?;
    let result = db.apply_topic_consolidation(&plan).await;
    backend.fail_binding(false).await?;
    assert!(result.is_err());
    assert_eq!(old_topics, backend.dump("memory_topics", &p3).await?);
    assert_eq!(old_cards, backend.dump("prompt_memories", &p3).await?);
    let corrected = Reviewer::new(false, 1);
    assert!(
        service
            .consolidate_memory_topic_project(&p3, 2, &corrected)
            .await?
    );
    assert_eq!(corrected.calls.load(Ordering::SeqCst), 2);
    // Stale plans and output-key collisions are rejected before any write.
    assert!(db.apply_topic_consolidation(&plan).await.is_err());
    let p4 = format!("__contract_test_{}", Uuid::new_v4());
    seed(&stores, &p4).await?;
    let s = db.load_topic_snapshot(&p4).await?;
    let plan = parse_plan(&merged(&s).replace("\"a\"", "\"outside\""), &s)?;
    db.upsert_memory_topic(&topic(&p4, "outside")).await?;
    let old = backend.dump("memory_topics", &p4).await?;
    assert!(db.apply_topic_consolidation(&plan).await.is_err());
    assert_eq!(old, backend.dump("memory_topics", &p4).await?);
    let plan = parse_plan(&merged(&s), &s)?;
    let patch = serde_json::from_value(json!({"remark":"concurrent edit"}))?;
    db.curate_prompt_memory(s.memories[0].id, &patch).await?;
    let old_cards = backend.dump("prompt_memories", &p4).await?;
    assert!(db.apply_topic_consolidation(&plan).await.is_err());
    assert_eq!(old_cards, backend.dump("prompt_memories", &p4).await?);
    if matches!(backend, Backend::Mysql(_)) {
        // Legacy Unicode keys collide under MySQL's accent-insensitive index.
        let p5 = format!("__contract_test_{}", Uuid::new_v4());
        seed(&stores, &p5).await?;
        let snapshot = db.load_topic_snapshot(&p5).await?;
        let mut outside = topic(&p5, "é");
        outside.id = Uuid::new_v4();
        outside.status = "archived".into();
        db.upsert_memory_topic(&outside).await?;
        let plan = parse_plan(&merged(&snapshot).replace("\"a\"", "\"e\""), &snapshot)?;
        let before = backend.dump("memory_topics", &p5).await?;
        let cards = backend.dump("prompt_memories", &p5).await?;
        assert!(db.apply_topic_consolidation(&plan).await.is_err());
        assert_eq!(before, backend.dump("memory_topics", &p5).await?);
        assert_eq!(cards, backend.dump("prompt_memories", &p5).await?);
    }
    Ok(())
}

#[tokio::test]
async fn sqlite_consolidation_contract() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("contract.sqlite");
    let config = StorageConfig::Sqlite(SqliteConfig {
        path: path.to_string_lossy().into(),
    });
    contract(
        build_timeline_stores(&config).await?,
        Backend::Sqlite(path),
        config,
    )
    .await
}
#[tokio::test]
async fn mysql_consolidation_contract() -> Result<()> {
    let Ok(url) = std::env::var("SHRIMP_TEST_MYSQL_URL") else {
        return Ok(());
    };
    let parsed = reqwest::Url::parse(&url)?;
    ensure!(
        parsed.host_str() == Some("127.0.0.1") && parsed.path() == "/shrimp_memory_test",
        "refusing non-isolated database"
    );
    let config = StorageConfig::Mysql(MysqlConfig { url: url.clone() });
    let raw = rbatis::RBatis::new();
    raw.link(rbdc_mysql::MysqlDriver {}, &url).await?;
    contract(
        build_timeline_stores(&config).await?,
        Backend::Mysql(raw),
        config,
    )
    .await
}

#[test]
fn strict_card_coverage_key_title_and_catalog_diff() {
    let mut a = card("p", "a", true);
    a.id = Uuid::from_u128(1);
    let mut b = card("p", "b", true);
    b.id = Uuid::from_u128(2);
    let s = TopicSnapshot::new("p", vec![topic("p", "b"), topic("p", "a")], vec![b, a]);
    let good: Value = serde_json::from_str(&merged(&s)).unwrap();
    for ids in [
        json!([1]),
        json!([1, 1, 2]),
        json!([0, 1, 2]),
        json!([1, 2, 3]),
        json!([]),
        json!([1, "2"]),
    ] {
        let mut bad = good.clone();
        bad["topics"][0]["memory_card_ids"] = ids;
        assert!(parse_plan(&bad.to_string(), &s).is_err());
    }
    for key in ["", "UPPER", "a--b", "-a", "a-", "中文", &"a".repeat(97)] {
        let mut bad = good.clone();
        bad["topics"][0]["topic_key"] = json!(key);
        assert!(parse_plan(&bad.to_string(), &s).is_err(), "{key}");
    }
    for title in [" ".to_string(), "中".repeat(256)] {
        let mut bad = good.clone();
        bad["topics"][0]["title"] = json!(title);
        assert!(parse_plan(&bad.to_string(), &s).is_err());
    }
    let duplicate = json!({"topics":[{"topic_key":"a","title":"A","memory_card_ids":[1]},{"topic_key":"a","title":"A","memory_card_ids":[2]}]});
    assert!(parse_plan(&duplicate.to_string(), &s).is_err());
    assert!(!parse_plan(&unchanged(&s), &s).unwrap().changed);
    let mut reorder: Value = serde_json::from_str(&unchanged(&s)).unwrap();
    reorder["topics"].as_array_mut().unwrap().reverse();
    assert!(!parse_plan(&reorder.to_string(), &s).unwrap().changed);
    reorder["topics"][0]["title"] = json!("new title");
    assert!(parse_plan(&reorder.to_string(), &s).unwrap().changed);
    let mut reverse = s.clone();
    reverse.topics.reverse();
    reverse.memories.reverse();
    assert_eq!(
        s.fingerprint(),
        TopicSnapshot::new("p", reverse.topics, reverse.memories).fingerprint()
    );
}

struct BlockingReviewer {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
#[async_trait::async_trait]
impl MemoryTopicConsolidator for BlockingReviewer {
    async fn consolidate(&self, s: &TopicSnapshot, _: Option<&str>) -> Result<String> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(unchanged(s))
    }
}
struct BlockingClassifier {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
#[async_trait::async_trait]
impl MemoryTopicRefiner for BlockingClassifier {
    async fn refine(
        &self,
        p: &str,
        t: &[MemoryTopic],
        n: &HashMap<Uuid, u64>,
        m: &[PromptMemory],
    ) -> Result<String> {
        self.entered.notify_one();
        self.release.notified().await;
        Classifier.refine(p, t, n, m).await
    }
}
#[tokio::test]
async fn both_topic_workers_share_project_mutex_in_both_directions() -> Result<()> {
    let stores = build_timeline_stores(&StorageConfig::Sqlite(SqliteConfig {
        path: ":memory:".into(),
    }))
    .await?;
    stores.writer.bootstrap().await?;
    seed(&stores, "p").await?;
    stores
        .writer
        .insert_prompt_memory(&card("p", "new", false))
        .await?;
    stores
        .writer
        .insert_prompt_memory(&card("other", "new", false))
        .await?;
    let service = Arc::new(MemoryService::new(stores.writer.clone()));
    let reviewer = Arc::new(BlockingReviewer {
        entered: Default::default(),
        release: Default::default(),
    });
    let task = {
        let s = service.clone();
        let r = reviewer.clone();
        tokio::spawn(async move { s.consolidate_memory_topic_project("p", 2, &*r).await })
    };
    reviewer.entered.notified().await;
    let classifier = Arc::new(BlockingClassifier {
        entered: Default::default(),
        release: Default::default(),
    });
    let classify = {
        let s = service.clone();
        let c = classifier.clone();
        tokio::spawn(async move { s.refine_memory_topic_project("p", 20, &*c).await })
    };
    assert!(
        tokio::time::timeout(Duration::from_millis(75), classifier.entered.notified())
            .await
            .is_err()
    );
    assert_eq!(
        service
            .refine_memory_topic_project("other", 20, &Classifier)
            .await?,
        1
    );
    reviewer.release.notify_one();
    assert!(task.await??);
    tokio::time::timeout(Duration::from_secs(5), classifier.entered.notified()).await?;
    // Classifier now owns the project. Consolidation must wait, even before reading a snapshot.
    let next = {
        let s = service.clone();
        let r = reviewer.clone();
        tokio::spawn(async move { s.consolidate_memory_topic_project("p", 2, &*r).await })
    };
    assert!(
        tokio::time::timeout(Duration::from_millis(75), reviewer.entered.notified())
            .await
            .is_err()
    );
    classifier.release.notify_one();
    assert_eq!(classify.await??, 1);
    tokio::time::timeout(Duration::from_secs(5), reviewer.entered.notified()).await?;
    reviewer.release.notify_one();
    assert!(next.await??);
    Ok(())
}
struct OrderedReviewer(Mutex<Vec<String>>);
#[async_trait::async_trait]
impl MemoryTopicConsolidator for OrderedReviewer {
    async fn consolidate(&self, s: &TopicSnapshot, _: Option<&str>) -> Result<String> {
        self.0.lock().unwrap().push(s.project.clone());
        if s.project == "a" {
            anyhow::bail!("unavailable project");
        }
        Ok(unchanged(s))
    }
}
#[tokio::test]
async fn round_robin_rotates_projects_and_failure_does_not_starve_neighbours() -> Result<()> {
    let stores = build_timeline_stores(&StorageConfig::Sqlite(SqliteConfig {
        path: ":memory:".into(),
    }))
    .await?;
    stores.writer.bootstrap().await?;
    for p in ["a", "b", "c"] {
        seed(&stores, p).await?;
    }
    let service = MemoryService::new(stores.writer.clone());
    let reviewer = OrderedReviewer(Mutex::new(vec![]));
    let mut cursor = None;
    let cfg = PromptMemoryTopicConsolidateJobConfig::default();
    assert_eq!(
        service
            .consolidate_memory_topics_once(&cfg, &reviewer, &mut cursor)
            .await?,
        2
    );
    assert_eq!(*reviewer.0.lock().unwrap(), vec!["a", "b", "c"]);
    for p in ["b", "c"] {
        let mut m = card(p, "a", true);
        m.scope_key.push_str("/new");
        stores.writer.insert_prompt_memory(&m).await?;
    }
    reviewer.0.lock().unwrap().clear();
    assert_eq!(
        service
            .consolidate_memory_topics_once(&cfg, &reviewer, &mut cursor)
            .await?,
        2
    );
    assert_eq!(*reviewer.0.lock().unwrap(), vec!["b", "c", "a"]);
    Ok(())
}

async fn mock_http(
    responses: Vec<Value>,
) -> Result<(
    PromptRunDigestConfig,
    tokio::task::JoinHandle<Result<Vec<Value>>>,
)> {
    use crate::config::{LlmDigestConfig, LlmProvider, LlmRequestLimits, PromptRunLogMode};
    use anyhow::Context;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let task = tokio::spawn(async move {
        let mut requests = vec![];
        for response in responses {
            let (mut socket, _) =
                tokio::time::timeout(Duration::from_secs(120), listener.accept()).await??;
            let mut bytes = vec![];
            loop {
                let mut chunk = [0u8; 4096];
                let n = tokio::time::timeout(Duration::from_secs(120), socket.read(&mut chunk))
                    .await??;
                ensure!(n > 0, "incomplete HTTP request");
                bytes.extend_from_slice(&chunk[..n]);
                if let Some(split) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    let length = std::str::from_utf8(&bytes[..split])?
                        .lines()
                        .filter_map(|l| l.split_once(':'))
                        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                        .context("length")?
                        .1
                        .trim()
                        .parse::<usize>()?;
                    if bytes.len() >= split + 4 + length {
                        requests.push(serde_json::from_slice(
                            &bytes[split + 4..split + 4 + length],
                        )?);
                        break;
                    }
                }
            }
            let body =
                json!({"choices":[{"message":{"content":response.to_string()}}]}).to_string();
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).as_bytes()).await?;
        }
        Ok(requests)
    });
    Ok((
        PromptRunDigestConfig::OpenAi(LlmDigestConfig {
            provider: LlmProvider::OpenAi,
            api_key: String::new(),
            base_url: format!("http://{address}/v1"),
            model: "consolidation-contract".into(),
            max_tokens: 8192,
            temperature: 0.1,
            timeout_seconds: 120,
            log_mode: PromptRunLogMode::Compact,
            request_limits: LlmRequestLimits {
                max_rpm: 1000,
                max_concurrency: 4,
            },
        }),
        task,
    ))
}
#[tokio::test]
async fn real_http_validation_feedback_retries_once_then_preserves_data_on_failure() -> Result<()> {
    let stores = build_timeline_stores(&StorageConfig::Sqlite(SqliteConfig {
        path: ":memory:".into(),
    }))
    .await?;
    stores.writer.bootstrap().await?;
    seed(&stores, "p").await?;
    let service = MemoryService::new(stores.writer.clone());
    let snapshot = stores.writer.load_topic_snapshot("p").await?;
    let invalid = json!({"topics":[{"topic_key":"a","title":"A","memory_card_ids":[1,1]}]});
    let (llm, server) = mock_http(vec![invalid.clone(), invalid.clone()]).await?;
    assert!(
        !service
            .consolidate_memory_topic_project("p", 2, &llm)
            .await?
    );
    let requests = server.await??;
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0]["messages"][0]["content"],
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../prompts/prompt_memory_topic_consolidate.md"
        ))
    );
    assert!(requests[1]["messages"]
        .to_string()
        .contains("appears more than once"));
    assert_eq!(requests[0]["messages"][1], requests[1]["messages"][1]);
    let after = stores.writer.load_topic_snapshot("p").await?;
    assert_eq!(
        serde_json::to_value(&snapshot.topics)?,
        serde_json::to_value(&after.topics)?
    );
    assert_eq!(
        serde_json::to_value(&snapshot.memories)?,
        serde_json::to_value(&after.memories)?
    );
    let (llm, server) =
        mock_http(vec![invalid, serde_json::from_str(&unchanged(&snapshot))?]).await?;
    assert!(
        service
            .consolidate_memory_topic_project("p", 2, &llm)
            .await?
    );
    assert_eq!(server.await??.len(), 2);
    // Listener is closed: any unexpected LLM call would fail this test.
    let restarted = MemoryService::new(stores.writer.clone());
    assert!(
        !restarted
            .consolidate_memory_topic_project("p", 2, &llm)
            .await?
    );
    Ok(())
}
