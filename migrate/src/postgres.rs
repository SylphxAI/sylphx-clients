//! One unpooled server session owns locks, execution, and ledger receipts.
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use sqlx::{
    postgres::{PgConnectOptions, PgConnection},
    Connection, Executor, PgExecutor,
};

use super::{
    baseline::Legacy,
    history::{self, AtlasRevision, Recorded, Report, Source},
    lint::{self, Checked, Diagnostic},
    runtime_roles::{self, sync_runtime_role_grants, RuntimeRoles},
    valid_id, Files, Migration, ReleaseTarget, Result, SourceTree,
};

pub(super) mod data_migrate;
mod qualified;

#[derive(Clone, Copy)]
enum Interrupted {
    Native,
    Atlas(&'static str),
}

type History<'a> = (bool, Report<'a>, Option<(i64, Interrupted)>);
const LEDGER: &str = "public._sylphx_migrations";
const SOURCE_CHECK: &str = "CHECK (source IN ('sylphx','atlas','atlas_baseline','sqlx','atlas_and_sqlx','atlas_baseline_and_sqlx','drizzle'))";
const SQLX: &str = "public._sqlx_migrations";
const DRIZZLE: &str = "drizzle.__drizzle_migrations";
const ATLAS: [&str; 2] = [
    "atlas_schema_revisions.atlas_schema_revisions",
    "public.atlas_schema_revisions",
];
// Database-local key assigned to the Sylphx migration protocol. This is a
// single stream per DB, not a per-schema lock. Do not use a transaction pooler.
const LOCK: i64 = 0x7379_6c70_6878_6d67;
const ATLAS_DEFAULT_LOCK: i64 = 2_686_470_616;
const LOCK_TIMEOUT_SQLSTATE: &str = "55P03";
const LOCK_RETRY_MAX_ATTEMPTS: usize = 5;
const LOCK_RETRY_BASE_MS: u64 = 500;
const LOCK_RETRY_CAP_MS: u64 = 5_000;

pub async fn connect(url: &str) -> Result<PgConnection> {
    let options = url
        .parse::<PgConnectOptions>()
        .map_err(|_| "invalid PostgreSQL DATABASE_URL")?;
    if options.get_database().is_none() {
        return Err("DATABASE_URL must name a PostgreSQL database".into());
    }
    let mut db = tokio::time::timeout(
        Duration::from_secs(10),
        PgConnection::connect_with(&options),
    )
    .await
    .map_err(|_| "PostgreSQL connection deadline exceeded")?
    .map_err(|_| "cannot connect to PostgreSQL; verify target, role and TLS settings")?;
    db.execute(
        "SET search_path = public; SET standard_conforming_strings = on;
         SET statement_timeout = '30s'; SET lock_timeout = '2s';
         SET idle_in_transaction_session_timeout = '35s'",
    )
    .await
    .map_err(|_| "cannot establish migration session defaults")?;
    Ok(db)
}

async fn exists(db: &mut PgConnection, name: &str) -> Result<bool> {
    sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(name)
        .fetch_one(db)
        .await
        .map_err(|_| format!("cannot inspect migration ledger {name}"))
}

async fn history<'a>(db: &mut PgConnection, files: &'a Files) -> Result<(bool, Report<'a>)> {
    let (exists, report, _) = history_with_qualified(db, files, &Default::default()).await?;
    Ok((exists, report))
}

async fn history_with_qualified<'a>(
    db: &mut PgConnection,
    files: &'a Files,
    declarations: &qualified::Declarations,
) -> Result<History<'a>> {
    let mut interrupted = None;
    let ledger_exists = exists(db, LEDGER).await?;
    let mut canonical = BTreeMap::new();
    if ledger_exists {
        let mut ids = BTreeSet::new();
        for (id, filename, sha256, source, done) in sqlx::query_as::<_, (i64, String, String, String, bool)>(
            "SELECT id, file, sha256, source, finished_at IS NOT NULL FROM public._sylphx_migrations ORDER BY id",
        ).fetch_all(&mut *db).await.map_err(|_| "cannot read Sylphx migration ledger")? {
            if !ids.insert(id) {
                return Err(format!("duplicate canonical revision {id}"));
            }
            let source = Source::parse(&source)?;
            if source == Source::Sylphx && declarations.contains_key(&id) {
                let m = &files[&id];
                if filename != m.file || sha256 != m.sha256 {
                    return Err(format!("native receipt or intent for qualified migration {id} differs from exact source identity"));
                }
                if !done {
                    if interrupted.replace((id, Interrupted::Native)).is_some() {
                        return Err("multiple interrupted migration revisions; refusing qualified recovery".into());
                    }
                    continue;
                }
            }
            canonical.insert(id, Recorded { sha256, source, done });
        }
    }
    let mut atlas = BTreeMap::new();
    let mut atlas_found = false;
    for name in ATLAS {
        if !exists(db, name).await? {
            continue;
        }
        if atlas_found {
            return Err(
                "multiple Atlas migration ledgers; cannot determine authoritative lineage".into(),
            );
        }
        atlas_found = true;
        let query = format!(
            "SELECT version, hash, type IS NOT DISTINCT FROM 1, COALESCE(
                        ((type = 2 AND applied = total AND applied >= 0 AND NULLIF(hash, '') IS NOT NULL)
                         OR (type = 1 AND applied = 0 AND total = 0 AND NULLIF(hash, '') IS NULL))
                        AND NULLIF(error, '') IS NULL AND NULLIF(error_stmt, '') IS NULL, false),
                        (EXTRACT(EPOCH FROM executed_at) * 1000000)::bigint,
                        applied = 1 AND total = 1
                        FROM {name} ORDER BY version"
        );
        let mut versions = BTreeSet::new();
        for (raw, hash, baseline, complete, executed_at_us, one_statement) in sqlx::query_as::<
            _,
            (
                String,
                Option<String>,
                bool,
                bool,
                Option<i64>,
                Option<bool>,
            ),
        >(&query)
        .fetch_all(&mut *db)
        .await
        .map_err(|_| "cannot read Atlas migration ledger")?
        {
            let id = valid_id(&raw).ok_or("Atlas ledger contains a non-canonical migration ID")?;
            if !versions.insert(id) {
                return Err(format!("duplicate Atlas revision {id}"));
            }
            if !complete {
                if let Some(d) = declarations.get(&id) {
                    if executed_at_us.is_none() {
                        return Err(format!(
                            "interrupted Atlas revision {id} has no executed_at"
                        ));
                    }
                    // The Atlas witness is read-only, even after native cutover.
                    // Validate it every time; an unrelated or malformed row cannot be hidden.
                    qualified::interrupted_atlas(db, name, files, id, &raw, d).await?;
                    if matches!(interrupted, Some((native_id, Interrupted::Native)) if native_id == id)
                        || canonical
                            .get(&id)
                            .is_some_and(|r| r.source == Source::Sylphx && r.done)
                    {
                        // Exact native identity was checked above. A completed receipt
                        // still has to reconcile and pass valid/ready catalog proof below.
                        continue;
                    }
                    if interrupted
                        .replace((id, Interrupted::Atlas(name)))
                        .is_some()
                    {
                        return Err(
                            "ambiguous interrupted history; refusing qualified recovery".into()
                        );
                    }
                    continue;
                }
                return Err(format!("Atlas revision {id} is incomplete, malformed or manually resolved; reconcile it before cutover"));
            }
            if !baseline && declarations.contains_key(&id) && one_statement != Some(true) {
                return Err(format!(
                    "completed Atlas revision {id} is not exactly one qualified statement"
                ));
            }
            let executed_at_us =
                executed_at_us.ok_or_else(|| format!("Atlas revision {id} has no executed_at"))?;
            if atlas
                .insert(
                    id,
                    AtlasRevision {
                        hash: if baseline { None } else { hash },
                        executed_at_us,
                    },
                )
                .is_some()
            {
                return Err(format!("duplicate Atlas revision {id}"));
            }
        }
    }
    let mut sqlx_history = BTreeMap::new();
    if exists(db, SQLX).await? {
        for (id, checksum, success) in sqlx::query_as::<_, (i64, Vec<u8>, bool)>(
            "SELECT version, checksum, success FROM public._sqlx_migrations ORDER BY version",
        )
        .fetch_all(&mut *db)
        .await
        .map_err(|_| "cannot read SQLx migration ledger")?
        {
            if !success {
                return Err(format!(
                    "SQLx revision {id} failed; reconcile it before cutover"
                ));
            }
            if sqlx_history.insert(id, checksum).is_some() {
                return Err(format!("duplicate SQLx revision {id}"));
            }
        }
    }
    // Once Atlas has marked an explicit baseline, the former Drizzle
    // ledger is archival: a squash may leave it inaccessible and its SQL
    // files absent. The Atlas source prefix must be verified independently.
    let drizzle =
        if !atlas.values().any(|revision| revision.hash.is_none()) && exists(db, DRIZZLE).await? {
            sqlx::query_as::<_, (i64, String)>(
                "SELECT created_at, hash FROM drizzle.__drizzle_migrations ORDER BY id",
            )
            .fetch_all(&mut *db)
            .await
            .map_err(|_| {
                "cannot read Drizzle migration ledger; verify the table and journal timestamps"
            })?
        } else {
            Vec::new()
        };
    let mut report = history::reconcile(files, &canonical, &atlas, &sqlx_history, &drizzle)?;
    if let Some((id, recovery)) = interrupted {
        if report
            .pending
            .first()
            .is_none_or(|file| file.id != id.to_string())
            || report
                .applied
                .iter()
                .any(|file| file.id.parse::<i64>().expect("checked migration ID") > id)
            || (matches!(recovery, Interrupted::Native) && !report.imports.is_empty())
        {
            return Err(format!("interrupted qualified migration {id} is not the first pending revision on the authoritative lineage"));
        }
    }
    for (id, d) in declarations {
        if report
            .applied
            .iter()
            .any(|file| file.file == files[id].file)
        {
            qualified::verify(db, d).await?;
        } else {
            let recovery = interrupted.filter(|(interrupted_id, _)| interrupted_id == id);
            let identity = qualified::pending(db, d, recovery.is_some()).await?;
            if let Some((id, recovery)) = recovery {
                let source = match recovery {
                    Interrupted::Native => "native",
                    Interrupted::Atlas(ledger) => ledger,
                };
                report.qualified_recovery = Some((id, source, identity));
            }
        }
    }
    Ok((ledger_exists, report, interrupted))
}

pub(super) async fn inspect<'a>(
    db: &mut PgConnection,
    files: &'a Files,
    explicit: bool,
) -> Result<Report<'a>> {
    let declarations = qualified::declarations(files, explicit)?;
    let mut tx = db
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await
        .map_err(|_| "cannot start read-only ledger snapshot")?;
    let (_, report, _) = history_with_qualified(&mut tx, files, &declarations).await?;
    tx.commit()
        .await
        .map_err(|_| "cannot close read-only ledger snapshot")?;
    Ok(report)
}

pub enum Apply<'a> {
    Applied(Report<'a>),
    LintFailed(Vec<Diagnostic<'a>>),
}

async fn record<'e>(
    db: impl PgExecutor<'e>,
    file: &Migration,
    source: Source,
    done: bool,
    overrides: &[&str],
) -> Result<()> {
    sqlx::query("INSERT INTO public._sylphx_migrations (id, file, sha256, source, finished_at, destructive_overrides)
                 VALUES ($1, $2, $3, $4, CASE WHEN $5 THEN clock_timestamp() END, $6)")
        .bind(file.id).bind(&file.file).bind(&file.sha256).bind(source.as_str()).bind(done).bind(overrides)
        .execute(db).await.map_err(|_| format!("cannot record migration {} in the canonical ledger", file.id))?;
    Ok(())
}

pub(super) async fn apply<'a>(
    db: &mut PgConnection,
    tree: &'a SourceTree,
    release: Option<(&ReleaseTarget, &str)>,
) -> Result<Apply<'a>> {
    tokio::time::timeout(
        Duration::from_secs(600),
        apply_locked(db, tree, release, false),
    )
    .await
    .map_err(|_| "migration run exceeded 10m; inspect the ledger before retrying".to_string())?
}

pub(super) async fn apply_ci<'a>(
    db: &mut PgConnection,
    tree: &'a SourceTree,
    allow_superuser: bool,
) -> Result<Apply<'a>> {
    tokio::time::timeout(
        Duration::from_secs(600),
        apply_locked(db, tree, None, allow_superuser),
    )
    .await
    .map_err(|_| "migration run exceeded 10m; inspect the ledger before retrying".to_string())?
}

async fn lock_writer(db: &mut PgConnection, allow_superuser: bool) -> Result<()> {
    // A legacy writer must be fenced before cutover (it doesn't read this
    // ledger). Additionally refuse overlap with a currently running default
    // Atlas process, as well as all Sylphx runner sessions.
    for key in [LOCK, ATLAS_DEFAULT_LOCK] {
        let held: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(key)
            .fetch_one(&mut *db)
            .await
            .map_err(|_| "cannot acquire migration advisory lock")?;
        if !held {
            return Err(
                "another migration writer holds the advisory lock; retry after it exits".into(),
            );
        }
    }
    if !allow_superuser {
        let role_safe: bool = sqlx::query_scalar(
            "SELECT NOT rolsuper AND NOT rolbypassrls FROM pg_catalog.pg_roles WHERE rolname = current_user",
        ).fetch_one(&mut *db).await.map_err(|_| "cannot verify PostgreSQL migrator role")?;
        if !role_safe {
            return Err(
                "apply requires a dedicated migrator role without SUPERUSER or BYPASSRLS".into(),
            );
        }
    }
    Ok(())
}

async fn upgrade_empty_ledger(db: &mut PgConnection) -> Result<()> {
    // A failed replay on the pre-adoption runner could leave a committed
    // empty ledger whose source check rejects Drizzle and Atlas baselines.
    // Replace only that known check, preserving the table and its ACLs.
    let old_check: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM pg_catalog.pg_constraint
            WHERE conrelid = 'public._sylphx_migrations'::regclass
              AND conname = '_sylphx_migrations_source_check' AND contype = 'c'
              AND pg_catalog.pg_get_constraintdef(oid) = $1)",
    )
    .bind("CHECK ((source = ANY (ARRAY['sylphx'::text, 'atlas'::text, 'sqlx'::text, 'atlas_and_sqlx'::text])))")
    .fetch_one(&mut *db)
    .await
    .map_err(|_| "cannot inspect the empty canonical migration ledger's source check")?;
    if old_check {
        db.execute(
            format!(
                "ALTER TABLE public._sylphx_migrations
                DROP CONSTRAINT _sylphx_migrations_source_check,
                ADD CONSTRAINT _sylphx_migrations_source_check {SOURCE_CHECK}"
            )
            .as_str(),
        )
        .await
        .map_err(|_| {
            "cannot upgrade the empty canonical ledger's source check; apply as its owner"
        })?;
    }
    Ok(())
}

async fn checked_history<'a>(
    db: &mut PgConnection,
    tree: &'a SourceTree,
    release: Option<(&ReleaseTarget, &str)>,
    declarations: &qualified::Declarations,
) -> Result<History<'a>> {
    if let Some((target, _)) = release {
        target.check_session(db).await?;
    }
    let (ledger_exists, report, interrupted) =
        history_with_qualified(db, &tree.files, declarations).await?;
    if let Some((target, expected)) = release {
        if tree.seal(target, &report)? != expected {
            return Err("native migration plan changed before apply; no writes made".into());
        }
    }
    runtime_roles::verify(db, &tree.runtime_roles).await?;
    Ok((ledger_exists, report, interrupted))
}

pub(super) async fn verify_data_migrate_release(
    db: &mut PgConnection,
    tree: &SourceTree,
    target: &ReleaseTarget,
    expected: &str,
) -> Result<bool> {
    lock_writer(db, false).await?;
    let (report, seal, legacy_exists) =
        data_migrate::report(db, tree, target, &tree.runtime_roles).await?;
    if tree.files.is_empty() || seal != expected {
        return Err("data-migrate plan changed before apply; no writes made".into());
    }
    // The delegated binary does not implement native statement-level ACL checks.
    tree.release_pending(&report, None)?;
    Ok(legacy_exists)
}

async fn apply_locked<'a>(
    db: &mut PgConnection,
    tree: &'a SourceTree,
    release: Option<(&ReleaseTarget, &str)>,
    allow_superuser: bool,
) -> Result<Apply<'a>> {
    let files = &tree.files;
    let roles = &tree.runtime_roles;
    lock_writer(db, allow_superuser).await?;
    let mut tx = db
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ")
        .await
        .map_err(|_| "cannot start migration ledger transaction")?;
    let declarations = qualified::declarations(files, tree.explicit_runtime_acl)?;
    let (ledger_exists, report, interrupted) =
        checked_history(&mut tx, tree, release, &declarations).await?;
    let mut diagnostics = Vec::new();
    let mut pending = Vec::new();
    for m in files
        .values()
        .filter(|m| report.pending.iter().any(|p| p.file == m.file))
    {
        let mut checked = lint::admitted(m, true);
        diagnostics.append(&mut checked.diagnostics);
        checked.require_function_grant_authority(tree.explicit_runtime_acl.then_some(roles))?;
        pending.push((m, checked));
    }
    if !diagnostics.is_empty() {
        return Ok(Apply::LintFailed(diagnostics));
    }
    let has_imports = !report.imports.is_empty();
    if !ledger_exists {
        tx.execute(
            format!(
                "CREATE TABLE public._sylphx_migrations (
            id bigint PRIMARY KEY CHECK (id > 0),
            file text NOT NULL,
            sha256 text NOT NULL CHECK (sha256 ~ '^[0-9a-f]{{64}}$'),
            source text NOT NULL {SOURCE_CHECK},
            started_at timestamptz NOT NULL DEFAULT clock_timestamp(),
            finished_at timestamptz,
            destructive_overrides text[] NOT NULL DEFAULT '{{}}'
        )"
            )
            .as_str(),
        )
        .await
        .map_err(|_| "cannot create canonical migration ledger in public")?;
        tx.execute("REVOKE ALL ON TABLE public._sylphx_migrations FROM PUBLIC")
            .await
            .map_err(|_| "cannot revoke PUBLIC privileges on the canonical migration ledger")?;
    } else if has_imports {
        upgrade_empty_ledger(&mut tx).await?;
    }
    for (id, source) in report.imports {
        record(&mut *tx, &files[&id], source, true, &[]).await?;
    }
    let cleanup = report.qualified_recovery;
    if let Some((id, Interrupted::Atlas(_))) = interrupted {
        // Commit native intent before cleanup and leave the exact legacy row untouched.
        // On restart the validated same-ID native intent owns recovery.
        record(&mut *tx, &files[&id], Source::Sylphx, false, &[]).await?;
    }
    if pending.is_empty() {
        // Also reconcile an existing database without replaying migration SQL.
        sync_runtime_role_grants(
            &mut tx,
            roles,
            tree.receipt_reader,
            tree.explicit_runtime_acl,
        )
        .await?;
    } else if let Some(reader) = tree.receipt_reader.filter(|_| has_imports) {
        // Imported receipts become readable in the same commit as the import.
        runtime_roles::grant_import_receipt_reads(&mut tx, roles, reader).await?;
    } else {
        // In particular, do not commit a fresh ledger if default ACLs grant a
        // runtime role writes. The revoke above only removes PUBLIC grants.
        runtime_roles::assert_ledger_read_only(&mut tx, roles).await?;
    }
    tx.commit()
        .await
        .map_err(|_| "cannot commit canonical ledger import or runtime reconciliation")?;
    for (m, checked) in pending {
        if let Some(d) = declarations.get(&m.id) {
            let resume = interrupted.is_some_and(|(id, _)| id == m.id);
            if !resume {
                qualified::pending(db, d, false).await?;
                record(&mut *db, m, Source::Sylphx, false, &checked.overrides).await?;
            }
            let expected = cleanup
                .filter(|(id, _, _)| *id == m.id)
                .and_then(|(_, _, identity)| identity);
            qualified::build(db, d, expected).await?;
            let mut tx = db
                .begin()
                .await
                .map_err(|_| "cannot start qualified migration receipt transaction")?;
            qualified::verify(&mut tx, d).await?;
            confirm_concurrent(&mut *tx, m).await?;
            sync_runtime_role_grants(
                &mut tx,
                roles,
                tree.receipt_reader,
                tree.explicit_runtime_acl,
            )
            .await?;
            tx.commit().await.map_err(|_| format!("cannot confirm commit for qualified migration {}; inspect ledger before retrying", m.id))?;
        } else if checked.concurrent {
            // A concurrent build/drop cannot share a commit with its receipt.
            // Write durable intent *first*, fail closed on ambiguous outcomes,
            // and never auto-retry a potentially invalid/partially built index.
            record(&mut *db, m, Source::Sylphx, false, &checked.overrides).await?;
            let previous: Option<String> = if m.legacy == Legacy::Concurrent {
                Some(
                    sqlx::query_scalar("SHOW lock_timeout")
                        .fetch_one(&mut *db)
                        .await
                        .map_err(|_| "cannot read migration session lock_timeout")?,
                )
            } else {
                None
            };
            let replay = async {
                for span in checked.spans {
                    execute(&mut *db, m, &m.sql[span]).await?;
                }
                Ok::<(), String>(())
            }
            .await;
            if let Some(timeout) = previous {
                // Some legacy files omit RESET (and RESET itself does not
                // restore our runner setting). Do not leak timeouts forward.
                sqlx::query("SELECT pg_catalog.set_config('lock_timeout', $1, false)")
                    .bind(timeout)
                    .execute(&mut *db)
                    .await
                    .map_err(|_| "cannot restore migration session lock_timeout")?;
            }
            replay?;
            if roles.is_empty() {
                confirm_concurrent(&mut *db, m).await?;
            } else {
                let mut tx = db
                    .begin()
                    .await
                    .map_err(|_| "cannot start concurrent migration receipt transaction")?;
                confirm_concurrent(&mut *tx, m).await?;
                sync_runtime_role_grants(
                    &mut tx,
                    roles,
                    tree.receipt_reader,
                    tree.explicit_runtime_acl,
                )
                .await?;
                tx.commit().await.map_err(|_| {
                    format!(
                        "cannot confirm commit for migration {}; inspect ledger before retrying",
                        m.id
                    )
                })?;
            }
        } else {
            apply_transactional_with_lock_retry(db, m, &checked, roles, tree).await?;
        }
    }
    let (_, report, _) = history_with_qualified(db, files, &declarations).await?;
    if !report.pending.is_empty() {
        return Err(
            "migration run finished with pending entries; inspect the target ledger".into(),
        );
    }
    Ok(Apply::Applied(report))
}

enum TxAttemptError {
    LockNotAvailable(String),
    Fatal(String),
}

fn lock_retry_seed(migration_id: i64, attempt: usize) -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    nanos
        ^ (migration_id as u64).rotate_left(13)
        ^ ((attempt as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15))
}

fn lock_retry_delay(attempt: usize, seed: u64) -> Duration {
    let shift = attempt.saturating_sub(1).min(10) as u32;
    let base_ms = LOCK_RETRY_BASE_MS
        .saturating_mul(1u64 << shift)
        .min(LOCK_RETRY_CAP_MS);
    let jitter_span = base_ms / 2;
    // SplitMix64 finalizer gives uniform, dependency-free jitter.
    let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    let jitter_ms = z % (jitter_span + 1);
    Duration::from_millis((base_ms + jitter_ms).min(LOCK_RETRY_CAP_MS))
}

async fn apply_transactional_with_lock_retry(
    db: &mut PgConnection,
    m: &Migration,
    checked: &Checked<'_>,
    roles: &RuntimeRoles,
    tree: &SourceTree,
) -> Result<()> {
    for attempt in 1..=LOCK_RETRY_MAX_ATTEMPTS {
        match apply_transactional_once(db, m, checked, roles, tree).await {
            Ok(()) => return Ok(()),
            Err(TxAttemptError::Fatal(msg)) => return Err(msg),
            Err(TxAttemptError::LockNotAvailable(msg)) => {
                if attempt == LOCK_RETRY_MAX_ATTEMPTS {
                    return Err(format!(
                        "{msg} after {LOCK_RETRY_MAX_ATTEMPTS} lock-timeout attempts"
                    ));
                }
                let delay = lock_retry_delay(attempt, lock_retry_seed(m.id, attempt));
                tokio::time::sleep(delay).await;
            }
        }
    }
    unreachable!("LOCK_RETRY_MAX_ATTEMPTS is non-zero")
}

async fn apply_transactional_once(
    db: &mut PgConnection,
    m: &Migration,
    checked: &Checked<'_>,
    roles: &RuntimeRoles,
    tree: &SourceTree,
) -> std::result::Result<(), TxAttemptError> {
    let mut tx = db
        .begin()
        .await
        .map_err(|_| TxAttemptError::Fatal("cannot start migration transaction".into()))?;
    let outcome: std::result::Result<(), TxAttemptError> = async {
        for span in &checked.spans {
            if let Some(grant) = checked.function_grants.get(&span.start) {
                runtime_roles::apply_function_grant(&mut tx, grant)
                    .await
                    .map_err(TxAttemptError::Fatal)?;
            } else {
                execute_tx(&mut *tx, m, &m.sql[span.clone()]).await?;
            }
        }
        sync_runtime_role_grants(
            &mut tx,
            roles,
            tree.receipt_reader,
            tree.explicit_runtime_acl,
        )
        .await
        .map_err(|msg| {
            if msg.contains("(SQLSTATE 55P03)") {
                TxAttemptError::LockNotAvailable(msg)
            } else {
                TxAttemptError::Fatal(msg)
            }
        })?;
        record(&mut *tx, m, Source::Sylphx, true, &checked.overrides)
            .await
            .map_err(TxAttemptError::Fatal)?;
        Ok(())
    }
    .await;
    match outcome {
        Ok(()) => tx.commit().await.map_err(|_| {
            TxAttemptError::Fatal(format!(
                "cannot confirm commit for migration {}; inspect ledger before retrying",
                m.id
            ))
        }),
        Err(err) => {
            // Explicitly roll back so the connection is idle and releases any
            // queued lock waiters before backoff/retry.
            let _ = tx.rollback().await;
            Err(err)
        }
    }
}

async fn confirm_concurrent<'e>(db: impl PgExecutor<'e>, m: &Migration) -> Result<()> {
    let updated = sqlx::query(
        "UPDATE public._sylphx_migrations SET finished_at = clock_timestamp()
                               WHERE id = $1 AND sha256 = $2 AND finished_at IS NULL
                                 AND file = $3 AND source = 'sylphx'",
    )
    .bind(m.id)
    .bind(&m.sha256)
    .bind(&m.file)
    .execute(db)
    .await
    .map_err(|_| format!("cannot confirm concurrent migration {}", m.id))?;
    if updated.rows_affected() != 1 {
        return Err(format!(
            "could not confirm exact receipt for migration {}",
            m.id
        ));
    }
    Ok(())
}

async fn execute_tx<'e>(
    db: impl PgExecutor<'e>,
    migration: &Migration,
    sql: &str,
) -> std::result::Result<(), TxAttemptError> {
    // Extended protocol refuses more than one command per prepared statement.
    // Emit only SQLSTATE: server detail/context may contain customer data.
    sqlx::query(sql)
        .persistent(false)
        .execute(db)
        .await
        .map_err(|err| {
            let state = err.as_database_error().and_then(|e| e.code());
            let code = state.as_deref().unwrap_or("unknown");
            let msg = format!(
                "migration {} ({}) failed (SQLSTATE {code})",
                migration.id, migration.file
            );
            if code == LOCK_TIMEOUT_SQLSTATE {
                TxAttemptError::LockNotAvailable(msg)
            } else {
                TxAttemptError::Fatal(msg)
            }
        })?;
    Ok(())
}

async fn execute<'e>(db: impl PgExecutor<'e>, migration: &Migration, sql: &str) -> Result<()> {
    match execute_tx(db, migration, sql).await {
        Ok(()) => Ok(()),
        Err(TxAttemptError::LockNotAvailable(msg) | TxAttemptError::Fatal(msg)) => Err(msg),
    }
}

#[cfg(test)]
mod qualified_tests;

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use sqlx::Row;

    use super::*;

    #[test]
    fn lock_retry_delay_is_bounded_exponential_and_jittered() {
        for attempt in 1..LOCK_RETRY_MAX_ATTEMPTS {
            let expected_base = (LOCK_RETRY_BASE_MS << (attempt - 1)).min(LOCK_RETRY_CAP_MS);
            let max_expected = (expected_base + expected_base / 2).min(LOCK_RETRY_CAP_MS);
            let mut seen = BTreeSet::new();
            for seed in 0..64u64 {
                let d = lock_retry_delay(attempt, seed);
                let ms = d.as_millis() as u64;
                assert!(
                    (expected_base..=max_expected).contains(&ms),
                    "attempt {attempt} seed {seed}: {ms}ms outside [{expected_base}, {max_expected}]"
                );
                seen.insert(ms);
            }
            assert!(
                seen.len() > 1,
                "attempt {attempt} jitter collapsed to a constant delay"
            );
        }
    }

    #[test]
    fn lock_retry_proof_sql_fixtures_pass_strict_lint() {
        let fixtures = [
            "CREATE TABLE public.lock_retry_items (id integer PRIMARY KEY);",
            "CREATE TABLE public.lock_retry_sibling (id integer PRIMARY KEY);\nALTER TABLE public.lock_retry_items ADD COLUMN note text;",
            "CREATE TABLE public.should_not_commit (id integer PRIMARY KEY);\nALTER TABLE public.does_not_exist ADD COLUMN x text;",
            "ALTER TABLE public.lock_retry_neg ADD CONSTRAINT lock_retry_neg_pos CHECK (amount > 0) NOT VALID;\nALTER TABLE public.lock_retry_neg VALIDATE CONSTRAINT lock_retry_neg_pos;",
            "CREATE TABLE public.lock_retry_exhausted_sibling (id integer PRIMARY KEY);\nALTER TABLE public.lock_retry_neg ADD COLUMN note text;",
        ];
        for (i, sql) in fixtures.into_iter().enumerate() {
            let tree =
                SourceTree::from_blobs(vec![(format!("{}_fixture.sql", i + 1), sql.into())], None)
                    .unwrap();
            let diags = tree.lint();
            assert!(diags.is_empty(), "fixture {i} failed lint: {diags:?}");
        }
    }

    struct LockFixture {
        options: PgConnectOptions,
        database: String,
        writer: String,
        admin: PgConnection,
        password: String,
    }

    impl LockFixture {
        async fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let options: PgConnectOptions = std::env::var("SYLPHX_MIGRATE_TEST_DATABASE_URL")
                .expect("set a local disposable PostgreSQL admin URL")
                .parse()
                .unwrap();
            assert!(
                options.get_socket().is_some() || options.get_host() == "127.0.0.1",
                "lock retry proof requires local disposable PostgreSQL"
            );
            let mut admin = PgConnection::connect_with(&options).await.unwrap();
            let id = format!(
                "{tag}_{}_{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            );
            let database = format!("sylphx_lock_retry_{id}");
            let writer = format!("lock_retry_w_{id}");
            let password = format!("lock_retry_pw_{id}");
            admin
                .execute(
                    format!(
                        "CREATE ROLE {writer} LOGIN NOSUPERUSER NOBYPASSRLS PASSWORD '{password}'"
                    )
                    .as_str(),
                )
                .await
                .unwrap();
            admin
                .execute(format!("CREATE DATABASE {database} OWNER {writer}").as_str())
                .await
                .unwrap();
            Self {
                options,
                database,
                writer,
                admin,
                password,
            }
        }

        fn writer_url(&self) -> String {
            let mut opts = self
                .options
                .clone()
                .database(&self.database)
                .username(&self.writer)
                .password(&self.password);
            if opts.get_host() == "127.0.0.1" {
                opts = opts.ssl_mode(sqlx::postgres::PgSslMode::Disable);
            }
            format!(
                "postgresql://{}:{}@{}:{}/{}?sslmode=disable",
                self.writer,
                self.password,
                opts.get_host(),
                opts.get_port(),
                self.database
            )
        }

        async fn connect_writer(&self) -> PgConnection {
            if self.options.get_socket().is_some() {
                let mut conn = self.connect_raw_reader().await;
                conn.execute(
                    "SET search_path = public; SET standard_conforming_strings = on;
                     SET statement_timeout = '30s'; SET lock_timeout = '2s';
                     SET idle_in_transaction_session_timeout = '35s'",
                )
                .await
                .unwrap();
                conn
            } else {
                connect(&self.writer_url()).await.unwrap()
            }
        }

        async fn connect_raw_reader(&self) -> PgConnection {
            let mut opts = self
                .options
                .clone()
                .database(&self.database)
                .username(&self.writer)
                .password(&self.password);
            if opts.get_host() == "127.0.0.1" {
                opts = opts.ssl_mode(sqlx::postgres::PgSslMode::Disable);
            }
            PgConnection::connect_with(&opts).await.unwrap()
        }

        async fn cleanup(mut self) {
            let _ = self
                .admin
                .execute(format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.database).as_str())
                .await;
            let _ = self
                .admin
                .execute(format!("DROP ROLE IF EXISTS {}", self.writer).as_str())
                .await;
        }
    }

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    #[ignore = "requires local disposable PostgreSQL admin URL: SYLPHX_MIGRATE_TEST_DATABASE_URL"]
    fn postgres_lock_timeout_retry_succeeds_after_transient_reader_releases() {
        block_on(async {
            let fx = LockFixture::new("ok").await;
            let mut writer = fx.connect_writer().await;
            let timeout: String = sqlx::query_scalar("SHOW lock_timeout")
                .fetch_one(&mut writer)
                .await
                .unwrap();
            assert_eq!(timeout, "2s", "per-attempt lock_timeout must remain 2s");

            let m1 = "CREATE TABLE public.lock_retry_items (id integer PRIMARY KEY);";
            let m2 = "CREATE TABLE public.lock_retry_sibling (id integer PRIMARY KEY);\n\
                  ALTER TABLE public.lock_retry_items ADD COLUMN note text;";
            let tree1 =
                SourceTree::from_blobs(vec![("1_init.sql".into(), m1.into())], None).unwrap();
            assert!(matches!(
                apply(&mut writer, &tree1, None).await.unwrap(),
                Apply::Applied(_)
            ));

            // Hold ACCESS SHARE on lock_retry_items across the first 2s lock_timeout
            // window (simulating a long TOAST read), then commit so retry succeeds.
            let mut reader = fx.connect_raw_reader().await;
            reader.execute("BEGIN").await.unwrap();
            let _: i64 = sqlx::query_scalar("SELECT count(*) FROM public.lock_retry_items")
                .fetch_one(&mut reader)
                .await
                .unwrap();
            let holder = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(3200)).await;
                reader.execute("COMMIT").await.unwrap();
            });

            let tree2 = SourceTree::from_blobs(
                vec![
                    ("1_init.sql".into(), m1.into()),
                    ("2_add_note.sql".into(), m2.into()),
                ],
                None,
            )
            .unwrap();
            let started = Instant::now();
            let applied = apply(&mut writer, &tree2, None).await;
            holder.await.unwrap();
            match applied {
                Ok(Apply::Applied(_)) => {}
                Ok(Apply::LintFailed(diags)) => panic!("unexpected lint failure: {diags:?}"),
                Err(err) => panic!(
                    "expected transient 55P03 retry to succeed once reader released, got {err}"
                ),
            }
            assert!(
                started.elapsed() >= Duration::from_secs(2),
                "expected at least one 2s lock_timeout retry before succeeding"
            );
            let has_col: bool = sqlx::query_scalar(
                "SELECT EXISTS (
               SELECT 1 FROM information_schema.columns
                WHERE table_schema = 'public'
                  AND table_name = 'lock_retry_items'
                  AND column_name = 'note'
             )",
            )
            .fetch_one(&mut writer)
            .await
            .unwrap();
            assert!(has_col, "ALTER TABLE ADD COLUMN must commit on retry");
            let has_sibling: bool =
                sqlx::query_scalar("SELECT to_regclass('public.lock_retry_sibling') IS NOT NULL")
                    .fetch_one(&mut writer)
                    .await
                    .unwrap();
            assert!(
                has_sibling,
                "rolled-back sibling DDL must commit cleanly on retry"
            );
            let finished_count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM public._sylphx_migrations WHERE finished_at IS NOT NULL",
            )
            .fetch_one(&mut writer)
            .await
            .unwrap();
            assert_eq!(finished_count, 2);
            drop(writer);
            fx.cleanup().await;
        });
    }

    #[test]
    #[ignore = "requires local disposable PostgreSQL admin URL: SYLPHX_MIGRATE_TEST_DATABASE_URL"]
    fn postgres_lock_timeout_retry_refuses_permanent_errors_and_exhausted_contention() {
        block_on(async {
            let fx = LockFixture::new("neg").await;
            let mut writer = fx.connect_writer().await;

            let m1 = "CREATE TABLE public.lock_retry_neg (id integer PRIMARY KEY, amount integer NOT NULL);";
            let tree1 =
                SourceTree::from_blobs(vec![("1_init.sql".into(), m1.into())], None).unwrap();
            assert!(matches!(
                apply(&mut writer, &tree1, None).await.unwrap(),
                Apply::Applied(_)
            ));

            // 1. Permanent DDL error (42P01 missing relation) must NEVER retry or sleep.
            let bad_missing = "CREATE TABLE public.should_not_commit (id integer PRIMARY KEY);\n\
                           ALTER TABLE public.does_not_exist ADD COLUMN x text;";
            let tree_bad = SourceTree::from_blobs(
                vec![
                    ("1_init.sql".into(), m1.into()),
                    ("2_missing.sql".into(), bad_missing.into()),
                ],
                None,
            )
            .unwrap();
            let started = Instant::now();
            let err = apply(&mut writer, &tree_bad, None)
                .await
                .err()
                .expect("missing table DDL must fail");
            assert!(
                err.contains("SQLSTATE 42P01") && !err.contains("lock-timeout attempts"),
                "unexpected permanent DDL error: {err}"
            );
            assert!(
                started.elapsed() < Duration::from_millis(1500),
                "permanent DDL error must fail immediately without retry backoff (took {:?})",
                started.elapsed()
            );
            let leaked: bool =
                sqlx::query_scalar("SELECT to_regclass('public.should_not_commit') IS NOT NULL")
                    .fetch_one(&mut writer)
                    .await
                    .unwrap();
            assert!(!leaked, "failed DDL transaction must roll back cleanly");

            // 2. Permanent constraint error (23514) must NEVER retry or sleep.
            writer
                .execute("INSERT INTO public.lock_retry_neg (id, amount) VALUES (1, -5)")
                .await
                .unwrap();
            let bad_constraint =
            "ALTER TABLE public.lock_retry_neg ADD CONSTRAINT lock_retry_neg_pos CHECK (amount > 0) NOT VALID;\n\
             ALTER TABLE public.lock_retry_neg VALIDATE CONSTRAINT lock_retry_neg_pos;";
            let tree_check = SourceTree::from_blobs(
                vec![
                    ("1_init.sql".into(), m1.into()),
                    ("2_check.sql".into(), bad_constraint.into()),
                ],
                None,
            )
            .unwrap();
            let started = Instant::now();
            let err = apply(&mut writer, &tree_check, None)
                .await
                .err()
                .expect("violated CHECK constraint must fail");
            assert!(
                err.contains("SQLSTATE 23514") && !err.contains("lock-timeout attempts"),
                "unexpected constraint error: {err}"
            );
            assert!(
                started.elapsed() < Duration::from_millis(1500),
                "constraint violation must fail immediately without retry backoff (took {:?})",
                started.elapsed()
            );

            // 3. Persistent reader exceeding the full 5-attempt budget fails closed
            //    with SQLSTATE 55P03 and leaves zero partial schema or ledger mutation.
            let mut reader = fx.connect_raw_reader().await;
            reader.execute("BEGIN").await.unwrap();
            let row = sqlx::query("SELECT count(*) FROM public.lock_retry_neg")
                .fetch_one(&mut reader)
                .await
                .unwrap();
            let _: i64 = row.get(0);

            let contended =
                "CREATE TABLE public.lock_retry_exhausted_sibling (id integer PRIMARY KEY);\n\
                         ALTER TABLE public.lock_retry_neg ADD COLUMN note text;";
            let tree_contended = SourceTree::from_blobs(
                vec![
                    ("1_init.sql".into(), m1.into()),
                    ("2_contended.sql".into(), contended.into()),
                ],
                None,
            )
            .unwrap();
            let err = apply(&mut writer, &tree_contended, None)
                .await
                .err()
                .expect("persistent reader must exhaust 5-attempt lock retry budget");
            reader.execute("ROLLBACK").await.unwrap();
            drop(reader);
            assert!(
                err.contains("SQLSTATE 55P03") && err.contains("after 5 lock-timeout attempts"),
                "expected exhausted 55P03 budget message, got: {err}"
            );
            let leaked_sibling: bool = sqlx::query_scalar(
                "SELECT to_regclass('public.lock_retry_exhausted_sibling') IS NOT NULL",
            )
            .fetch_one(&mut writer)
            .await
            .unwrap();
            assert!(
                !leaked_sibling,
                "exhausted retry must leave no partial table"
            );
            let ledger_rows: i64 =
                sqlx::query_scalar("SELECT count(*) FROM public._sylphx_migrations")
                    .fetch_one(&mut writer)
                    .await
                    .unwrap();
            assert_eq!(
                ledger_rows, 1,
                "exhausted retry must record no migration receipt"
            );
            drop(writer);
            fx.cleanup().await;
        });
    }
}
