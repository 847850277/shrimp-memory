use std::collections::{BTreeMap, BTreeSet};

use super::*;
use schema::BUSINESS_TABLES;

const UNICODE: &str = "utf8mb4_unicode_ci";
const GENERAL: &str = "utf8mb4_general_ci";
const TABLE_OPTIONS: &str =
    "ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci COMMENT='";
const LEGACY_FK: &str = "fk_prompt_runs_prompt_memory";
const DROP_FK: &str = "ALTER TABLE prompt_runs DROP FOREIGN KEY `fk_prompt_runs_prompt_memory`";

struct Table {
    default: &'static str,
    key_column: Option<(&'static str, &'static str)>,
    other_columns: Vec<(&'static str, &'static str)>,
}

impl Default for Table {
    fn default() -> Self {
        Self {
            default: UNICODE,
            key_column: Some(("utf8mb4", UNICODE)),
            other_columns: Vec::new(),
        }
    }
}

struct Catalog {
    tables: BTreeMap<String, Table>,
    foreign_keys: BTreeSet<&'static str>,
    missing_columns: bool,
    missing_indexes: BTreeSet<String>,
    fail_conversion: Option<&'static str>,
    concurrent_repair: bool,
    memory_field_lengths: BTreeMap<String, u64>,
    fail_memory_widen: Option<&'static str>,
}

// Exercise the production bootstrap entry point against an in-memory catalog.
// Its state, including successful DDL before an error, survives a second bootstrap.
struct SchemaDb {
    recorder: RecordingExecutor,
    catalog: Mutex<Catalog>,
}

impl SchemaDb {
    fn new(foreign_keys: &[&'static str]) -> Self {
        Self {
            recorder: RecordingExecutor::new(Ok(0), None),
            catalog: Mutex::new(Catalog {
                tables: BUSINESS_TABLES
                    .into_iter()
                    .map(|table| (table.into(), Table::default()))
                    .collect(),
                foreign_keys: foreign_keys.iter().copied().collect(),
                missing_columns: false,
                missing_indexes: BTreeSet::new(),
                fail_conversion: None,
                concurrent_repair: false,
                memory_field_lengths: [("title".into(), 500), ("scope_key".into(), 200)].into(),
                fail_memory_widen: None,
            }),
        }
    }

    fn legacy(&self, table: &str) {
        self.catalog
            .lock()
            .unwrap()
            .tables
            .get_mut(table)
            .unwrap()
            .default = GENERAL;
    }

    fn statements(&self) -> Vec<String> {
        self.recorder
            .statements
            .lock()
            .unwrap()
            .drain(..)
            .map(|(sql, _)| sql)
            .collect()
    }

    fn ddl(&self) -> Vec<String> {
        self.statements()
            .into_iter()
            .filter(|sql| !sql.starts_with("SELECT "))
            .collect()
    }
}

impl RBatisRef for SchemaDb {
    fn rb_ref(&self) -> &RBatis {
        self.recorder.rb_ref()
    }
}

impl Executor for SchemaDb {
    fn id(&self) -> i64 {
        self.recorder.id()
    }

    fn query(&self, sql: &str, args: Vec<Value>) -> DbFuture<'_, Value> {
        let mut catalog = self.catalog.lock().unwrap();
        let count = |n: u64| Value::Array(vec![rbs::value! {"count": n}]);
        let rows = if sql.contains("FROM information_schema.TABLES") {
            assert_eq!(args, BUSINESS_TABLES.map(Value::from));
            assert!(
                sql.contains("TABLE_SCHEMA = DATABASE()")
                    && sql.contains("TABLE_TYPE = 'BASE TABLE'")
            );
            if sql.contains("LEFT JOIN information_schema.COLUMNS") {
                for condition in [
                    "c.TABLE_SCHEMA = t.TABLE_SCHEMA",
                    "c.TABLE_NAME = t.TABLE_NAME",
                    "c.CHARACTER_SET_NAME IS NOT NULL",
                ] {
                    assert!(sql.contains(condition));
                }
                let mut rows = Vec::new();
                for (name, table) in &catalog.tables {
                    let default = table.default;
                    let columns = std::iter::once(table.key_column)
                        .chain(table.other_columns.iter().copied().map(Some));
                    for column in columns {
                        let charset = column.map(|(charset, _)| charset);
                        let collation = column.map(|(_, collation)| collation);
                        rows.push(rbs::value! {"table_name": name, "table_collation": default, "column_charset": charset, "column_collation": collation});
                    }
                }
                Value::Array(rows)
            } else {
                Value::Array(
                    catalog
                        .tables
                        .keys()
                        .map(|name| rbs::value! {"table_name": name})
                        .collect(),
                )
            }
        } else if sql.contains("CONSTRAINT_TYPE = 'FOREIGN KEY'") {
            assert!(sql.contains("information_schema.TABLE_CONSTRAINTS"));
            assert!(
                sql.contains("TABLE_SCHEMA = DATABASE()")
                    && sql.contains("TABLE_NAME = 'prompt_runs'")
            );
            Value::Array(
                catalog
                    .foreign_keys
                    .iter()
                    .map(|name| rbs::value! {"constraint_name": name})
                    .collect(),
            )
        } else if sql.contains("GET_LOCK") {
            if catalog.concurrent_repair {
                for table in catalog.tables.values_mut() {
                    *table = Table::default();
                }
                catalog.foreign_keys.clear();
                catalog.missing_indexes.clear();
                catalog.memory_field_lengths =
                    [("title".into(), 500), ("scope_key".into(), 200)].into();
            }
            count(1)
        } else if sql.contains("FROM information_schema.STATISTICS") {
            let name = args[1].as_str().unwrap();
            count(u64::from(!catalog.missing_indexes.contains(name)))
        } else if sql.contains("CHARACTER_MAXIMUM_LENGTH >= ?") {
            assert!(
                sql.contains("TABLE_SCHEMA = DATABASE()")
                    && sql.contains("TABLE_NAME = 'prompt_memories'")
            );
            count(u64::from(
                catalog.memory_field_lengths[args[0].as_str().unwrap()]
                    >= args[1].as_u64().unwrap(),
            ))
        } else {
            assert!(sql.starts_with("SELECT COUNT(*)") && sql.contains("information_schema."));
            count(u64::from(
                !(catalog.missing_columns && sql.contains("information_schema.COLUMNS")),
            ))
        };
        self.recorder
            .statements
            .lock()
            .unwrap()
            .push((sql.into(), args));
        Box::pin(std::future::ready(Ok(rows)))
    }

    fn exec(&self, sql: &str, args: Vec<Value>) -> DbFuture<'_, ExecResult> {
        let sql = sql.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut catalog = self.catalog.lock().unwrap();
        self.recorder
            .statements
            .lock()
            .unwrap()
            .push((sql.clone(), args));
        if sql.starts_with("ALTER TABLE prompt_runs DROP FOREIGN KEY ") {
            assert!(!catalog.foreign_keys.is_empty());
            catalog.foreign_keys.clear();
        } else if sql.contains(" CONVERT TO CHARACTER SET ") {
            let name = sql.split_whitespace().nth(2).unwrap();
            assert!(
                catalog.foreign_keys.is_empty(),
                "legacy constraints must be removed before conversion"
            );
            if catalog.fail_conversion == Some(name) {
                return Box::pin(std::future::ready(Err("simulated DDL failure".into())));
            }
            *catalog.tables.get_mut(name).unwrap() = Table::default();
        } else if sql.starts_with("ALTER TABLE prompt_memories MODIFY COLUMN ") {
            let column = sql.split_whitespace().nth(5).unwrap();
            if catalog.fail_memory_widen == Some(column) {
                return Box::pin(std::future::ready(Err("simulated widening failure".into())));
            }
            let capacity = sql
                .split_whitespace()
                .nth(6)
                .unwrap()
                .trim_start_matches("VARCHAR(")
                .trim_end_matches(')')
                .parse::<u64>()
                .unwrap();
            assert!(capacity > catalog.memory_field_lengths[column]);
            catalog.memory_field_lengths.insert(column.into(), capacity);
        } else if sql.contains(" ADD KEY ") || sql.contains(" ADD UNIQUE KEY ") {
            let definition = sql.split_once(" ADD ").unwrap().1;
            let name = definition
                .strip_prefix("UNIQUE ")
                .unwrap_or(definition)
                .strip_prefix("KEY ")
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap();
            assert!(catalog.missing_indexes.remove(name));
        } else if sql.starts_with("CREATE TABLE IF NOT EXISTS ") {
            let name = sql.split_whitespace().nth(5).unwrap();
            catalog.tables.insert(name.into(), Table::default());
        } else {
            assert!(
                sql.contains(" ADD COLUMN "),
                "unexpected bootstrap DDL: {sql}"
            );
        }
        Box::pin(std::future::ready(Ok(ExecResult {
            rows_affected: 0,
            last_insert_id: Value::Null,
        })))
    }
}

fn convert(table: &str) -> String {
    format!("ALTER TABLE {table} CONVERT TO CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci")
}

#[tokio::test]
async fn aligned_schema_is_read_only_and_does_not_take_a_migration_lock() {
    let db = SchemaDb::new(&[]);
    db.catalog
        .lock()
        .unwrap()
        .tables
        .get_mut("prompt_run_tags")
        .unwrap()
        .key_column = None;
    MysqlStore::bootstrap_schema(&db).await.unwrap();
    let sql = db.statements();
    assert!(sql
        .iter()
        .any(|s| s.contains("c.CHARACTER_SET_NAME IS NOT NULL")));
    assert!(sql
        .iter()
        .all(|s| s.starts_with("SELECT ") && !s.contains("GET_LOCK")));
}

#[tokio::test]
async fn missing_indexes_use_canonical_definitions_and_recheck_after_the_lock() {
    for concurrent in [false, true] {
        let db = SchemaDb::new(&[]);
        {
            let mut catalog = db.catalog.lock().unwrap();
            catalog.missing_indexes = [
                "uk_memory_topics_project_key".into(),
                "idx_prompt_runs_session_created_at".into(),
            ]
            .into();
            catalog.concurrent_repair = concurrent;
        }
        MysqlStore::bootstrap_schema(&db).await.unwrap();
        let sql = db.statements();
        let lock = sql.iter().position(|s| s.contains("GET_LOCK")).unwrap();
        let changes = sql
            .iter()
            .enumerate()
            .filter(|(_, s)| s.starts_with("ALTER TABLE "))
            .collect::<Vec<_>>();
        if concurrent {
            assert!(changes.is_empty());
        } else {
            assert_eq!(changes.len(), 2);
            assert!(changes.iter().all(|(index, _)| *index > lock));
            assert_eq!(changes[0].1, "ALTER TABLE memory_topics ADD UNIQUE KEY uk_memory_topics_project_key (project, topic_key)");
            assert_eq!(changes[1].1, "ALTER TABLE prompt_runs ADD KEY idx_prompt_runs_session_created_at (session_id, created_at)");
        }
        MysqlStore::bootstrap_schema(&db).await.unwrap();
        assert!(db
            .statements()
            .iter()
            .all(|s| s.starts_with("SELECT ") && !s.contains("GET_LOCK")));
    }
}

#[tokio::test]
async fn conversion_only_drops_constraints_that_exist_and_never_recreates_them() {
    for keys in [&[LEGACY_FK][..], &[]] {
        let db = SchemaDb::new(keys);
        db.legacy("prompt_memories");
        db.legacy("prompt_runs");
        MysqlStore::bootstrap_schema(&db).await.unwrap();
        let mut expected = vec![convert("prompt_memories"), convert("prompt_runs")];
        if !keys.is_empty() {
            expected.insert(0, DROP_FK.into());
        }
        assert_eq!(db.ddl(), expected);
        MysqlStore::bootstrap_schema(&db).await.unwrap();
        assert!(db
            .statements()
            .iter()
            .all(|s| s.starts_with("SELECT ") && !s.contains("GET_LOCK")));
    }
}

#[tokio::test]
async fn column_overrides_convert_only_the_affected_tables() {
    for (table, charset, collation) in [
        ("prompt_runs", "utf8mb4", "utf8mb4_0900_ai_ci"),
        ("prompt_memories", "utf8mb4", GENERAL),
        ("memory_topics", "latin1", "latin1_swedish_ci"),
    ] {
        let db = SchemaDb::new(&[LEGACY_FK]);
        db.catalog
            .lock()
            .unwrap()
            .tables
            .get_mut(table)
            .unwrap()
            .other_columns
            .push((charset, collation));
        MysqlStore::bootstrap_schema(&db).await.unwrap();
        assert_eq!(db.ddl(), [DROP_FK.to_string(), convert(table)]);
    }
}

#[tokio::test]
async fn aligned_legacy_schema_drops_the_fk_once_under_the_migration_lock() {
    let db = SchemaDb::new(&[LEGACY_FK]);
    MysqlStore::bootstrap_schema(&db).await.unwrap();
    let sql = db.statements();
    let lock = sql.iter().position(|s| s.contains("GET_LOCK")).unwrap();
    let inspections: Vec<_> = sql
        .iter()
        .enumerate()
        .filter(|(_, s)| s.contains("CONSTRAINT_TYPE = 'FOREIGN KEY'"))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(inspections.len(), 2);
    assert!(inspections[0] < lock && lock < inspections[1]);
    assert!(sql[..=inspections[1]]
        .iter()
        .all(|s| s.starts_with("SELECT ")));
    assert_eq!(
        sql.iter()
            .filter(|s| !s.starts_with("SELECT "))
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [DROP_FK]
    );
    assert!(db.catalog.lock().unwrap().foreign_keys.is_empty());

    MysqlStore::bootstrap_schema(&db).await.unwrap();
    assert!(db
        .statements()
        .iter()
        .all(|s| s.starts_with("SELECT ") && !s.contains("GET_LOCK")));
}

#[tokio::test]
async fn imported_constraint_names_are_quoted_and_removed_in_one_alter() {
    let db = SchemaDb::new(&["prompt_runs_ibfk_1", "legacy`binding"]);
    MysqlStore::bootstrap_schema(&db).await.unwrap();
    assert_eq!(db.ddl(), ["ALTER TABLE prompt_runs DROP FOREIGN KEY `legacy``binding`, DROP FOREIGN KEY `prompt_runs_ibfk_1`"]);
}

#[tokio::test]
async fn bootstrap_rechecks_after_a_concurrent_schema_repair() {
    let db = SchemaDb::new(&[LEGACY_FK]);
    db.legacy("prompt_memories");
    db.catalog.lock().unwrap().concurrent_repair = true;
    db.catalog.lock().unwrap().memory_field_lengths =
        [("title".into(), 255), ("scope_key".into(), 128)].into();
    MysqlStore::bootstrap_schema(&db).await.unwrap();
    let sql = db.statements();
    assert_eq!(sql.iter().filter(|s| s.contains("GET_LOCK")).count(), 1);
    assert!(sql.iter().all(|s| s.starts_with("SELECT ")));
}

#[tokio::test]
async fn memory_field_expansion_is_locked_idempotent_and_never_shrinks() {
    let db = SchemaDb::new(&[]);
    db.catalog.lock().unwrap().memory_field_lengths =
        [("title".into(), 255), ("scope_key".into(), 128)].into();
    MysqlStore::bootstrap_schema(&db).await.unwrap();
    let sql = db.statements();
    let lock = sql.iter().position(|s| s.contains("GET_LOCK")).unwrap();
    let changes: Vec<_> = sql
        .iter()
        .enumerate()
        .filter(|(_, s)| s.starts_with("ALTER "))
        .collect();
    assert_eq!(changes.len(), 2);
    assert!(changes.iter().all(|(i, _)| *i > lock));
    assert!(changes[0].1.contains("scope_key VARCHAR(200)"));
    assert!(changes[1].1.contains("title VARCHAR(500)"));
    for wider in [false, true] {
        if wider {
            db.catalog.lock().unwrap().memory_field_lengths =
                [("title".into(), 800), ("scope_key".into(), 400)].into();
        }
        MysqlStore::bootstrap_schema(&db).await.unwrap();
        assert!(db
            .statements()
            .iter()
            .all(|s| s.starts_with("SELECT ") && !s.contains("GET_LOCK")));
    }
}

#[tokio::test]
async fn interrupted_memory_field_expansion_resumes_only_the_remaining_column() {
    let db = SchemaDb::new(&[]);
    {
        let mut catalog = db.catalog.lock().unwrap();
        catalog.memory_field_lengths = [("title".into(), 255), ("scope_key".into(), 128)].into();
        catalog.fail_memory_widen = Some("title");
    }
    let error = MysqlStore::bootstrap_schema(&db).await.unwrap_err();
    assert!(format!("{error:#}").contains("failed to widen prompt_memories.title"));
    db.statements();
    db.catalog.lock().unwrap().fail_memory_widen = None;
    MysqlStore::bootstrap_schema(&db).await.unwrap();
    let ddl = db.ddl();
    assert_eq!(ddl.len(), 1);
    assert!(ddl[0].contains("title VARCHAR(500)"));
}

#[tokio::test]
async fn interrupted_conversion_resumes_without_recreating_the_removed_fk() {
    let db = SchemaDb::new(&[LEGACY_FK]);
    db.legacy("prompt_runs");
    db.legacy("memory_topics");
    db.catalog.lock().unwrap().fail_conversion = Some("memory_topics");
    let error = MysqlStore::bootstrap_schema(&db).await.unwrap_err();
    assert!(format!("{error:#}").contains("failed to convert memory_topics"));
    assert_eq!(
        db.ddl(),
        [
            DROP_FK.into(),
            convert("prompt_runs"),
            convert("memory_topics")
        ]
    );
    assert!(db.catalog.lock().unwrap().foreign_keys.is_empty());
    db.catalog.lock().unwrap().fail_conversion = None;
    MysqlStore::bootstrap_schema(&db).await.unwrap();
    assert_eq!(db.ddl(), [convert("memory_topics")]);
}

#[tokio::test]
async fn a_partly_converted_pair_resumes_with_the_remaining_table() {
    let db = SchemaDb::new(&[LEGACY_FK]);
    {
        let mut catalog = db.catalog.lock().unwrap();
        for name in ["prompt_memories", "prompt_runs"] {
            catalog.tables.get_mut(name).unwrap().key_column = Some(("utf8mb4", GENERAL));
        }
        catalog.fail_conversion = Some("prompt_runs");
    }
    let error = MysqlStore::bootstrap_schema(&db).await.unwrap_err();
    assert!(format!("{error:#}").contains("failed to convert prompt_runs"));
    assert!(db.catalog.lock().unwrap().foreign_keys.is_empty());
    assert_eq!(
        db.ddl(),
        [
            DROP_FK.into(),
            convert("prompt_memories"),
            convert("prompt_runs")
        ]
    );

    db.catalog.lock().unwrap().fail_conversion = None;
    MysqlStore::bootstrap_schema(&db).await.unwrap();
    assert_eq!(db.ddl(), [convert("prompt_runs")]);
}

#[tokio::test]
async fn all_seven_new_tables_have_explicit_charset_and_application_managed_links() {
    let db = SchemaDb::new(&[]);
    db.catalog.lock().unwrap().tables.clear();
    MysqlStore::bootstrap_schema(&db).await.unwrap();
    let sql = db.statements();
    let check = sql
        .iter()
        .position(|s| s.contains("LEFT JOIN information_schema.COLUMNS"))
        .unwrap();
    let creates: Vec<_> = sql[..check]
        .iter()
        .filter(|s| s.starts_with("CREATE TABLE "))
        .collect();
    assert_eq!(creates.len(), BUSINESS_TABLES.len());
    for table in BUSINESS_TABLES {
        assert!(creates.iter().any(|s| s
            .starts_with(&format!("CREATE TABLE IF NOT EXISTS {table} ("))
            && s.contains(TABLE_OPTIONS)));
    }
    // The executed statements are exactly the manual setup schema, including
    // every column and index, not a second set of mapper-owned definitions.
    for table in crate::storage::schema::mysql_tables().unwrap() {
        let canonical = table
            .create_sql
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(creates
            .iter()
            .any(|executed| executed.as_str() == canonical));
    }
    assert!(creates.iter().all(|s| {
        let ddl = s.to_ascii_uppercase();
        !ddl.contains("FOREIGN KEY") && !ddl.contains("REFERENCES ")
    }));
    assert!(sql
        .iter()
        .all(|s| s.starts_with("SELECT ") || s.starts_with("CREATE TABLE ")));
}

#[tokio::test]
async fn incremental_columns_on_imported_tables_precede_charset_conversion() {
    let db = SchemaDb::new(&[]);
    db.legacy("prompt_runs");
    db.catalog.lock().unwrap().missing_columns = true;
    MysqlStore::bootstrap_schema(&db).await.unwrap();
    let sql = db.statements();
    let check = sql
        .iter()
        .position(|s| s.contains("LEFT JOIN information_schema.COLUMNS"))
        .unwrap();
    let string_adds: Vec<_> = sql[..check]
        .iter()
        .filter(|s| s.contains(" ADD COLUMN ") && (s.contains(" VARCHAR(") || s.contains(" TEXT ")))
        .collect();
    assert_eq!(string_adds.len(), 5);
    for removed in [
        "environment",
        "fact_time",
        "verification_status",
        "knowledge_series_id",
        "version_no",
        "previous_version_id",
        "relation_type",
        "related_memory_id",
    ] {
        assert!(
            sql.iter().all(|statement| !statement.contains(removed)),
            "bootstrap resurrected {removed}"
        );
    }
    assert!(string_adds
        .iter()
        .all(|s| s.contains(" CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci ")));
    let ddl: Vec<_> = sql[check..]
        .iter()
        .filter(|s| !s.starts_with("SELECT "))
        .cloned()
        .collect();
    assert_eq!(ddl, [convert("prompt_runs")]);
}

#[tokio::test]
async fn two_layer_mysql_ddl_and_bootstrap_never_restore_removed_columns() {
    let db = SchemaDb::new(&[]);
    db.catalog.lock().unwrap().tables.clear();
    MysqlStore::bootstrap_schema(&db).await.unwrap();
    let ddl = db.ddl().join("\n");
    let documented = crate::storage::schema::MYSQL;
    for text in [ddl.as_str(), documented] {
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
            assert!(!text.contains(removed), "removed column {removed}");
        }
        assert!(text.contains("revision_no") && text.contains("updated_at"));
    }
    assert!(!documented.contains("USE shrimp_memory;"));
}
