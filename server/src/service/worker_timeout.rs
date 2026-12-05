use std::{future::Future, time::Duration};

use anyhow::{Context, Result};
use tracing::error;

pub(super) const DB_OPERATION_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const PROJECT_SCAN_TIMEOUT: Duration = Duration::from_secs(60);
pub(super) const EXTRACT_CLAIM_TIMEOUT: Duration = Duration::from_secs(180);

// Allow multi-step LLM reasoning and retries, including time in the shared gate.
pub(super) fn llm_job_timeout(llm_timeout: Duration) -> Duration {
    llm_timeout.saturating_mul(5).max(Duration::from_secs(600))
}

/// Drop the stalled future on expiry. Do not spawn it: cancellation must release
/// its DB/LLM resources before the worker can start another cycle.
pub(super) async fn with_worker_timeout<T>(
    deadline: Duration,
    context: &str,
    operation: impl Future<Output = Result<T>>,
) -> Result<T> {
    match tokio::time::timeout(deadline, operation).await {
        Ok(result) => result.with_context(|| context.to_owned()),
        Err(error) => {
            error!(
                operation = context,
                timeout_seconds = deadline.as_secs(),
                %error,
                "background worker operation timed out"
            );
            Err(error).with_context(|| format!("{context} timed out after {deadline:?}"))
        }
    }
}
