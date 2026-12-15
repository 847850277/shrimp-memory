use std::collections::HashSet;

use anyhow::{ensure, Context, Result};
use rbatis::executor::Executor;
use rbs::Value;
use serde::{de::DeserializeOwned, Deserialize};

use crate::storage::schema::mysql_tables;

pub(super) const BUSINESS_TABLES: [&str; 7] = [
    "prompt_memories",
    "prompt_runs",
    "memory_topics",
    "prompt_memory_sources",
    "prompt_run_tags",
    "prompt_memory_extract_jobs",
    "prompt_run_digest_jobs",
];

pub(super) struct SchemaBootstrap<'a> {
    db: &'a dyn Executor,
}

#[derive(Deserialize)]
struct TableName {
    table_name: String,
}

#[derive(Deserialize)]
struct Count {
    count: u64,
}

impl<'a> SchemaBootstrap<'a> {
    pub(super) fn new(db: &'a dyn Executor) -> Self {
        Self { db }
    }

    /// Validate the embedded DDL before inspecting or creating any tables.
    pub(super) async fn run(&self) -> Result<()> {
        let tables = mysql_tables()?;
        ensure!(
            tables.len() == BUSINESS_TABLES.len()
                && tables
                    .iter()
                    .all(|table| BUSINESS_TABLES.contains(&table.name)),
            "canonical schema and business table catalog differ"
        );
        let existing = self.existing_tables().await?;
        if tables.iter().all(|table| existing.contains(table.name)) {
            return Ok(());
        }

        // Another instance may have created tables while we waited.
        self.acquire_creation_lock().await?;
        let existing = self.existing_tables().await?;
        for table in tables {
            if !existing.contains(table.name) {
                self.db
                    .exec(&table.create_sql, vec![])
                    .await
                    .with_context(|| {
                        format!("failed to create {} from canonical schema", table.name)
                    })?;
            }
        }
        Ok(())
    }

    async fn query<T: DeserializeOwned>(&self, sql: &str, args: Vec<Value>) -> Result<T> {
        Ok(rbatis::decode(self.db.query(sql, args).await?)?)
    }

    // Keep the public bootstrap lock namespace stable in future versions so
    // instances coordinate schema changes against the same database.
    async fn acquire_creation_lock(&self) -> Result<()> {
        let row: Count = self
            .query(
                "SELECT GET_LOCK(SHA2(CONCAT('shrimp-memory/bootstrap/', DATABASE()), 256), -1) AS count",
                vec![],
            )
            .await
            .context("failed to acquire the schema bootstrap lock")?;
        ensure!(
            row.count == 1,
            "MySQL did not grant the schema bootstrap lock"
        );
        Ok(())
    }

    async fn existing_tables(&self) -> Result<HashSet<String>> {
        let rows: Vec<TableName> = self
            .query(
                "SELECT TABLE_NAME AS table_name FROM information_schema.TABLES
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE'
                   AND TABLE_NAME IN (?, ?, ?, ?, ?, ?, ?)",
                BUSINESS_TABLES.map(Value::from).into(),
            )
            .await
            .context("failed to inspect business tables")?;
        Ok(rows.into_iter().map(|row| row.table_name).collect())
    }
}
