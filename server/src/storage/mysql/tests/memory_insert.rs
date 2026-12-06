use super::*;
use crate::storage::model::PromptMemoryRowModel;
use rbatis::rbdc::db::Row;
use rbdc_mysql::{
    options::MySqlConnectOptions,
    protocol::{text::ColumnType, Row as ProtocolRow},
    result_set::{MySqlColumn, MySqlTypeInfo},
    row::MySqlRow,
    value::MySqlValueFormat,
};

// Decode real driver values without a server: nullable text columns currently
// become empty strings/bytes, and JSON_UNQUOTE expressions may return BLOBs.
fn mysql_text(column_type: ColumnType, value: Option<&str>) -> Value {
    let mut row = MySqlRow {
        row: ProtocolRow {
            storage: vec![value.map(|s| s.as_bytes().to_vec())],
            values: vec![value.map(|s| 0..s.len())],
        },
        format: MySqlValueFormat::Binary,
        columns: std::sync::Arc::new(vec![MySqlColumn {
            ordinal: 0,
            name: "value".into(),
            type_info: MySqlTypeInfo::binary(column_type),
        }]),
        column_names: Default::default(),
        option: std::sync::Arc::new(MySqlConnectOptions::default()),
    };
    row.get(0).unwrap()
}

fn memory(topic_id: Option<Uuid>) -> PromptMemory {
    let row: PromptMemoryRowModel = serde_json::from_value(serde_json::json!({
            "id": Uuid::new_v4(), "topic_id": topic_id, "project": "demo",
            "scope_key": "demo/a", "title": "标题", "prompt": "正文",
            "status": "active", "revision_no":1, "updated_at":"2026-06-15 12:00:00.000000", "metadata": "{}", "created_at": "2026-06-15 12:00:00.000000"
        })).unwrap();
    row.into_domain().unwrap()
}

fn alias(status: &str, next_id: Value) -> Value {
    let mut row = rbs::to_value(serde_json::json!({"status":status})).unwrap();
    row["next_id"] = next_id;
    Value::Array(vec![row])
}

fn saved(topic_id: Value) -> Value {
    let mut row = rbs::to_value(serde_json::json!({})).unwrap();
    row["topic_id"] = topic_id;
    Value::Array(vec![row])
}

#[tokio::test]
async fn insert_accepts_mysql_null_alias_and_unbound_topic() {
    for column_type in [
        ColumnType::VarString,
        ColumnType::LongBlob,
        ColumnType::Null,
    ] {
        for topic_id in [Some(Uuid::new_v4()), None] {
            let db = RecordingExecutor::new(Ok(1), None);
            let memory = memory(topic_id);
            if topic_id.is_some() {
                db.replies
                    .lock()
                    .unwrap()
                    .push_back(alias("active", mysql_text(column_type, None)));
            }
            db.replies.lock().unwrap().push_back(saved(mysql_text(
                ColumnType::VarString,
                topic_id.map(|id| id.to_string()).as_deref(),
            )));
            assert_eq!(
                governance::insert_in_transaction(&db, &memory)
                    .await
                    .unwrap(),
                topic_id
            );
            assert!(db
                .statements
                .lock()
                .unwrap()
                .iter()
                .any(|(sql, _)| sql.contains("INSERT INTO prompt_memories")));
        }
    }
}

#[tokio::test]
async fn insert_resolves_mysql_blob_alias_and_returns_persisted_binding() {
    let db = RecordingExecutor::new(Ok(0), None);
    let source = Uuid::new_v4();
    let target = Uuid::new_v4();
    let persisted = Uuid::new_v4();
    db.replies.lock().unwrap().extend([
        alias(
            "archived",
            mysql_text(ColumnType::LongBlob, Some(&target.to_string())),
        ),
        alias("active", mysql_text(ColumnType::LongBlob, None)),
        saved(mysql_text(
            ColumnType::VarString,
            Some(&persisted.to_string()),
        )),
    ]);
    assert_eq!(
        governance::insert_in_transaction(&db, &memory(Some(source)))
            .await
            .unwrap(),
        Some(persisted)
    );
    let statements = db.statements.lock().unwrap();
    assert!(statements[0].0.contains("FOR SHARE"));
    assert_eq!(statements[1].1[0], Value::from(target.to_string()));
    assert!(statements[2].0.contains("INSERT INTO prompt_memories"));
    assert_eq!(statements[2].1[1], Value::from(target.to_string()));
}

#[tokio::test]
async fn insert_rejects_archived_topics_without_valid_target_before_writing() {
    for target in [None, Some("not-a-uuid")] {
        let db = RecordingExecutor::new(Ok(1), None);
        db.replies
            .lock()
            .unwrap()
            .push_back(alias("archived", mysql_text(ColumnType::LongBlob, target)));
        assert!(
            governance::insert_in_transaction(&db, &memory(Some(Uuid::new_v4())))
                .await
                .is_err()
        );
        assert_eq!(db.statements.lock().unwrap().len(), 1);
    }
}
