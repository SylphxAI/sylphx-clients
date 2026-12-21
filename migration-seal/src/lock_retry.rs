//! Bounded retry wrapper for pure-declarative transactional `data-migrate apply`
//! runs that hit PostgreSQL lock contention (`55P03` lock timeout / `40P01` deadlock),
//! plus fail-closed autonomous recovery for aborted `CREATE INDEX CONCURRENTLY`
//! intent rows in `_data_migrate._data_schema_migrations`.

use std::{
    io::{self, Write},
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

use crate::concurrent_recovery::{
    extract_incomplete_version, find_single_incomplete_native_version,
    recover_incomplete_concurrent_index, RecoveryAction,
};

/// Bounded retry policy matching production hot-table lock gaps (10–45s holds)
/// and sequential concurrent index builds within a 10-minute migration job deadline.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub max_budget: Duration,
    pub base_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 40,
            max_budget: Duration::from_secs(420),
            base_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(4),
        }
    }
}

/// Returns `true` only when stderr/stdout proves a clean PostgreSQL lock timeout
/// (`55P03`) or deadlock (`40P01`) and NOT a dirty/incomplete concurrent index.
#[must_use]
pub fn is_retryable_lock_error(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    if lower.contains("incomplete concurrent") || lower.contains("reconcile-concurrent-index") {
        return false;
    }
    lower.contains("55p03")
        || lower.contains("lock_not_available")
        || lower.contains("canceling statement due to lock timeout")
        || lower.contains("40p01")
        || lower.contains("deadlock detected")
}

/// Execute `data-migrate apply` with bounded backoff on retryable lock contention.
pub fn run_with_lock_retry(
    mut build_cmd: impl FnMut() -> Command,
    policy: RetryPolicy,
) -> Result<(), String> {
    let started = Instant::now();
    let max_attempts = policy.max_attempts.max(1);
    for attempt in 1..=max_attempts {
        let output = build_cmd()
            .output()
            .map_err(|e| format!("cannot run data-migrate apply: {e}"))?;
        let _ = io::stdout().write_all(&output.stdout);
        let _ = io::stderr().write_all(&output.stderr);
        if output.status.success() {
            return Ok(());
        }
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let retryable = is_retryable_lock_error(&combined);
        let elapsed = started.elapsed();
        if retryable && attempt < max_attempts && elapsed < policy.max_budget {
            let delay = backoff_delay(policy, attempt, elapsed);
            eprintln!(
                "platform-migrate: lock contention detected (attempt {attempt}/{max_attempts}); retrying in {}ms",
                delay.as_millis()
            );
            thread::sleep(delay);
            continue;
        }
        return Err(format_exit_error(output.status.code()));
    }
    Err("data-migrate apply exhausted lock retry budget".to_string())
}

/// Execute `data-migrate apply` with bounded lock-contention retries and
/// fail-closed autonomous recovery for aborted `CREATE INDEX CONCURRENTLY`
/// intent rows (`history for migration <ver> is incomplete` or `55P03`).
pub async fn run_with_lock_retry_and_recovery(
    raw_url: &str,
    dir: &Path,
    mut build_cmd: impl FnMut(&str) -> Command,
    policy: RetryPolicy,
) -> Result<(), String> {
    let started = Instant::now();
    let max_attempts = policy.max_attempts.max(1);
    for attempt in 1..=max_attempts {
        let output = build_cmd("apply")
            .output()
            .map_err(|e| format!("cannot run data-migrate apply: {e}"))?;
        let _ = io::stdout().write_all(&output.stdout);
        let _ = io::stderr().write_all(&output.stderr);
        if output.status.success() {
            return Ok(());
        }
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let elapsed = started.elapsed();
        let can_retry = attempt < max_attempts && elapsed < policy.max_budget;

        if let Some(version) = extract_incomplete_version(&combined) {
            if !can_retry {
                return Err(format_exit_error(output.status.code()));
            }
            let action = recover_incomplete_concurrent_index(raw_url, dir, version, || {
                build_cmd("reconcile-concurrent-index")
            })
            .await?;
            let delay = match action {
                RecoveryAction::BusyWait => backoff_delay(policy, attempt, elapsed),
                _ => Duration::from_millis(250).min(policy.max_budget.saturating_sub(elapsed)),
            };
            eprintln!(
                "platform-migrate: recovered incomplete concurrent index {version} ({action:?}, attempt {attempt}/{max_attempts}); retrying in {}ms",
                delay.as_millis()
            );
            tokio::time::sleep(delay).await;
            continue;
        }

        if is_retryable_lock_error(&combined) && can_retry {
            if let Some(version) = find_single_incomplete_native_version(raw_url).await? {
                let action = recover_incomplete_concurrent_index(raw_url, dir, version, || {
                    build_cmd("reconcile-concurrent-index")
                })
                .await?;
                eprintln!(
                    "platform-migrate: cleared aborted concurrent index {version} after lock timeout ({action:?}, attempt {attempt}/{max_attempts})"
                );
            }
            let delay = backoff_delay(policy, attempt, elapsed);
            eprintln!(
                "platform-migrate: lock contention detected (attempt {attempt}/{max_attempts}); retrying in {}ms",
                delay.as_millis()
            );
            tokio::time::sleep(delay).await;
            continue;
        }
        return Err(format_exit_error(output.status.code()));
    }
    Err("data-migrate apply exhausted lock retry budget".to_string())
}

fn backoff_delay(policy: RetryPolicy, attempt: u32, elapsed: Duration) -> Duration {
    let step = policy
        .base_backoff
        .saturating_mul(attempt)
        .min(policy.max_backoff);
    let remaining = policy.max_budget.saturating_sub(elapsed);
    step.min(remaining)
}

fn format_exit_error(code: Option<i32>) -> String {
    format!(
        "data-migrate apply failed ({})",
        code.map_or_else(|| "signal".to_string(), |c| c.to_string())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_55p03_and_40p01_and_refuses_dirty_or_syntax_errors() {
        assert!(is_retryable_lock_error(
            "ERROR: canceling statement due to lock timeout"
        ));
        assert!(is_retryable_lock_error("SQLSTATE 55P03 lock_not_available"));
        assert!(is_retryable_lock_error(
            "data-migrate: database rejected migration command (55P03)"
        ));
        assert!(is_retryable_lock_error("ERROR: 40P01: deadlock detected"));
        assert!(!is_retryable_lock_error("ERROR: syntax error at or near"));
        assert!(!is_retryable_lock_error(
            "incomplete concurrent index requires reconcile-concurrent-index (55P03)"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn retries_lock_timeout_until_success() {
        let mut calls = 0u32;
        let res = run_with_lock_retry(
            || {
                calls += 1;
                let mut c = Command::new("/bin/sh");
                if calls < 3 {
                    c.args([
                        "-c",
                        "echo \"ERROR: canceling statement due to lock timeout\" >&2; exit 1",
                    ]);
                } else {
                    c.args(["-c", "exit 0"]);
                }
                c
            },
            RetryPolicy {
                max_attempts: 5,
                max_budget: Duration::from_secs(5),
                base_backoff: Duration::from_millis(5),
                max_backoff: Duration::from_millis(10),
            },
        );
        assert!(res.is_ok(), "expected retry to succeed: {res:?}");
        assert_eq!(calls, 3);
    }

    #[cfg(unix)]
    #[test]
    fn fails_immediately_on_non_lock_error() {
        let mut calls = 0u32;
        let res = run_with_lock_retry(
            || {
                calls += 1;
                let mut c = Command::new("/bin/sh");
                c.args(["-c", "echo \"ERROR: relation missing\" >&2; exit 1"]);
                c
            },
            RetryPolicy {
                max_attempts: 5,
                max_budget: Duration::from_secs(5),
                base_backoff: Duration::from_millis(5),
                max_backoff: Duration::from_millis(10),
            },
        );
        assert!(res.is_err());
        assert_eq!(calls, 1);
    }
}
