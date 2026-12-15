use std::time::Duration;

use anyhow::{bail, Result};
use salvo::{handler, http::StatusCode, Response};
use tokio::{sync::watch, time::Instant};
use tracing::{info, warn};

use crate::storage::{TimelineReadQuery, TimelineReadResult, TimelineReadStore, DB_PROBE_TIMEOUT};

const INTERVAL: Duration = Duration::from_secs(30);
const FAILURE_LIMIT: u32 = 6;

// Only the periodic monitor can advance the failure counter. HTTP callers read
// its latest sample without acquiring a connection or triggering a restart.
pub(super) struct DatabaseHealth(pub watch::Receiver<Option<Instant>>);

#[handler]
impl DatabaseHealth {
    async fn handle(&self, res: &mut Response) {
        let healthy = self
            .0
            .borrow()
            .is_some_and(|at| at.elapsed() < INTERVAL * 2);
        res.status_code(if healthy {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        });
        res.render(if healthy { "ok" } else { "unavailable" });
    }
}

pub(super) async fn monitor(
    reader: &dyn TimelineReadStore,
    samples: watch::Sender<Option<Instant>>,
    restart: bool,
) -> Result<()> {
    let mut failures = 0u32;
    info!(restart, "database watchdog started");
    loop {
        let next = Instant::now() + INTERVAL;
        // Allow the MySQL probe to report pool diagnostics at its own deadline.
        let result = tokio::time::timeout(
            DB_PROBE_TIMEOUT + Duration::from_secs(1),
            reader.query(TimelineReadQuery::DatabaseProbe),
        )
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result);
        match result {
            Ok(TimelineReadResult::DatabaseReady) => {
                samples.send_replace(Some(Instant::now()));
                if failures > 0 {
                    info!(failures, "database probe recovered");
                    failures = 0;
                }
            }
            Ok(_) => bail!("unexpected database probe result"),
            Err(error) => {
                samples.send_replace(None);
                failures = failures.saturating_add(1);
                warn!(failures, error = %format_args!("{error:#}"), "database probe failed");
                if restart && failures >= FAILURE_LIMIT {
                    bail!(
                        "database probe failed {failures} consecutive times, exiting for restart"
                    );
                }
            }
        }
        tokio::time::sleep_until(next).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct IntermittentStore(AtomicU32);

    #[async_trait::async_trait]
    impl TimelineReadStore for IntermittentStore {
        async fn query(&self, query: TimelineReadQuery) -> Result<TimelineReadResult> {
            assert!(matches!(query, TimelineReadQuery::DatabaseProbe));
            match self.0.fetch_add(1, Ordering::Relaxed) + 1 {
                1 => std::future::pending().await,
                6 => Ok(TimelineReadResult::DatabaseReady),
                _ => bail!("connection unavailable"),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_recovery_resets_the_streak_even_after_a_hung_probe() {
        let reader = IntermittentStore(AtomicU32::new(0));
        let (tx, mut rx) = watch::channel(None);
        let mut task = Box::pin(monitor(&reader, tx, true));
        let start = Instant::now();
        for attempt in 1..=11 {
            tokio::select! {
                result = &mut task => panic!("premature shutdown: {result:?}"),
                result = rx.changed() => result.unwrap(),
            }
            assert_eq!(rx.borrow_and_update().is_some(), attempt == 6);
        }
        let error = task.await.unwrap_err();
        assert!(error.to_string().contains("6 consecutive"));
        assert_eq!(start.elapsed(), Duration::from_secs(330));
    }

    #[tokio::test(start_paused = true)]
    async fn observe_mode_keeps_serving_during_a_persistent_outage() {
        let reader = IntermittentStore(AtomicU32::new(6));
        let (tx, rx) = watch::channel(None);
        let result =
            tokio::time::timeout(Duration::from_secs(240), monitor(&reader, tx, false)).await;
        assert!(result.is_err());
        assert!(reader.0.load(Ordering::Relaxed) > 12);
        assert!(rx.borrow().is_none());
    }
}
