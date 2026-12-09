//! Canonical DDL embedded in the binary. MySQL manual setup and startup use the
//! same file; SQLite keeps its dialect-specific SQL with the same business shape.
use anyhow::{bail, ensure, Context, Result};

pub(crate) const MYSQL: &str = include_str!("../../../docs/schema.mysql.sql");
pub(crate) const SQLITE: &str = include_str!("sqlite/schema.sql");

pub(crate) struct MysqlTable<'a> {
    pub name: &'a str,
    pub create_sql: String,
    pub columns: Vec<(&'a str, &'a str)>,
    pub indexes: Vec<(&'a str, &'a str)>,
    pub primary_key: &'a str,
}

impl MysqlTable<'_> {
    /// Existing tables may still have a legacy default collation. New text
    /// columns must already use the canonical encoding before table conversion.
    pub fn column_definition(&self, name: &str) -> Result<String> {
        let definition = self
            .columns
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, sql)| *sql)
            .with_context(|| format!("missing {}.{name} in canonical schema", self.name))?;
        let column = name;
        let rest = definition
            .strip_prefix(column)
            .context("missing column name")?
            .trim_start();
        let kind = rest
            .split_whitespace()
            .next()
            .context("missing column type")?;
        let tail = rest[kind.len()..].trim_start();
        if kind.starts_with("VARCHAR(") || matches!(kind, "TEXT" | "MEDIUMTEXT" | "LONGTEXT") {
            Ok(format!(
                "{column} {kind} CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci {tail}"
            ))
        } else {
            Ok(definition.to_owned())
        }
    }

    pub fn varchar_capacity(&self, name: &str) -> Result<usize> {
        self.columns
            .iter()
            .find(|(key, _)| *key == name)
            .and_then(|(_, sql)| sql.split_whitespace().nth(1))
            .and_then(|kind| kind.strip_prefix("VARCHAR(")?.strip_suffix(')'))
            .context("expected a canonical VARCHAR column")?
            .parse()
            .context("invalid VARCHAR capacity")
    }
}

pub(crate) fn mysql_tables() -> Result<Vec<MysqlTable<'static>>> {
    parse_mysql(MYSQL)
}

/// This is deliberately a reader for our checked-in DDL format, not a general
/// SQL parser. One table/column/index definition per line; reject unknown forms
/// before startup executes any DDL. Quoted commas/semicolons are not split.
fn parse_mysql(sql: &str) -> Result<Vec<MysqlTable<'_>>> {
    let mut tables = Vec::new();
    let mut current: Option<MysqlTable<'_>> = None;
    for line in sql
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with("--"))
    {
        if let Some(header) = line.strip_prefix("CREATE TABLE IF NOT EXISTS ") {
            ensure!(current.is_none(), "nested CREATE TABLE in canonical schema");
            let name = header
                .strip_suffix(" (")
                .context("unsupported table header")?;
            ensure!(
                identifier(name) && !tables.iter().any(|t: &MysqlTable<'_>| t.name == name),
                "invalid or duplicate table name"
            );
            current = Some(MysqlTable {
                name,
                create_sql: line.to_owned(),
                columns: Vec::new(),
                indexes: Vec::new(),
                primary_key: "",
            });
            continue;
        }
        let table = current
            .as_mut()
            .context("SQL outside a canonical CREATE TABLE")?;
        table.create_sql.push('\n');
        table.create_sql.push_str(line);
        if line.starts_with(") ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci ")
            && line.ends_with(';')
        {
            ensure!(
                !table.columns.is_empty() && !table.primary_key.is_empty(),
                "table has no columns or primary key"
            );
            tables.push(current.take().unwrap());
            continue;
        }
        let definition = line.strip_suffix(',').unwrap_or(line);
        if let Some(index) = definition
            .strip_prefix("UNIQUE KEY ")
            .or_else(|| definition.strip_prefix("KEY "))
        {
            let (name, columns) = index.split_once(' ').context("invalid index definition")?;
            ensure!(
                identifier(name) && columns.starts_with('(') && columns.ends_with(')'),
                "unsupported index definition"
            );
            ensure!(
                !table.indexes.iter().any(|(key, _)| *key == name),
                "duplicate index"
            );
            table.indexes.push((name, definition));
        } else {
            let (name, tail) = definition
                .split_once(' ')
                .context("invalid column definition")?;
            ensure!(
                identifier(name) && !table.columns.iter().any(|(key, _)| *key == name),
                "invalid or duplicate column"
            );
            let kind = tail.split_whitespace().next().unwrap_or("");
            ensure!(
                kind.starts_with("VARCHAR(")
                    || kind.starts_with("DATETIME(")
                    || kind.starts_with("DECIMAL(")
                    || matches!(kind, "INT" | "TEXT" | "MEDIUMTEXT" | "LONGTEXT" | "JSON"),
                "unsupported canonical column type"
            );
            if tail
                .split(" COMMENT ")
                .next()
                .unwrap_or("")
                .contains("PRIMARY KEY")
            {
                ensure!(table.primary_key.is_empty(), "multiple inline primary keys");
                table.primary_key = name;
            }
            table.columns.push((name, definition));
        }
    }
    if current.is_some() || tables.is_empty() {
        bail!("incomplete canonical MySQL schema");
    }
    Ok(tables)
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_schema_preserves_exact_ddl_types_indexes_and_field_limits() {
        let tables = mysql_tables().unwrap();
        assert_eq!(tables.len(), 7);
        assert_eq!(tables.iter().map(|t| t.columns.len()).sum::<usize>(), 93);
        let memory = tables.iter().find(|t| t.name == "prompt_memories").unwrap();
        assert_eq!(
            memory.varchar_capacity("title").unwrap(),
            crate::domain::PROMPT_MEMORY_TITLE_MAX_CHARS
        );
        assert_eq!(
            memory.varchar_capacity("scope_key").unwrap(),
            crate::domain::PROMPT_MEMORY_SCOPE_KEY_MAX_CHARS
        );
        for table in &tables {
            let normalized = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(normalized(MYSQL).contains(&normalized(&table.create_sql)));
            for (_, definition) in &table.indexes {
                assert!(table.create_sql.contains(definition));
            }
        }
        assert!(memory
            .column_definition("topic_id")
            .unwrap()
            .contains("CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci"));
        assert_eq!(
            memory.column_definition("revision_no").unwrap(),
            "revision_no INT UNSIGNED NOT NULL DEFAULT 1 COMMENT '原地更新乐观锁序号'"
        );
    }

    #[test]
    fn schema_reader_keeps_quoted_punctuation_and_rejects_unrecognized_or_partial_sql() {
        let sql = MYSQL.replace("提示词内容", "提示词内容; quoted, value");
        assert!(parse_mysql(&sql).unwrap()[1]
            .create_sql
            .contains("quoted, value"));
        for bad in [
            "",
            "USE wrong_database;",
            "CREATE TABLE IF NOT EXISTS t (\nid TEXT PRIMARY KEY,",
            "DROP TABLE prompt_runs;",
        ] {
            assert!(parse_mysql(bad).is_err(), "accepted {bad}");
        }
    }
}
