use super::*;
use crate::{
    config::{MysqlConfig, SqliteConfig, StorageConfig},
    storage::{
        build_timeline_stores, query::RecallMemoryQuery, TimelineReadStoreExt, TimelineStores,
    },
};
use std::collections::{BTreeMap, BTreeSet};

fn ddl_columns(sql: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut tables = BTreeMap::new();
    let mut current = None;
    for line in sql.lines().map(str::trim) {
        if line.starts_with("CREATE TABLE IF NOT EXISTS ") {
            let name = line.split_whitespace().nth(5).unwrap().to_owned();
            tables.insert(name.clone(), BTreeSet::new());
            current = Some(name);
        } else if line.starts_with(')') {
            current = None;
        } else if let Some(table) = &current {
            let name = line.split_whitespace().next().unwrap_or("");
            if !name.is_empty()
                && !["PRIMARY", "UNIQUE", "KEY", "FOREIGN", "CONSTRAINT", "CHECK"].contains(&name)
            {
                tables
                    .get_mut(table)
                    .unwrap()
                    .insert(name.trim_matches('`').to_owned());
            }
        }
    }
    tables
}

fn expected_schema() -> BTreeMap<String, BTreeSet<String>> {
    ddl_columns(include_str!("../../../../docs/schema.mysql.sql"))
}

#[test]
fn canonical_mysql_and_sqlite_have_seven_tables_and_fifteen_memory_columns() {
    let mysql = expected_schema();
    let sqlite = ddl_columns(include_str!("../../storage/sqlite/schema.sql"));
    assert_eq!(mysql, sqlite);
    assert_eq!(mysql.len(), 7);
    assert!(!mysql.contains_key("prompt_memory_extract_cluster_freezes"));
    let expected = "id,topic_id,revision_no,scope_key,project,title,prompt,rationale,remark,status,invalid_at,superseded_by,metadata,created_at,updated_at"
        .split(',').map(str::to_owned).collect();
    assert_eq!(mysql["prompt_memories"], expected);
}

async fn exercise(stores: &TimelineStores) -> Result<Uuid> {
    super::two_layer::atomic_contract(stores.writer.clone(), stores.reader.clone()).await?;
    let mut card = sample_prompt_memory(
        Uuid::new_v4(),
        "project/schema/contract",
        "Schema contract",
        "slim-contract-marker complete knowledge card",
    );
    card.project = Some(format!("__contract_test_{}", Uuid::new_v4()));
    stores.writer.insert_prompt_memory(&card).await?;
    let patch: crate::domain::governance::CurateMemory =
        serde_json::from_value(json!({"remark":"curated schema contract"}))?;
    let updated = stores.writer.curate_prompt_memory(card.id, &patch).await?;
    assert_eq!(updated.remark.as_deref(), Some("curated schema contract"));
    let recalled = stores
        .reader
        .fetch(RecallMemoryQuery {
            memory_id: None,
            project: card.project.clone(),
            search_terms: vec!["slim-contract-marker".into()],
            limit: 10,
            context_order: false,
        })
        .await?;
    assert!(recalled
        .iter()
        .any(|m| m.id == card.id && m.prompt == card.prompt));
    for field in ["environment", "fact_time", "verification_status"] {
        assert!(serde_json::to_value(&updated)?.get(field).is_none());
    }
    Ok(card.id)
}

#[tokio::test]
async fn sqlite_old_columns_are_ignored_and_never_recreated_or_dropped_at_startup() -> Result<()> {
    let path = std::env::temp_dir().join(format!("shrimp-slim-{}.sqlite", Uuid::new_v4()));
    let stores = build_timeline_stores(&StorageConfig::Sqlite(SqliteConfig {
        path: path.to_string_lossy().into_owned(),
    }))
    .await?;
    stores.writer.bootstrap().await?;
    let raw = rusqlite::Connection::open(&path)?;
    let tables = raw
        .prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%'")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut actual = BTreeMap::new();
    for table in tables {
        let cols = raw
            .prepare(&format!("PRAGMA table_info({table})"))?
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<rusqlite::Result<BTreeSet<_>>>()?;
        actual.insert(table, cols);
    }
    assert_eq!(actual, expected_schema());
    exercise(&stores).await?;
    raw.execute_batch(
        "ALTER TABLE prompt_memories ADD COLUMN environment TEXT;
        ALTER TABLE prompt_memories ADD COLUMN fact_time TEXT;
        ALTER TABLE prompt_memories ADD COLUMN verification_status TEXT NOT NULL DEFAULT 'unknown';
        CREATE TABLE prompt_memory_extract_cluster_freezes(id TEXT PRIMARY KEY);",
    )?;
    stores.writer.bootstrap().await?;
    let id = exercise(&stores).await?;
    raw.execute("UPDATE prompt_memories SET environment='production',fact_time='2026-01-01',verification_status='verified_local' WHERE id=?", [id.to_string()])?;
    let card = stores.writer.get_prompt_memory(id).await?.unwrap();
    stores
        .writer
        .update_prompt_memory_in_place(&card, None, &[], &[])
        .await?;
    stores
        .writer
        .curate_prompt_memory(id, &serde_json::from_value(json!({"remark":"preserved"}))?)
        .await?;
    let retained: (String, String, String) = raw.query_row(
        "SELECT environment,fact_time,verification_status FROM prompt_memories WHERE id=?",
        [id.to_string()],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    assert_eq!(
        retained,
        (
            "production".into(),
            "2026-01-01".into(),
            "verified_local".into()
        )
    );
    raw.execute_batch(
        "ALTER TABLE prompt_memories DROP COLUMN environment;
        ALTER TABLE prompt_memories DROP COLUMN fact_time;
        ALTER TABLE prompt_memories DROP COLUMN verification_status;
        DROP TABLE prompt_memory_extract_cluster_freezes;",
    )?;
    stores.writer.bootstrap().await?;
    assert_eq!(
        raw.query_row(
            "SELECT count(*) FROM pragma_table_info('prompt_memories')",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        15
    );
    assert_eq!(
        raw.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%'",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        7
    );
    exercise(&stores).await?;
    drop(raw);
    drop(stores);
    std::fs::remove_file(path)?;
    Ok(())
}

#[tokio::test]
async fn mysql_slim_schema_contract() -> Result<()> {
    let Ok(url) = std::env::var("SHRIMP_TEST_MYSQL_URL") else {
        return Ok(());
    };
    let mut parsed = reqwest::Url::parse(&url)?;
    ensure!(
        parsed.host_str() == Some("127.0.0.1") && parsed.path() == "/shrimp_memory_test",
        "refusing production database"
    );
    let admin = rbatis::RBatis::new();
    admin.link(rbdc_mysql::MysqlDriver {}, &url).await?;
    let name = format!("shrimp_slim_test_{}", Uuid::new_v4().simple());
    admin
        .exec(
            &format!("CREATE DATABASE `{name}` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci"),
            vec![],
        )
        .await?;
    parsed.set_path(&format!("/{name}"));
    let result:Result<()> = async {
        let raw = rbatis::RBatis::new();
        raw.link(rbdc_mysql::MysqlDriver {}, parsed.as_str()).await?;
        let stores = build_timeline_stores(&StorageConfig::Mysql(MysqlConfig{url:parsed.to_string()})).await?;
        stores.writer.bootstrap().await?;
        #[derive(serde::Deserialize)]
        struct Column { table_name:String, column_name:String }
        let columns:Vec<Column> = rbatis::decode(raw.query("SELECT TABLE_NAME AS table_name,COLUMN_NAME AS column_name FROM information_schema.COLUMNS WHERE TABLE_SCHEMA=DATABASE()",vec![]).await?)?;
        let mut actual:BTreeMap<String,BTreeSet<String>>=BTreeMap::new();
        for c in columns { actual.entry(c.table_name).or_default().insert(c.column_name); }
        assert_eq!(actual, expected_schema());
        exercise(&stores).await?;
        raw.exec("ALTER TABLE prompt_memories ADD COLUMN environment VARCHAR(64) NULL, ADD COLUMN fact_time DATETIME(6) NULL, ADD COLUMN verification_status VARCHAR(32) NOT NULL DEFAULT 'unknown'",vec![]).await?;
        raw.exec("CREATE TABLE prompt_memory_extract_cluster_freezes(id VARCHAR(36) PRIMARY KEY)",vec![]).await?;
        stores.writer.bootstrap().await?;
        let id=exercise(&stores).await?;
        raw.exec("UPDATE prompt_memories SET environment='production',fact_time='2026-01-01',verification_status='verified_local' WHERE id=?",vec![id.to_string().into()]).await?;
        let card=stores.writer.get_prompt_memory(id).await?.unwrap();
        stores.writer.update_prompt_memory_in_place(&card,None,&[],&[]).await?;
        stores.writer.curate_prompt_memory(id,&serde_json::from_value(json!({"remark":"preserved"}))?).await?;
        #[derive(serde::Deserialize)] struct Count { n:u64 }
        let rows:Vec<Count>=rbatis::decode(raw.query("SELECT COUNT(*) AS n FROM prompt_memories WHERE id=? AND environment='production' AND fact_time='2026-01-01' AND verification_status='verified_local'",vec![id.to_string().into()]).await?)?;
        assert_eq!(rows[0].n,1);
        raw.exec("ALTER TABLE prompt_memories DROP COLUMN environment,DROP COLUMN fact_time,DROP COLUMN verification_status",vec![]).await?;
        raw.exec("DROP TABLE prompt_memory_extract_cluster_freezes",vec![]).await?;
        stores.writer.bootstrap().await?;
        let rows:Vec<Count>=rbatis::decode(raw.query("SELECT COUNT(*) AS n FROM information_schema.COLUMNS WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME='prompt_memories'",vec![]).await?)?;
        assert_eq!(rows[0].n,15);
        let rows:Vec<Count>=rbatis::decode(raw.query("SELECT COUNT(*) AS n FROM information_schema.TABLES WHERE TABLE_SCHEMA=DATABASE()",vec![]).await?)?;
        assert_eq!(rows[0].n,7);
        exercise(&stores).await?;
        Ok(())
    }.await;
    admin
        .exec(&format!("DROP DATABASE `{name}`"), vec![])
        .await?;
    result
}
