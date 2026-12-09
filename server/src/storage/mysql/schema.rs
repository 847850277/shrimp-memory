use std::collections::HashSet;

use anyhow::{ensure, Context, Result};
use rbatis::executor::Executor;
use rbs::Value;
use serde::{de::DeserializeOwned, Deserialize};

use crate::storage::schema::{mysql_tables, MysqlTable};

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
    locked: bool,
}

#[derive(Deserialize)]
struct TableName {
    table_name: String,
}

#[derive(Deserialize)]
struct TableCollation {
    table_name: String,
    table_collation: String,
    column_charset: Option<String>,
    column_collation: Option<String>,
}

#[derive(Deserialize)]
struct Count {
    count: u64,
}

impl<'a> SchemaBootstrap<'a> {
    pub(super) fn new(db: &'a dyn Executor) -> Self {
        Self { db, locked: false }
    }

    /// All fresh-table, index and supported legacy-column definitions come from
    /// the same SQL file. This list names compatibility checks, not another DDL.
    pub(super) async fn run(&mut self) -> Result<()> {
        let tables = mysql_tables()?;
        ensure!(
            tables.len() == BUSINESS_TABLES.len()
                && BUSINESS_TABLES
                    .iter()
                    .all(|name| tables.iter().any(|t| t.name == *name)),
            "canonical schema and business table catalog differ"
        );
        let existing = self.existing_tables().await?;
        for table in &tables {
            if !existing.contains(table.name) {
                self.db
                    .exec(&table.create_sql, vec![])
                    .await
                    .with_context(|| {
                        format!("failed to create {} from canonical schema", table.name)
                    })?;
                continue;
            }
            self.ensure_primary_key_exists(
                table.name,
                &format!(
                    "ALTER TABLE {} ADD PRIMARY KEY ({})",
                    table.name, table.primary_key
                ),
            )
            .await?;
            // Do not invent defaults for arbitrary missing business data. Only
            // the already-supported, additive upgrades are applied automatically.
            let legacy_columns: &[&str] = match table.name {
                "prompt_memories" => &[
                    "topic_id",
                    "revision_no",
                    "updated_at",
                    "remark",
                    "status",
                    "invalid_at",
                    "superseded_by",
                ],
                "prompt_runs" => &[
                    "prompt_memory_id",
                    "duration_seconds",
                    "memory_extracted_at",
                ],
                _ => &[],
            };
            for column in legacy_columns {
                let definition = table.column_definition(column)?;
                self.ensure_column_exists(
                    table.name,
                    column,
                    &format!("ALTER TABLE {} ADD COLUMN {definition}", table.name),
                )
                .await
                .with_context(|| format!("failed to ensure {}.{column}", table.name))?;
            }
            for (name, definition) in &table.indexes {
                self.ensure_index_exists(
                    table.name,
                    name,
                    &format!("ALTER TABLE {} ADD {definition}", table.name),
                )
                .await
                .with_context(|| format!("failed to ensure {}.{name}", table.name))?;
            }
        }
        self.drop_legacy_foreign_keys_and_align_charsets().await?;
        let memory = tables
            .iter()
            .find(|t| t.name == "prompt_memories")
            .context("missing memory schema")?;
        self.ensure_memory_field_capacity(memory).await?;
        Ok(())
    }

    async fn query<T: DeserializeOwned>(&self, sql: &str, args: Vec<Value>) -> Result<T> {
        Ok(rbatis::decode(self.db.query(sql, args).await?)?)
    }

    // Normal restarts only read the catalog. If DDL is needed, serialize it
    // across instances and re-read the catalog after waiting for the lock.
    // Keep the historical lock prefix so old and new binaries coordinate
    // schema changes against the same existing database during upgrades.
    async fn acquire_migration_lock(&mut self) -> Result<()> {
        let row: Count = self
            .query(
                "SELECT GET_LOCK(SHA2(CONCAT('shrimp-memory-rs/bootstrap/', DATABASE()), 256), -1) AS count",
                vec![],
            )
            .await
            .context("failed to acquire the schema bootstrap lock")?;
        ensure!(
            row.count == 1,
            "MySQL did not grant the schema bootstrap lock"
        );
        self.locked = true;
        Ok(())
    }

    pub(super) async fn existing_tables(&mut self) -> Result<HashSet<String>> {
        loop {
            let rows: Vec<TableName> = self
                .query(
                    "SELECT TABLE_NAME AS table_name FROM information_schema.TABLES
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE'
                   AND TABLE_NAME IN (?, ?, ?, ?, ?, ?, ?)",
                    BUSINESS_TABLES.map(Value::from).into(),
                )
                .await
                .context("failed to inspect business tables")?;
            let names = rows
                .into_iter()
                .map(|row| row.table_name)
                .collect::<HashSet<_>>();
            if self.locked || BUSINESS_TABLES.iter().all(|&name| names.contains(name)) {
                return Ok(names);
            }
            self.acquire_migration_lock().await?;
        }
    }

    async fn ensure_schema_item(
        &mut self,
        check: &str,
        args: Vec<Value>,
        alter: &str,
    ) -> Result<()> {
        loop {
            let row: Count = self.query(check, args.clone()).await?;
            if row.count > 0 {
                return Ok(());
            }
            if self.locked {
                self.db.exec(alter, vec![]).await?;
                return Ok(());
            }
            self.acquire_migration_lock().await?;
        }
    }

    pub(super) async fn ensure_primary_key_exists(
        &mut self,
        table: &str,
        alter: &str,
    ) -> Result<()> {
        self.ensure_schema_item(
            "SELECT COUNT(*) AS count FROM information_schema.TABLE_CONSTRAINTS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? AND CONSTRAINT_TYPE = 'PRIMARY KEY'",
            vec![table.into()], alter,
        ).await
    }

    pub(super) async fn ensure_column_exists(
        &mut self,
        table: &str,
        column: &str,
        alter: &str,
    ) -> Result<()> {
        self.ensure_schema_item(
            "SELECT COUNT(*) AS count FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? AND COLUMN_NAME = ?",
            vec![table.into(), column.into()], alter,
        ).await
    }

    pub(super) async fn ensure_index_exists(
        &mut self,
        table: &str,
        index: &str,
        alter: &str,
    ) -> Result<()> {
        self.ensure_schema_item(
            "SELECT COUNT(*) AS count FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? AND INDEX_NAME = ?",
            vec![table.into(), index.into()], alter,
        ).await
    }

    async fn tables_needing_conversion(&self) -> Result<HashSet<String>> {
        // A table default does not rule out an explicit collation on a column.
        // The LEFT JOIN retains even a table with no character columns.
        let rows: Vec<TableCollation> = self
            .query(
                "SELECT t.TABLE_NAME AS table_name, t.TABLE_COLLATION AS table_collation,
                    c.CHARACTER_SET_NAME AS column_charset, c.COLLATION_NAME AS column_collation
             FROM information_schema.TABLES t
             LEFT JOIN information_schema.COLUMNS c ON c.TABLE_SCHEMA = t.TABLE_SCHEMA
                 AND c.TABLE_NAME = t.TABLE_NAME AND c.CHARACTER_SET_NAME IS NOT NULL
             WHERE t.TABLE_SCHEMA = DATABASE() AND t.TABLE_TYPE = 'BASE TABLE'
                 AND t.TABLE_NAME IN (?, ?, ?, ?, ?, ?, ?)",
                BUSINESS_TABLES.map(Value::from).into(),
            )
            .await
            .context("failed to inspect table and column collations")?;
        let mut drift = HashSet::new();
        for row in rows {
            if row.table_collation != "utf8mb4_unicode_ci"
                || row.column_charset.as_deref().is_some_and(|charset| {
                    charset != "utf8mb4"
                        || row.column_collation.as_deref() != Some("utf8mb4_unicode_ci")
                })
            {
                drift.insert(row.table_name);
            }
        }
        Ok(drift)
    }

    async fn ensure_memory_field_capacity(&mut self, memory: &MysqlTable<'_>) -> Result<()> {
        // Only widen undersized columns; customized wider VARCHAR/TEXT columns
        // remain untouched. ensure_schema_item rechecks after acquiring the lock.
        for column in ["scope_key", "title"] {
            let capacity = memory.varchar_capacity(column)?;
            let definition = memory.column_definition(column)?;
            self.ensure_schema_item(
                "SELECT COUNT(*) AS count FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'prompt_memories' AND COLUMN_NAME = ? AND CHARACTER_MAXIMUM_LENGTH >= ?",
                vec![column.into(), (capacity as u64).into()],
                &format!("ALTER TABLE prompt_memories MODIFY COLUMN {definition}"),
            ).await.with_context(|| format!("failed to widen prompt_memories.{column}"))?;
        }
        Ok(())
    }

    pub(super) async fn drop_legacy_foreign_keys_and_align_charsets(&mut self) -> Result<()> {
        #[derive(Deserialize)]
        struct ForeignKey {
            constraint_name: String,
        }

        let (foreign_keys, drift) = loop {
            let foreign_keys: Vec<ForeignKey> = self.query(
                "SELECT CONSTRAINT_NAME AS constraint_name FROM information_schema.TABLE_CONSTRAINTS
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'prompt_runs' AND CONSTRAINT_TYPE = 'FOREIGN KEY'
                 ORDER BY CONSTRAINT_NAME",
                vec![],
            ).await.context("failed to inspect legacy foreign keys on prompt_runs")?;
            let drift = self.tables_needing_conversion().await?;
            if foreign_keys.is_empty() && drift.is_empty() {
                return Ok(());
            }
            if self.locked {
                break (foreign_keys, drift);
            }
            self.acquire_migration_lock().await?;
        };

        if !foreign_keys.is_empty() {
            // Imported constraints can have custom names. DDL identifiers must be quoted.
            let drops = foreign_keys
                .iter()
                .map(|fk| {
                    format!(
                        "DROP FOREIGN KEY `{}`",
                        fk.constraint_name.replace('`', "``")
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            self.db
                .exec(&format!("ALTER TABLE prompt_runs {drops}"), vec![])
                .await
                .context("failed to drop legacy foreign keys on prompt_runs")?;
        }
        // Only compile-time table names can become DDL identifiers.
        for table in BUSINESS_TABLES
            .into_iter()
            .filter(|&table| drift.contains(table))
        {
            let sql = format!(
                "ALTER TABLE {table} CONVERT TO CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci"
            );
            self.db
                .exec(&sql, vec![])
                .await
                .with_context(|| format!("failed to convert {table} to utf8mb4_unicode_ci"))?;
        }
        Ok(())
    }
}
