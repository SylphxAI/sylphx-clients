//! Fail-closed autonomous recovery for aborted `CREATE INDEX CONCURRENTLY`
//! migration attempts in `_data_migrate._data_schema_migrations`.
//!
//! When `data-migrate` executes a standalone `CREATE INDEX CONCURRENTLY`, it
//! commits an incomplete intent row (`completed = false`) before running the
//! statement. If PostgreSQL rejects the statement under lock contention
//! (`55P03`) or a brief interruption, `data-migrate apply` refuses subsequent
//! runs until the incomplete row is either reconciled (when the index is proven
//! valid) or cleaned up (when the index is proven absent or `NOT indisvalid`
//! with zero active builders).

use std::{path::Path, process::Command};

use sqlx::{Executor, PgConnection, Row};

use crate::{postgres::qualified, SourceTree};

const LEDGER: &str = "_data_migrate._data_schema_migrations";
const CLAIM: &str = "_data_migrate.writer_claim";

/// Target object proven from a single-statement `CREATE INDEX CONCURRENTLY` file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConcurrentCreateTarget {
    pub schema: String,
    pub table: String,
    pub index: String,
}

/// Outcome of inspecting and recovering one incomplete concurrent-index attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryAction {
    /// No incomplete native row remains for this version.
    AlreadyClean,
    /// A competing writer claim or active `CREATE INDEX` backend is still running.
    BusyWait,
    /// The index is valid, ready, and live; `data-migrate reconcile-concurrent-index` sealed it.
    ReconciledValid,
    /// An invalid shell index was dropped concurrently and its incomplete intent row was cleared.
    ClearedInvalidAndIntent,
    /// No catalog index existed (e.g. `55P03` before build); the incomplete intent row was cleared.
    ClearedAbsentIntent,
}

/// Extract `<ver>` from `data-migrate: history for migration <ver> is incomplete`.
#[must_use]
pub fn extract_incomplete_version(output: &str) -> Option<i64> {
    const PREFIX: &str = "history for migration ";
    const SUFFIX: &str = " is incomplete";
    let lower = output.to_ascii_lowercase();
    for line in lower.lines() {
        let Some(pos) = line.find(PREFIX) else {
            continue;
        };
        let rest = &line[pos + PREFIX.len()..];
        let Some(end) = rest.find(SUFFIX) else {
            continue;
        };
        let digits = rest[..end].trim();
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(ver) = digits.parse::<i64>() {
                if ver > 0 {
                    return Some(ver);
                }
            }
        }
    }
    None
}

fn valid_pg_ident(ident: &str) -> bool {
    let bytes = ident.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn unquote_ident(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed);
    valid_pg_ident(inner).then_some(inner)
}

/// Strictly parse a single-statement `CREATE [UNIQUE] INDEX CONCURRENTLY` file.
/// Refuses any multi-statement migration or non-index DDL.
pub fn parse_single_concurrent_create(sql: &str) -> Result<ConcurrentCreateTarget, String> {
    if let Ok(Some(decl)) = qualified::Declaration::parse(sql) {
        if !valid_pg_ident(&decl.schema)
            || !valid_pg_ident(&decl.table)
            || !valid_pg_ident(&decl.index)
            || decl.schema.starts_with("pg_")
            || decl.schema == "information_schema"
        {
            return Err("qualified concurrent index identifiers are unsafe".into());
        }
        return Ok(ConcurrentCreateTarget {
            schema: decl.schema,
            table: decl.table,
            index: decl.index,
        });
    }
    if sql.contains("/*") {
        return Err("concurrent index recovery refuses block comments".into());
    }
    let body: String = sql
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("--"))
        .collect::<Vec<_>>()
        .join(" ");
    let stmt = body.strip_suffix(';').unwrap_or(&body).trim();
    if stmt.is_empty() || stmt.contains(';') {
        return Err("migration is not a single statement".into());
    }
    let tokens: Vec<&str> = stmt.split_whitespace().collect();
    let mut i = 0;
    let eq = |idx: usize, kw: &str| tokens.get(idx).is_some_and(|t| t.eq_ignore_ascii_case(kw));
    if !eq(i, "CREATE") {
        return Err("migration is not a CREATE INDEX CONCURRENTLY statement".into());
    }
    i += 1;
    if eq(i, "UNIQUE") {
        i += 1;
    }
    if !eq(i, "INDEX") || !eq(i + 1, "CONCURRENTLY") {
        return Err("migration is not a CREATE INDEX CONCURRENTLY statement".into());
    }
    i += 2;
    if eq(i, "IF") && eq(i + 1, "NOT") && eq(i + 2, "EXISTS") {
        i += 3;
    }
    let raw_index = tokens
        .get(i)
        .ok_or("missing index name in CREATE INDEX CONCURRENTLY")?;
    let index = unquote_ident(raw_index)
        .ok_or("unsafe index identifier in CREATE INDEX CONCURRENTLY")?
        .to_string();
    i += 1;
    if !eq(i, "ON") {
        return Err("missing ON clause in CREATE INDEX CONCURRENTLY".into());
    }
    i += 1;
    if eq(i, "ONLY") {
        i += 1;
    }
    let raw_rel = tokens
        .get(i)
        .ok_or("missing table name in CREATE INDEX CONCURRENTLY")?;
    let raw_rel = raw_rel.split('(').next().unwrap_or(raw_rel);
    let (schema, table) = match raw_rel.split_once('.') {
        Some((s, t)) => (
            unquote_ident(s).ok_or("unsafe schema identifier")?,
            unquote_ident(t).ok_or("unsafe table identifier")?,
        ),
        None => (
            "public",
            unquote_ident(raw_rel).ok_or("unsafe table identifier")?,
        ),
    };
    if schema.starts_with("pg_") || schema == "information_schema" {
        return Err("system schema refused for concurrent index recovery".into());
    }
    Ok(ConcurrentCreateTarget {
        schema: schema.to_string(),
        table: table.to_string(),
        index,
    })
}

/// Return the sole incomplete native version in `_data_migrate._data_schema_migrations`, if any.
pub async fn find_single_incomplete_native_version(raw_url: &str) -> Result<Option<i64>, String> {
    let mut db = crate::connect(raw_url).await?;
    let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(LEDGER)
        .fetch_one(&mut db)
        .await
        .map_err(|e| format!("cannot inspect {LEDGER}: {e}"))?;
    if !exists {
        return Ok(None);
    }
    let versions: Vec<i64> = sqlx::query_scalar(&format!(
        "SELECT version FROM {LEDGER} WHERE origin = 'native' AND completed = false ORDER BY version ASC LIMIT 2"
    ))
    .fetch_all(&mut db)
    .await
    .map_err(|e| format!("cannot query incomplete revisions in {LEDGER}: {e}"))?;
    match versions.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(*one)),
        _ => Err(
            "multiple incomplete native migration revisions exist; refusing auto-recovery".into(),
        ),
    }
}

async fn has_active_builder_or_claim(
    db: &mut PgConnection,
    target: &ConcurrentCreateTarget,
) -> Result<bool, String> {
    let claim_exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(CLAIM)
        .fetch_one(&mut *db)
        .await
        .map_err(|e| format!("cannot inspect {CLAIM}: {e}"))?;
    if claim_exists {
        let claimed: bool = sqlx::query_scalar(&format!("SELECT EXISTS(SELECT 1 FROM {CLAIM})"))
            .fetch_one(&mut *db)
            .await
            .map_err(|e| format!("cannot check {CLAIM}: {e}"))?;
        if claimed {
            return Ok(true);
        }
    }
    let progress_active: bool = sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1
              FROM pg_catalog.pg_stat_progress_create_index p
              JOIN pg_catalog.pg_class t ON t.oid = p.relid
              JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace
             WHERE n.nspname = $1 AND t.relname = $2
        )",
    )
    .bind(&target.schema)
    .bind(&target.table)
    .fetch_one(&mut *db)
    .await
    .map_err(|e| format!("cannot query pg_stat_progress_create_index: {e}"))?;
    if progress_active {
        return Ok(true);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1
              FROM pg_catalog.pg_stat_activity
             WHERE pid <> pg_catalog.pg_backend_pid()
               AND state IS DISTINCT FROM 'idle'
               AND query ILIKE '%CREATE%INDEX%'
               AND query ILIKE '%' || $1 || '%'
        )",
    )
    .bind(&target.index)
    .fetch_one(&mut *db)
    .await
    .map_err(|e| format!("cannot query pg_stat_activity: {e}"))
}

async fn clear_incomplete_intent(db: &mut PgConnection, version: i64) -> Result<(), String> {
    let res = sqlx::query(&format!(
        "DELETE FROM {LEDGER} WHERE version = $1 AND origin = 'native' AND completed = false"
    ))
    .bind(version)
    .execute(db)
    .await
    .map_err(|e| format!("cannot clear incomplete migration intent {version}: {e}"))?;
    if res.rows_affected() != 1 {
        return Err(format!(
            "expected 1 incomplete native row for {version}, deleted {}",
            res.rows_affected()
        ));
    }
    Ok(())
}

/// Inspect and safely recover one incomplete `CREATE INDEX CONCURRENTLY` revision.
pub async fn recover_incomplete_concurrent_index(
    raw_url: &str,
    dir: &Path,
    version: i64,
    build_reconcile_cmd: impl FnOnce() -> Command,
) -> Result<RecoveryAction, String> {
    let tree = SourceTree::load(dir, None)?;
    let migration = tree.files.get(&version).ok_or_else(|| {
        format!(
            "incomplete version {version} not found in {}",
            dir.display()
        )
    })?;
    let target = parse_single_concurrent_create(&migration.sql).map_err(|reason| {
        format!(
            "refusing auto-recovery for incomplete migration {version} ({}): {reason}",
            migration.file
        )
    })?;

    let mut db = crate::connect(raw_url).await?;
    let ledger_row = sqlx::query(&format!(
        "SELECT completed, concurrent_index_table_oid FROM {LEDGER} WHERE version = $1 AND origin = 'native'"
    ))
    .bind(version)
    .fetch_optional(&mut db)
    .await
    .map_err(|e| format!("cannot read incomplete row {version} from {LEDGER}: {e}"))?;
    let Some(ledger_row) = ledger_row else {
        return Ok(RecoveryAction::AlreadyClean);
    };
    if ledger_row.try_get::<bool, _>("completed").unwrap_or(true) {
        return Ok(RecoveryAction::AlreadyClean);
    }
    let expected_table_oid: Option<i64> = ledger_row
        .try_get("concurrent_index_table_oid")
        .unwrap_or(None);

    if has_active_builder_or_claim(&mut db, &target).await? {
        return Ok(RecoveryAction::BusyWait);
    }

    let idx_row = sqlx::query(
        "SELECT i.indisvalid, i.indisready, i.indislive,
                t.oid::bigint AS table_oid, ns.nspname AS table_schema, t.relname AS table_name,
                EXISTS(SELECT 1 FROM pg_catalog.pg_constraint c WHERE c.conindid = idx.oid) AS constrained
           FROM pg_catalog.pg_class idx
           JOIN pg_catalog.pg_namespace ins ON ins.oid = idx.relnamespace
           LEFT JOIN pg_catalog.pg_index i ON i.indexrelid = idx.oid
           LEFT JOIN pg_catalog.pg_class t ON t.oid = i.indrelid
           LEFT JOIN pg_catalog.pg_namespace ns ON ns.oid = t.relnamespace
          WHERE ins.nspname = $1 AND idx.relname = $2 AND idx.relkind = 'i'",
    )
    .bind(&target.schema)
    .bind(&target.index)
    .fetch_optional(&mut db)
    .await
    .map_err(|e| format!("cannot inspect pg_index for {}.{}: {e}", target.schema, target.index))?;

    match idx_row {
        None => {
            clear_incomplete_intent(&mut db, version).await?;
            Ok(RecoveryAction::ClearedAbsentIntent)
        }
        Some(row) => {
            let valid: bool = row.try_get("indisvalid").unwrap_or(false);
            let ready: bool = row.try_get("indisready").unwrap_or(false);
            let live: bool = row.try_get("indislive").unwrap_or(false);
            let table_oid: i64 = row.try_get("table_oid").unwrap_or(0);
            let table_schema: String = row.try_get("table_schema").unwrap_or_default();
            let table_name: String = row.try_get("table_name").unwrap_or_default();
            let constrained: bool = row.try_get("constrained").unwrap_or(true);

            if table_schema != target.schema
                || table_name != target.table
                || expected_table_oid.is_some_and(|oid| oid != table_oid)
            {
                return Err(format!(
                    "index {}.{} belongs to unexpected table {table_schema}.{table_name} (oid {table_oid}); refusing auto-recovery",
                    target.schema, target.index
                ));
            }
            if valid && ready && live {
                drop(db);
                let out = build_reconcile_cmd().output().map_err(|e| {
                    format!("cannot run data-migrate reconcile-concurrent-index: {e}")
                })?;
                if out.status.success() {
                    return Ok(RecoveryAction::ReconciledValid);
                }
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Err(format!(
                    "data-migrate reconcile-concurrent-index failed for {version}: {}",
                    stderr.trim()
                ));
            }
            if valid || constrained {
                return Err(format!(
                    "index {}.{} is valid or constraint-backed (valid={valid}, ready={ready}, live={live}, constrained={constrained}); refusing drop",
                    target.schema, target.index
                ));
            }
            // Invalid leftover shell index: drop concurrently outside any transaction, then prove absent.
            db.execute("SET lock_timeout = '5s'")
                .await
                .map_err(|e| format!("cannot set lock_timeout for concurrent drop: {e}"))?;
            let drop_sql = format!(
                "DROP INDEX CONCURRENTLY IF EXISTS \"{}\".\"{}\"",
                target.schema, target.index
            );
            if let Err(err) = db.execute(drop_sql.as_str()).await {
                let msg = err.to_string();
                if crate::lock_retry::is_retryable_lock_error(&msg) {
                    return Ok(RecoveryAction::BusyWait);
                }
                return Err(format!(
                    "failed to drop invalid concurrent index {}.{}: {msg}",
                    target.schema, target.index
                ));
            }
            let still_exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                    SELECT 1 FROM pg_catalog.pg_class c
                    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                   WHERE n.nspname = $1 AND c.relname = $2
                )",
            )
            .bind(&target.schema)
            .bind(&target.index)
            .fetch_one(&mut db)
            .await
            .map_err(|e| {
                format!(
                    "cannot verify index drop for {}.{}: {e}",
                    target.schema, target.index
                )
            })?;
            if still_exists {
                return Err(format!(
                    "index {}.{} still present after DROP INDEX CONCURRENTLY; refusing ledger delete",
                    target.schema, target.index
                ));
            }
            clear_incomplete_intent(&mut db, version).await?;
            Ok(RecoveryAction::ClearedInvalidAndIntent)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_incomplete_migration_version_strictly() {
        assert_eq!(
            extract_incomplete_version(
                "data-migrate: history for migration 20270204123003 is incomplete\nplatform-migrate: data-migrate apply failed (1)"
            ),
            Some(20270204123003)
        );
        assert_eq!(
            extract_incomplete_version("data-migrate: history for migration abc is incomplete"),
            None
        );
        assert_eq!(
            extract_incomplete_version("data-migrate: database rejected migration command (55P03)"),
            None
        );
    }

    #[test]
    fn parses_qualified_and_plain_concurrent_create_and_refuses_other_sql() {
        let qualified = "-- atlas:txmode none\n\n-- migration:concurrent-index-v1 {\"schema\":\"public\",\"table\":\"github_webhook_event_payloads\",\"index\":\"github_webhook_event_payloads_head_sha_created_idx\",\"columns\":[\"head_sha\",\"created_at\",\"event_id\"],\"lock_timeout_ms\":3000,\"statement_timeout_ms\":180000}\nCREATE INDEX CONCURRENTLY \"github_webhook_event_payloads_head_sha_created_idx\" ON \"public\".\"github_webhook_event_payloads\" USING btree (\"head_sha\", \"created_at\", \"event_id\");\n";
        assert_eq!(
            parse_single_concurrent_create(qualified).unwrap(),
            ConcurrentCreateTarget {
                schema: "public".into(),
                table: "github_webhook_event_payloads".into(),
                index: "github_webhook_event_payloads_head_sha_created_idx".into(),
            }
        );
        let plain = "-- atlas:txmode none\nCREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS idx_foo ON access.api_key (org_id);\n";
        assert_eq!(
            parse_single_concurrent_create(plain).unwrap(),
            ConcurrentCreateTarget {
                schema: "access".into(),
                table: "api_key".into(),
                index: "idx_foo".into(),
            }
        );
        assert!(
            parse_single_concurrent_create("ALTER TABLE public.foo ADD COLUMN x text;").is_err()
        );
        assert!(
            parse_single_concurrent_create("CREATE INDEX idx_non_conc ON public.foo (id);")
                .is_err()
        );
        assert!(parse_single_concurrent_create(
            "CREATE INDEX CONCURRENTLY idx_a ON public.foo (id); DELETE FROM public.foo;"
        )
        .is_err());
    }
}
