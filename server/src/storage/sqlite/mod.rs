mod console;
mod governance;
mod jobs;
mod read;
mod rows;
mod write;

use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{
    functions::FunctionFlags, Connection, ErrorCode, OpenFlags, Params, Row, TransactionBehavior,
};
use tokio::sync::Mutex;

use crate::domain::{fallback_topic_key, verification_rank};

/// A single connection also keeps a private :memory: database alive across requests.
/// Queue asynchronously before dispatching work onto Tokio's blocking threads.
#[derive(Clone)]
pub(crate) struct SqliteStore {
    connection: Arc<Mutex<LocalConnection>>,
}

// Closing the last WAL connection can checkpoint the file. Keep that I/O off
// an async executor even when the last store handle is dropped on it.
struct LocalConnection(Option<Connection>);

impl Drop for LocalConnection {
    fn drop(&mut self) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let db = self.0.take();
            runtime.spawn_blocking(move || drop(db));
        }
    }
}

impl SqliteStore {
    pub(crate) async fn open(path: &str) -> Result<Self> {
        let path = path.to_owned();
        let connection = tokio::task::spawn_blocking(move || -> Result<_> {
            if let Some(parent) = Path::new(&path)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
            {
                std::fs::create_dir_all(parent).context("creating SQLite parent directory")?;
            }
            let flags = OpenFlags::default() - OpenFlags::SQLITE_OPEN_URI;
            let db = Connection::open_with_flags(&path, flags)
                .with_context(|| format!("opening SQLite database {path}"))?;
            db.busy_timeout(BUSY_TIMEOUT)?;
            enable_wal(&db, path == ":memory:")?;
            db.pragma_update(None, "synchronous", "NORMAL")?;
            let pure = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
            db.create_scalar_function("legacy_topic_key", 2, pure, |ctx| {
                Ok(fallback_topic_key(
                    ctx.get::<Option<String>>(0)?.as_deref(),
                    &ctx.get::<String>(1)?,
                ))
            })?;
            db.create_scalar_function("verification_rank", 1, pure, |ctx| {
                Ok(verification_rank(&ctx.get::<String>(0)?))
            })?;
            db.create_scalar_function("utc_now", 0, FunctionFlags::SQLITE_UTF8, |_| {
                Ok(timestamp(Utc::now()))
            })?;
            Ok(db)
        })
        .await??;
        Ok(Self {
            connection: Arc::new(Mutex::new(LocalConnection(Some(connection)))),
        })
    }

    async fn run<T, F>(&self, action: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let mut db = self.connection.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || action(db.0.as_mut().expect("open SQLite connection")))
            .await?
    }

    async fn write<T, F>(&self, action: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        self.run(move |db| {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = action(&tx)?;
            tx.commit()?;
            Ok(result)
        })
        .await
    }
}

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

fn enable_wal(db: &Connection, in_memory: bool) -> Result<()> {
    // Two processes opening a new file can both hold a read lock before the
    // journal mode change. SQLite bypasses its busy handler on that upgrade.
    let deadline = Instant::now() + BUSY_TIMEOUT;
    loop {
        match db.query_row("PRAGMA journal_mode = WAL", [], |r| r.get::<_, String>(0)) {
            Err(e)
                if matches!(
                    e.sqlite_error_code(),
                    Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
                ) && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20))
            }
            result => {
                let mode = result.context("setting SQLite journal mode")?;
                anyhow::ensure!(
                    mode == "wal" || (in_memory && mode == "memory"),
                    "could not enable SQLite WAL: {mode}"
                );
                return Ok(());
            }
        }
    }
}

fn timestamp(dt: DateTime<Utc>) -> String {
    dt.format("%Y-%m-%d %H:%M:%S%.6f").to_string()
}

fn limit(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn rows<T>(
    db: &Connection,
    sql: &str,
    args: impl Params,
    decode: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    let mut stmt = db.prepare_cached(sql)?;
    let result = stmt
        .query_map(args, decode)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(result)
}

#[cfg(test)]
mod tests;
