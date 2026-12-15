use super::*;
use crate::storage::schema::{mysql_tables, MYSQL};
use schema::BUSINESS_TABLES;

fn catalog(names: &[&str]) -> Value {
    Value::Array(
        names
            .iter()
            .map(|&name| rbs::value! {"table_name": name})
            .collect(),
    )
}

fn assert_catalog_read((sql, args): &(String, Vec<Value>)) {
    assert!(sql.starts_with("SELECT TABLE_NAME AS table_name FROM information_schema.TABLES"));
    assert!(sql.contains("TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE'"));
    assert_eq!(args.as_slice(), BUSINESS_TABLES.map(Value::from));
}

// Simulate another instance creating tables while this connection waits for the lock.
async fn bootstrap_with_missing_tables(before_lock: &[&str], after_lock: &[&str]) -> Vec<String> {
    let db = RecordingExecutor::new(Ok(0), None);
    db.replies.lock().unwrap().extend([
        catalog(before_lock),
        Value::Array(vec![rbs::value! {"count": 1u64}]),
        catalog(after_lock),
    ]);
    MysqlStore::bootstrap_schema(&db).await.unwrap();

    let statements = db.statements.into_inner().unwrap();
    assert_catalog_read(&statements[0]);
    assert!(statements[1].0.starts_with("SELECT GET_LOCK("));
    assert!(statements[1]
        .0
        .contains("'shrimp-memory/bootstrap/', DATABASE()"));
    assert_catalog_read(&statements[2]);
    statements
        .into_iter()
        .skip(3)
        .map(|(sql, args)| {
            assert!(args.is_empty());
            assert!(sql.starts_with("CREATE TABLE IF NOT EXISTS "), "{sql}");
            sql
        })
        .collect()
}

#[tokio::test]
async fn empty_database_creates_all_seven_tables_from_the_canonical_ddl() {
    let created = bootstrap_with_missing_tables(&[], &[]).await;
    let expected: Vec<_> = mysql_tables()
        .unwrap()
        .into_iter()
        .map(|t| t.create_sql)
        .collect();
    assert_eq!(created.len(), 7);
    assert_eq!(created, expected);
    assert!(created.iter().any(|sql| {
        sql.starts_with("CREATE TABLE IF NOT EXISTS prompt_memory_extract_jobs (")
            && sql.contains("selected_run_ids JSON NULL")
    }));
    for sql in &created {
        assert!(sql.contains("ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci"));
        let ddl = sql.to_ascii_uppercase();
        assert!(!ddl.contains("FOREIGN KEY") && !ddl.contains("REFERENCES "));
    }
}

#[tokio::test]
async fn existing_tables_require_only_one_catalog_read() {
    let db = RecordingExecutor::new(Ok(0), None);
    db.replies
        .lock()
        .unwrap()
        .push_back(catalog(&BUSINESS_TABLES));
    MysqlStore::bootstrap_schema(&db).await.unwrap();

    let statements = db.statements.into_inner().unwrap();
    assert_eq!(statements.len(), 1);
    assert_catalog_read(&statements[0]);
}

#[tokio::test]
async fn partial_database_creates_only_the_missing_table() {
    let existing = &BUSINESS_TABLES[1..];
    let created = bootstrap_with_missing_tables(existing, existing).await;
    let missing = mysql_tables()
        .unwrap()
        .into_iter()
        .find(|t| t.name == BUSINESS_TABLES[0])
        .unwrap();
    assert_eq!(created, [missing.create_sql]);
}

#[tokio::test]
async fn tables_created_while_waiting_for_the_lock_are_skipped() {
    let created = bootstrap_with_missing_tables(&[], &BUSINESS_TABLES).await;
    assert!(created.is_empty());
}

#[tokio::test]
async fn a_denied_creation_lock_stops_before_any_ddl() {
    let db = RecordingExecutor::new(Ok(0), None);
    db.replies.lock().unwrap().extend([
        catalog(&[]),
        Value::Array(vec![rbs::value! {"count": 0u64}]),
    ]);
    let err = MysqlStore::bootstrap_schema(&db).await.unwrap_err();
    assert!(err
        .to_string()
        .contains("did not grant the schema bootstrap lock"));
    let statements = db.statements.into_inner().unwrap();
    assert_eq!(statements.len(), 2);
    assert_catalog_read(&statements[0]);
    assert!(statements[1].0.starts_with("SELECT GET_LOCK("));
}

#[test]
fn canonical_ddl_omits_retired_columns_and_leaves_database_selection_to_the_caller() {
    for removed in [
        "environment",
        "fact_time",
        "verification_status",
        "knowledge_series_id",
        "version_no",
        "previous_version_id",
        "related_memory_id",
        "relation_type",
    ] {
        assert!(!MYSQL.contains(removed), "removed column {removed}");
    }
    assert!(MYSQL.contains("revision_no") && MYSQL.contains("updated_at"));
    assert!(!MYSQL.contains("USE shrimp_memory;"));
}
