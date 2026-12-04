use anyhow::{anyhow, bail, Result};
use std::path::PathBuf;

use super::dotenv::DotenvConfig;

/// 时间线存储后端配置枚举。
#[derive(Clone, Debug)]
pub enum StorageConfig {
    /// 本机文件或独立内存数据库。
    Sqlite(SqliteConfig),
    /// 使用 MySQL 作为时间线存储。
    Mysql(MysqlConfig),
    /// 使用 PostgreSQL 作为时间线存储。
    Postgres(PostgresConfig),
}

/// MySQL 存储配置。
#[derive(Clone, Debug)]
pub struct MysqlConfig {
    /// MySQL 连接串。
    pub url: String,
}

/// PostgreSQL 存储配置。
#[derive(Clone, Debug)]
pub struct PostgresConfig {
    /// PostgreSQL 连接串。
    pub url: String,
}

#[derive(Clone, Debug)]
pub struct SqliteConfig {
    pub path: String,
}

impl StorageConfig {
    pub(super) fn from_dotenv(source: &DotenvConfig) -> Result<Self> {
        let home = ["HOME", "USERPROFILE"]
            .into_iter()
            .filter_map(std::env::var_os)
            .find(|path| !path.is_empty())
            .map(PathBuf::from);
        Self::resolve(|key| source.read_optional(key), home)
    }

    fn resolve(get: impl Fn(&str) -> Option<String>, home: Option<PathBuf>) -> Result<Self> {
        let value = |key| {
            get(key)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };
        let mysql = value("MYSQL_URL");
        let postgres = value("POSTGRES_URL");
        let default = if mysql.is_some() {
            "mysql"
        } else if postgres.is_some() {
            "postgres"
        } else {
            "sqlite"
        };
        match get("STORAGE_BACKEND")
            .as_deref()
            .unwrap_or(default)
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "mysql" => Ok(Self::Mysql(MysqlConfig {
                url: mysql.ok_or_else(|| anyhow!("MYSQL_URL is required for mysql"))?,
            })),
            "postgres" | "postgresql" => Ok(Self::Postgres(PostgresConfig {
                url: postgres.ok_or_else(|| anyhow!("POSTGRES_URL is required for postgres"))?,
            })),
            "sqlite" | "sqlite3" => {
                let configured = value("SQLITE_PATH").or_else(|| value("SQLITE_URL"));
                let path = match configured.as_deref() {
                    Some(raw) => {
                        let raw = raw
                            .strip_prefix("sqlite://")
                            .or_else(|| raw.strip_prefix("sqlite:"))
                            .unwrap_or(raw);
                        anyhow::ensure!(
                            !raw.is_empty(),
                            "SQLITE_PATH must contain a file path or :memory:"
                        );
                        if let Some(relative) = raw.strip_prefix("~/") {
                            home.ok_or_else(|| {
                                anyhow!("set HOME or USERPROFILE to expand SQLITE_PATH")
                            })?
                            .join(relative)
                        } else {
                            PathBuf::from(raw)
                        }
                    }
                    None => home
                        .map(|dir| dir.join(".shrimp-memory").join("memory.db"))
                        .unwrap_or_else(|| PathBuf::from("./data/shrimp-memory.db")),
                };
                Ok(Self::Sqlite(SqliteConfig {
                    path: path
                        .into_os_string()
                        .into_string()
                        .map_err(|_| anyhow!("SQLite path is not valid UTF-8"))?,
                }))
            }
            other => bail!("unsupported storage backend: {other}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(kv: &[(&str, &str)], home: Option<&str>) -> Result<StorageConfig> {
        StorageConfig::resolve(
            |key| {
                kv.iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.to_string())
            },
            home.map(Into::into),
        )
    }

    #[test]
    fn backend_selection_preserves_existing_deployments() {
        let urls = [
            ("MYSQL_URL", "legacy-mysql"),
            ("POSTGRES_URL", "legacy-postgres"),
        ];
        assert!(
            matches!(config(&urls,None).unwrap(), StorageConfig::Mysql(c) if c.url=="legacy-mysql")
        );
        assert!(
            matches!(config(&urls[1..],None).unwrap(), StorageConfig::Postgres(c) if c.url=="legacy-postgres")
        );
        assert!(matches!(
            config(&[urls[0], ("STORAGE_BACKEND", " Sqlite3 ")], None).unwrap(),
            StorageConfig::Sqlite(_)
        ));
        assert!(matches!(
            config(&[urls[0], urls[1], ("STORAGE_BACKEND", "postgresql")], None).unwrap(),
            StorageConfig::Postgres(_)
        ));
        for backend in ["unknown", "mysql", "postgres", ""] {
            assert!(config(&[("STORAGE_BACKEND", backend)], None).is_err());
        }
    }

    #[test]
    fn paths_accept_file_urls_memory_home_and_relative_paths() {
        for (kv, home, expected) in [
            (
                vec![],
                Some("/home/demo"),
                "/home/demo/.shrimp-memory/memory.db",
            ),
            (vec![("MYSQL_URL", " ")], None, "./data/shrimp-memory.db"),
            (
                vec![("SQLITE_URL", "sqlite:///tmp/a.db")],
                None,
                "/tmp/a.db",
            ),
            (
                vec![("SQLITE_PATH", "sqlite:~/catalog.db")],
                Some("/home/demo"),
                "/home/demo/catalog.db",
            ),
            (
                vec![
                    ("SQLITE_PATH", "db/local.db"),
                    ("SQLITE_URL", "sqlite::memory:"),
                ],
                None,
                "db/local.db",
            ),
            (
                vec![("SQLITE_PATH", " "), ("SQLITE_URL", "sqlite://:memory:")],
                None,
                ":memory:",
            ),
            (vec![("SQLITE_PATH", "sqlite::memory:")], None, ":memory:"),
        ] {
            let StorageConfig::Sqlite(c) = config(&kv, home).unwrap() else {
                panic!("expected SQLite backend")
            };
            assert_eq!(PathBuf::from(c.path), PathBuf::from(expected));
        }
        assert!(config(&[("SQLITE_PATH", "sqlite://")], None).is_err());
    }
}
