//! Pure-Rust in-house PostgreSQL platform & legacy-ledger migration runner.
//!
//! Replaces external Ariga Atlas binaries for the root platform migrator
//! (`apps/sylphx-platform/migrator/`) and disposable CI fixtures without any
//! `atlas.hcl` or `atlas.sum` files.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    time::{Duration, Instant},
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use sha2::{Digest, Sha256};
use sqlx::{
    postgres::{PgConnectOptions, PgConnection},
    Connection, Executor,
};

use crate::{sql, valid_id, Result};

const ATLAS_DEFAULT_LOCK: i64 = 2_686_470_616;
const OPERATOR_VERSION: &str = "sylphx-migrate";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxMode {
    Auto,
    File,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecOrder {
    NonLinear,
    Linear,
}

#[derive(Debug, Clone)]
pub struct PlatformFile {
    pub version: String,
    pub id: i64,
    pub description: String,
    pub filename: String,
    pub sql: String,
    pub sha256: String,
}

#[derive(Debug, Clone)]
pub struct ApplyOptions {
    pub revisions_schema: String,
    pub tx_mode: TxMode,
    pub exec_order: ExecOrder,
    pub lock_timeout: Duration,
    pub count: Option<usize>,
    pub before: Option<i64>,
    pub through: Option<i64>,
    pub dry_run: bool,
}

impl Default for ApplyOptions {
    fn default() -> Self {
        Self {
            revisions_schema: "public".into(),
            tx_mode: TxMode::Auto,
            exec_order: ExecOrder::NonLinear,
            lock_timeout: Duration::from_secs(30),
            count: None,
            before: None,
            through: None,
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone)]
struct RecordedRevision {
    version: String,
    applied: i64,
    total: i64,
    error: Option<String>,
}

impl RecordedRevision {
    fn is_complete(&self) -> bool {
        self.applied == self.total
            && self
                .error
                .as_deref()
                .is_none_or(|err| err.trim().is_empty())
    }
}

fn validate_schema_ident(schema: &str) -> Result<&str> {
    let valid = !schema.is_empty()
        && schema.len() <= 63
        && schema
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
        && schema
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if !valid {
        return Err(format!("invalid revisions schema identifier: {schema:?}"));
    }
    Ok(schema)
}

pub fn parse_duration(raw: &str) -> Result<Duration> {
    let trimmed = raw.trim();
    if let Some(ms) = trimmed.strip_suffix("ms") {
        let n: u64 = ms
            .parse()
            .map_err(|_| format!("invalid duration: {raw:?}"))?;
        return Ok(Duration::from_millis(n));
    }
    if let Some(secs) = trimmed.strip_suffix('s') {
        let n: u64 = secs
            .parse()
            .map_err(|_| format!("invalid duration: {raw:?}"))?;
        return Ok(Duration::from_secs(n));
    }
    if let Some(mins) = trimmed.strip_suffix('m') {
        let n: u64 = mins
            .parse()
            .map_err(|_| format!("invalid duration: {raw:?}"))?;
        return Ok(Duration::from_secs(n.saturating_mul(60)));
    }
    let n: u64 = trimmed
        .parse()
        .map_err(|_| format!("invalid duration: {raw:?}"))?;
    Ok(Duration::from_secs(n))
}

/// Parse libpq `PGOPTIONS` (`-c key=value` or `--key=value`) into key-value pairs.
pub fn parse_pgoptions(raw: &str) -> Vec<(String, String)> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut escape = false;
    let mut in_single = false;
    let mut in_double = false;
    for ch in raw.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            continue;
        }
        match ch {
            '\\' if !in_single => escape = true,
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            c if c.is_whitespace() && !in_single && !in_double => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }

    let mut pairs = Vec::new();
    let mut idx = 0;
    while idx < tokens.len() {
        let token = &tokens[idx];
        if token == "-c" {
            if let Some(next) = tokens.get(idx + 1) {
                if let Some((k, v)) = next.split_once('=') {
                    pairs.push((k.trim().to_owned(), v.trim().to_owned()));
                }
                idx += 2;
                continue;
            }
        } else if let Some(rest) = token.strip_prefix("-c") {
            if let Some((k, v)) = rest.split_once('=') {
                pairs.push((k.trim().to_owned(), v.trim().to_owned()));
            }
        } else if let Some(rest) = token.strip_prefix("--") {
            if let Some((k, v)) = rest.split_once('=') {
                pairs.push((k.trim().to_owned(), v.trim().to_owned()));
            }
        }
        idx += 1;
    }
    pairs
}

/// Connect to PostgreSQL honoring libpq environment defaults (`PGOPTIONS`,
/// `PGAPPNAME`, `PGSSLROOTCERT`, `PGSSLMODE`, etc.) and URL query parameters
/// (with URL parameters taking precedence, matching libpq) without injecting
/// hidden timeout overrides.
pub async fn connect_platform(url: &str) -> Result<PgConnection> {
    let options = url
        .parse::<PgConnectOptions>()
        .map_err(|e| format!("invalid PostgreSQL connection URL: {e}"))?;
    if options.get_database().is_none() {
        return Err("PostgreSQL URL must name a database".into());
    }
    tokio::time::timeout(
        Duration::from_secs(15),
        PgConnection::connect_with(&options),
    )
    .await
    .map_err(|_| "PostgreSQL connection deadline exceeded".to_string())?
    .map_err(|e| format_pg_error(&e))
}

fn format_pg_error(err: &sqlx::Error) -> String {
    if let Some(db) = err.as_database_error() {
        let code = db.code().unwrap_or_default();
        if code.is_empty() {
            format!("pq: {}", db.message())
        } else {
            format!("pq: {} ({code})", db.message())
        }
    } else {
        err.to_string()
    }
}

/// Load all forward `.sql` files in `dir`, sorted by numeric migration ID.
pub fn load_platform_files(dir: &Path) -> Result<Vec<PlatformFile>> {
    let invalid = |e| format!("cannot load migration directory {}: {e}", dir.display());
    let mut by_id: BTreeMap<i64, PlatformFile> = BTreeMap::new();
    for entry in fs::read_dir(dir).map_err(invalid)? {
        let entry = entry.map_err(invalid)?;
        let filename = entry
            .file_name()
            .into_string()
            .map_err(|_| "non-UTF-8 migration filename".to_string())?;
        if !filename.ends_with(".sql") || filename.ends_with(".down.sql") {
            continue;
        }
        if !entry.file_type().map_err(invalid)?.is_file() {
            return Err(format!("migration must be a regular file: {filename}"));
        }
        let stem = filename
            .strip_suffix(".sql")
            .unwrap_or(&filename)
            .strip_suffix(".up")
            .unwrap_or_else(|| filename.strip_suffix(".sql").unwrap_or(&filename));
        let (version, description) = stem
            .split_once('_')
            .ok_or_else(|| format!("expected <version>_<description>.sql: {filename}"))?;
        let id = valid_id(version)
            .ok_or_else(|| format!("invalid positive decimal migration version: {filename}"))?;
        if description.is_empty() {
            return Err(format!("missing migration description: {filename}"));
        }
        let version = version.to_owned();
        let description = description.to_owned();
        let sql = fs::read_to_string(entry.path()).map_err(invalid)?;
        let sha256 = format!("{:x}", Sha256::digest(sql.as_bytes()));
        if by_id
            .insert(
                id,
                PlatformFile {
                    version: version.clone(),
                    id,
                    description,
                    filename,
                    sql,
                    sha256,
                },
            )
            .is_some()
        {
            return Err(format!("duplicate migration version {version}"));
        }
    }
    Ok(by_id.into_values().collect())
}

/// Split SQL source into top-level PostgreSQL statements using the lexical scanner.
pub fn split_statements(source: &str) -> Result<Vec<String>> {
    let statements =
        sql::scan_body(source).map_err(|line| format!("SQL lexical error at line {line}"))?;
    Ok(statements
        .into_iter()
        .map(|stmt| source[stmt.span].trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect())
}

/// Detect whether a file requires statement-by-statement (`TxMode::None`) execution.
pub fn file_requires_autocommit(source: &str) -> bool {
    for line in source.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("--") {
            let directive = rest.trim().to_ascii_lowercase();
            if directive.starts_with("atlas:txmode")
                && directive
                    .split_whitespace()
                    .nth(1)
                    .is_some_and(|mode| mode == "none")
            {
                return true;
            }
        }
    }
    if let Ok(statements) = sql::scan_body(source) {
        for stmt in statements {
            if let Some(first) = stmt.tokens.first() {
                if first.is("begin")
                    || first.is("commit")
                    || first.is("rollback")
                    || (first.is("start")
                        && stmt.tokens.get(1).is_some_and(|t| t.is("transaction")))
                    || first.is("vacuum")
                {
                    return true;
                }
            }
            if stmt.tokens.iter().any(|t| t.is("concurrently")) {
                return true;
            }
        }
    }
    false
}

/// Compute the cumulative SHA-256 base64 digest matching `history::verify_atlas`.
///
/// Includes every already-recorded file in `all_files` whose filename sorts
/// strictly before `target.filename`, followed by `target` itself, in filename
/// order. For linear histories this equals the exact running prefix hash; for
/// non-linear histories it reproduces the exact historical prefix that
/// `history::verify_atlas` verifies during native ledger takeover.
pub fn cumulative_hash(
    all_files: &[PlatformFile],
    recorded_versions: &BTreeSet<String>,
    target: &PlatformFile,
) -> String {
    let mut priors: Vec<&PlatformFile> = all_files
        .iter()
        .filter(|f| f.filename < target.filename && recorded_versions.contains(&f.version))
        .collect();
    priors.sort_by(|a, b| a.filename.cmp(&b.filename));
    let mut hasher = Sha256::new();
    for prior in priors {
        hasher.update(prior.filename.as_bytes());
        hasher.update(prior.sql.as_bytes());
    }
    hasher.update(target.filename.as_bytes());
    hasher.update(target.sql.as_bytes());
    STANDARD.encode(hasher.finalize())
}

async fn table_exists(db: &mut PgConnection, qualified: &str) -> Result<bool> {
    sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(qualified)
        .fetch_one(db)
        .await
        .map_err(|e| format_pg_error(&e))
}

async fn read_revisions(
    db: &mut PgConnection,
    schema: &str,
) -> Result<BTreeMap<String, RecordedRevision>> {
    let qualified = format!("{schema}.atlas_schema_revisions");
    if !table_exists(db, &qualified).await? {
        return Ok(BTreeMap::new());
    }
    let query = format!(
        "SELECT version::text, applied::bigint, total::bigint, error::text
           FROM {qualified}
          WHERE version <> '.atlas_cloud_identifiers'
          ORDER BY version"
    );
    let rows: Vec<(String, i64, i64, Option<String>)> = sqlx::query_as(&query)
        .fetch_all(db)
        .await
        .map_err(|e| format_pg_error(&e))?;
    let mut map = BTreeMap::new();
    for (version, applied, total, error) in rows {
        map.insert(
            version.clone(),
            RecordedRevision {
                version,
                applied,
                total,
                error,
            },
        );
    }
    Ok(map)
}

async fn ensure_revisions_table(db: &mut PgConnection, schema: &str) -> Result<()> {
    if schema != "public" {
        db.execute(format!("CREATE SCHEMA IF NOT EXISTS {schema}").as_str())
            .await
            .map_err(|e| format_pg_error(&e))?;
    }
    let ddl = format!(
        "CREATE TABLE IF NOT EXISTS {schema}.atlas_schema_revisions (
            version varchar NOT NULL PRIMARY KEY,
            description varchar NOT NULL,
            type bigint NOT NULL DEFAULT 2,
            applied bigint NOT NULL DEFAULT 0,
            total bigint NOT NULL DEFAULT 0,
            executed_at timestamptz NOT NULL,
            execution_time bigint NOT NULL,
            error text NULL,
            error_stmt text NULL,
            hash varchar NOT NULL,
            partial_hashes jsonb NULL,
            operator_version varchar NOT NULL
        )"
    );
    db.execute(ddl.as_str())
        .await
        .map_err(|e| format_pg_error(&e))?;
    Ok(())
}

async fn acquire_advisory_lock(db: &mut PgConnection, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(ATLAS_DEFAULT_LOCK)
            .fetch_one(&mut *db)
            .await
            .map_err(|e| format_pg_error(&e))?;
        if acquired {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out after {}s waiting for migration advisory lock",
                timeout.as_secs()
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn latest_recorded(revisions: &BTreeMap<String, RecordedRevision>) -> Option<&RecordedRevision> {
    revisions.values().max_by_key(|r| {
        (
            r.version.parse::<i64>().unwrap_or(i64::MIN),
            r.version.as_str(),
        )
    })
}

/// Inspect platform ledger status without mutating the target database.
pub async fn status(
    db: &mut PgConnection,
    dir: &Path,
    revisions_schema: &str,
    next_only: bool,
) -> Result<String> {
    let schema = validate_schema_ident(revisions_schema)?;
    let files = load_platform_files(dir)?;
    let revisions = read_revisions(db, schema).await?;

    let latest = latest_recorded(&revisions);
    let partial = latest.filter(|r| !r.is_complete());
    let highest_recorded = latest.map(|r| r.version.clone());

    let pending_files: Vec<&PlatformFile> = files
        .iter()
        .filter(|f| !revisions.contains_key(&f.version))
        .collect();

    let (current_version, next_version) = if let Some(p) = partial {
        (Some(p.version.clone()), Some(p.version.clone()))
    } else {
        let next = pending_files.first().map(|f| f.version.clone());
        (highest_recorded, next)
    };

    if next_only {
        return Ok(next_version.unwrap_or_else(|| "<nil>".into()));
    }

    let pending_count = pending_files.len() + usize::from(partial.is_some());
    let status_word = if pending_count == 0 { "OK" } else { "PENDING" };
    let current_label = current_version
        .as_deref()
        .unwrap_or("No migration applied yet");
    let next_label = next_version
        .as_deref()
        .unwrap_or("Already at latest version");

    Ok(format!(
        "Migration Status: {status_word}\n  -- Current Version: {current_label}\n  -- Next Version:    {next_label}\n  -- Executed Files:  {}\n  -- Pending Files:   {pending_count}",
        revisions.len()
    ))
}

/// Validate every forward `.sql` file in `dir` parses cleanly with no duplicate versions.
pub fn validate_dir(dir: &Path) -> Result<usize> {
    let files = load_platform_files(dir)?;
    for file in &files {
        split_statements(&file.sql).map_err(|e| format!("{}: {e}", file.filename))?;
    }
    Ok(files.len())
}

/// Apply pending migrations using the platform/legacy ledger contract.
pub async fn apply(db: &mut PgConnection, dir: &Path, opts: &ApplyOptions) -> Result<Vec<String>> {
    let schema = validate_schema_ident(&opts.revisions_schema)?;
    let all_files = load_platform_files(dir)?;
    let eligible_files: Vec<&PlatformFile> = all_files
        .iter()
        .filter(|f| opts.before.is_none_or(|b| f.id < b))
        .filter(|f| opts.through.is_none_or(|t| f.id <= t))
        .collect();

    acquire_advisory_lock(db, opts.lock_timeout).await?;
    ensure_revisions_table(db, schema).await?;
    let revisions = read_revisions(db, schema).await?;

    let mut recorded_versions: BTreeSet<String> = revisions
        .iter()
        .filter(|(_, r)| r.is_complete())
        .map(|(v, _)| v.clone())
        .collect();

    let max_recorded_id = revisions.keys().filter_map(|v| v.parse::<i64>().ok()).max();

    // Only resume an incomplete/partial revision when it is the newest recorded
    // revision in the ledger. Older partial revisions superseded by a newer
    // applied revision stay untouched so forward-repair migrations can run.
    let mut work: Vec<(&PlatformFile, Option<&RecordedRevision>)> = Vec::new();
    if let Some(rev) = latest_recorded(&revisions).filter(|r| !r.is_complete()) {
        if let Some(file) = eligible_files.iter().find(|f| f.version == rev.version) {
            work.push((*file, Some(rev)));
        }
    }
    for file in &eligible_files {
        if !revisions.contains_key(&file.version) {
            if opts.exec_order == ExecOrder::Linear {
                if let Some(max_id) = max_recorded_id {
                    if file.id < max_id {
                        return Err(format!(
                            "migration file {} were added out of order (version {} < applied head {max_id})",
                            file.filename, file.version
                        ));
                    }
                }
            }
            work.push((*file, None));
        }
    }

    if let Some(limit) = opts.count {
        work.truncate(limit);
    }

    let mut applied_versions = Vec::new();
    let qualified = format!("{schema}.atlas_schema_revisions");

    for (file, existing_partial) in work {
        let statements =
            split_statements(&file.sql).map_err(|e| format!("{}: {e}", file.filename))?;
        let effective_mode = match opts.tx_mode {
            TxMode::Auto => {
                if file_requires_autocommit(&file.sql) {
                    TxMode::None
                } else {
                    TxMode::File
                }
            }
            explicit => explicit,
        };
        let hash = cumulative_hash(&all_files, &recorded_versions, file);
        let total = statements.len() as i64;

        if opts.dry_run {
            applied_versions.push(file.version.clone());
            recorded_versions.insert(file.version.clone());
            continue;
        }

        let started = Instant::now();
        match effective_mode {
            TxMode::File => {
                if existing_partial.is_some() {
                    return Err(format!(
                        "migration {} has an existing partial revision; cannot apply in --tx-mode file",
                        file.version
                    ));
                }
                let mut tx = db.begin().await.map_err(|e| format_pg_error(&e))?;
                for stmt in &statements {
                    sqlx::raw_sql(stmt)
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| format_pg_error(&e))?;
                }
                let elapsed_ns = started.elapsed().as_nanos().min(i64::MAX as u128) as i64;
                let insert_sql = format!(
                    "INSERT INTO {qualified}
                     (version, description, type, applied, total, executed_at, execution_time,
                      error, error_stmt, hash, partial_hashes, operator_version)
                     VALUES ($1, $2, 2, $3, $4, clock_timestamp(), $5, NULL, NULL, $6, 'null'::jsonb, $7)"
                );
                sqlx::query(&insert_sql)
                    .bind(&file.version)
                    .bind(&file.description)
                    .bind(total)
                    .bind(total)
                    .bind(elapsed_ns)
                    .bind(&hash)
                    .bind(OPERATOR_VERSION)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| format_pg_error(&e))?;
                tx.commit().await.map_err(|e| format_pg_error(&e))?;
            }
            TxMode::None | TxMode::Auto => {
                let start_idx = match existing_partial {
                    Some(prev) => prev.applied.max(0) as usize,
                    None => {
                        let insert_sql = format!(
                            "INSERT INTO {qualified}
                             (version, description, type, applied, total, executed_at, execution_time,
                              error, error_stmt, hash, partial_hashes, operator_version)
                             VALUES ($1, $2, 2, 0, $3, clock_timestamp(), 0, NULL, NULL, $4, 'null'::jsonb, $5)"
                        );
                        sqlx::query(&insert_sql)
                            .bind(&file.version)
                            .bind(&file.description)
                            .bind(total)
                            .bind(&hash)
                            .bind(OPERATOR_VERSION)
                            .execute(&mut *db)
                            .await
                            .map_err(|e| format_pg_error(&e))?;
                        0
                    }
                };

                let mut partial_hashes: Vec<String> = statements
                    .iter()
                    .take(start_idx)
                    .map(|s| STANDARD.encode(Sha256::digest(s.as_bytes())))
                    .collect();

                for (idx, stmt) in statements.iter().enumerate().skip(start_idx) {
                    if let Err(err) = sqlx::raw_sql(stmt).execute(&mut *db).await {
                        let err_msg = format_pg_error(&err);
                        // If the migration opened a transaction block (BEGIN) that
                        // aborted on this statement, clear the aborted tx state so
                        // the error metadata can be recorded in the ledger.
                        let _ = sqlx::raw_sql("ROLLBACK").execute(&mut *db).await;
                        let elapsed_ns = started.elapsed().as_nanos().min(i64::MAX as u128) as i64;
                        let update_err_sql = format!(
                            "UPDATE {qualified}
                                SET execution_time = $2, error = $3, error_stmt = $4
                              WHERE version = $1"
                        );
                        let _ = sqlx::query(&update_err_sql)
                            .bind(&file.version)
                            .bind(elapsed_ns)
                            .bind(&err_msg)
                            .bind(stmt)
                            .execute(&mut *db)
                            .await;
                        return Err(err_msg);
                    }
                    let done_count = (idx + 1) as i64;
                    let elapsed_ns = started.elapsed().as_nanos().min(i64::MAX as u128) as i64;
                    let partials_json = if done_count >= total {
                        "null".to_owned()
                    } else {
                        partial_hashes.push(STANDARD.encode(Sha256::digest(stmt.as_bytes())));
                        serde_json::to_string(&partial_hashes).unwrap_or_else(|_| "null".into())
                    };
                    let update_ok_sql = format!(
                        "UPDATE {qualified}
                            SET applied = $2, execution_time = $3,
                                error = NULL, error_stmt = NULL,
                                partial_hashes = $4::jsonb
                          WHERE version = $1"
                    );
                    sqlx::query(&update_ok_sql)
                        .bind(&file.version)
                        .bind(done_count)
                        .bind(elapsed_ns)
                        .bind(&partials_json)
                        .execute(&mut *db)
                        .await
                        .map_err(|e| format_pg_error(&e))?;
                }
            }
        }

        applied_versions.push(file.version.clone());
        recorded_versions.insert(file.version.clone());
    }

    Ok(applied_versions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_libpq_pgoptions_flags() {
        assert_eq!(
            parse_pgoptions(
                "-c role=sylphx_platform_app -c lock_timeout=1s --statement_timeout=25s"
            ),
            vec![
                ("role".into(), "sylphx_platform_app".into()),
                ("lock_timeout".into(), "1s".into()),
                ("statement_timeout".into(), "25s".into()),
            ]
        );
    }

    #[test]
    fn detects_autocommit_directives_concurrent_and_explicit_tx() {
        assert!(file_requires_autocommit(
            "-- atlas:txmode none\nSELECT 1;\n"
        ));
        assert!(file_requires_autocommit(
            "CREATE INDEX CONCURRENTLY idx ON t (a);\n"
        ));
        assert!(file_requires_autocommit("BEGIN;\nSELECT 1;\nCOMMIT;\n"));
        assert!(!file_requires_autocommit(
            "-- CONCURRENTLY in comment only\nCREATE TABLE t (id int);\n"
        ));
        assert!(!file_requires_autocommit(
            "DO $$\nBEGIN\n  PERFORM 1;\nEND $$;\n"
        ));
    }

    #[test]
    fn splits_do_blocks_and_plain_statements_accurately() {
        let sql = "\
-- atlas:txmode none
DO $tag$
BEGIN
  PERFORM 1;
  PERFORM 2;
END
$tag$;
ALTER TABLE public.project_environments VALIDATE CONSTRAINT c;
";
        let stmts = split_statements(sql).expect("split");
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].starts_with("DO $tag$"));
        assert!(stmts[1].starts_with("ALTER TABLE"));
    }

    #[test]
    fn cumulative_hash_matches_atlas_prefix_chain() {
        let files = vec![
            PlatformFile {
                version: "100".into(),
                id: 100,
                description: "a".into(),
                filename: "100_a.sql".into(),
                sql: "SELECT 1;\n".into(),
                sha256: String::new(),
            },
            PlatformFile {
                version: "200".into(),
                id: 200,
                description: "b".into(),
                filename: "200_b.sql".into(),
                sql: "SELECT 2;\n".into(),
                sha256: String::new(),
            },
        ];
        let mut recorded = BTreeSet::new();
        let h1 = cumulative_hash(&files, &recorded, &files[0]);
        let mut manual = Sha256::new();
        manual.update(b"100_a.sql");
        manual.update(b"SELECT 1;\n");
        assert_eq!(h1, STANDARD.encode(manual.clone().finalize()));

        recorded.insert("100".into());
        let h2 = cumulative_hash(&files, &recorded, &files[1]);
        manual.update(b"200_b.sql");
        manual.update(b"SELECT 2;\n");
        assert_eq!(h2, STANDARD.encode(manual.finalize()));
    }

    #[test]
    fn latest_recorded_only_resumes_newest_partial_revision() {
        let mut revisions = BTreeMap::new();
        revisions.insert(
            "20261110000000".into(),
            RecordedRevision {
                version: "20261110000000".into(),
                applied: 1,
                total: 1,
                error: None,
            },
        );
        revisions.insert(
            "20261120021201".into(),
            RecordedRevision {
                version: "20261120021201".into(),
                applied: 15,
                total: 21,
                error: Some("pq: lock timeout (55P03)".into()),
            },
        );
        revisions.insert(
            "20261120150000".into(),
            RecordedRevision {
                version: "20261120150000".into(),
                applied: 1,
                total: 1,
                error: None,
            },
        );
        // Older partial superseded by newer complete revision is NOT resumable.
        assert!(latest_recorded(&revisions)
            .filter(|r| !r.is_complete())
            .is_none());

        // When a newer partial is added at the head, THAT partial IS resumable.
        revisions.insert(
            "20261122141014".into(),
            RecordedRevision {
                version: "20261122141014".into(),
                applied: 0,
                total: 2,
                error: Some("pq: lock timeout (55P03)".into()),
            },
        );
        let resumable = latest_recorded(&revisions)
            .filter(|r| !r.is_complete())
            .expect("newest partial must be resumable");
        assert_eq!(resumable.version, "20261122141014");
    }

    #[test]
    fn platform_proof_sql_files_split_to_exact_statement_counts() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent);
        let Some(root) = repo_root else { return };
        if !root.join("apps/web/atlas/migrations").is_dir() {
            return;
        }
        let cases = [
            (
                "apps/web/atlas/migrations/20260901993500_github_webhook_workflow_job_phase_idx_forward_repair.sql",
                6usize,
            ),
            (
                "apps/web/atlas/migrations/20261120021201_access_oauth_server.sql",
                21,
            ),
            (
                "apps/web/atlas/migrations/20261117223442_environment_secrets_one_active_row_per_key.sql",
                7,
            ),
            (
                "apps/web/atlas/migrations/20261120183102_widen_region_and_cell_code_checks.sql",
                6,
            ),
            (
                "apps/web/atlas/migrations/20261122141014_projects_region_cell_checks_forward.sql",
                2,
            ),
            (
                "apps/web/atlas/migrations/20261218213403_termination_repair_probe_indexes.sql",
                4,
            ),
            (
                "apps/web/atlas/migrations/20261123072336_child_resources_vmrule_kind.sql",
                2,
            ),
            (
                "apps/web/atlas/withdrawn-migrations/20261217221448_project_environment_activity_expand.sql",
                2,
            ),
        ];
        for (rel, expected) in cases {
            let path = root.join(rel);
            let source = fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("missing proof SQL file {rel}: {e}"));
            let stmts = split_statements(&source).unwrap_or_else(|e| panic!("{rel}: {e}"));
            assert_eq!(stmts.len(), expected, "{rel} statement count mismatch");
        }
    }
}
