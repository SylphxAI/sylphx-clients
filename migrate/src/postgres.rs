//! One unpooled server session owns locks, execution, and ledger receipts.
use std::{collections::BTreeMap, time::Duration};

use sqlx::{
    postgres::{PgConnectOptions, PgConnection},
    Connection, Executor, PgExecutor,
};

use super::{
    baseline::Legacy,
    history::{self, AtlasRevision, Recorded, Report, Source},
    lint::{self, Diagnostic},
    runtime_roles::{self, sync_runtime_role_grants},
    valid_id, Files, Migration, ReleaseTarget, Result, SourceTree,
};

pub(super) mod data_migrate;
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
    let ledger_exists = exists(db, LEDGER).await?;
    let mut canonical = BTreeMap::new();
    if ledger_exists {
        for (id, sha256, source, done) in sqlx::query_as::<_, (i64, String, String, bool)>(
            "SELECT id, sha256, source, finished_at IS NOT NULL FROM public._sylphx_migrations ORDER BY id",
        ).fetch_all(&mut *db).await.map_err(|_| "cannot read Sylphx migration ledger")? {
            if canonical.insert(id, Recorded { sha256, source: Source::parse(&source)?, done }).is_some() {
                return Err(format!("duplicate canonical revision {id}"));
            }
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
                        (EXTRACT(EPOCH FROM executed_at) * 1000000)::bigint
                        FROM {name} ORDER BY version"
        );
        for (raw, hash, baseline, complete, executed_at_us) in
            sqlx::query_as::<_, (String, Option<String>, bool, bool, Option<i64>)>(&query)
                .fetch_all(&mut *db)
                .await
                .map_err(|_| "cannot read Atlas migration ledger")?
        {
            let id = valid_id(&raw).ok_or("Atlas ledger contains a non-canonical migration ID")?;
            if !complete {
                return Err(format!("Atlas revision {id} is incomplete, malformed or manually resolved; reconcile it before cutover"));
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
            .fetch_all(db)
            .await
            .map_err(|_| {
                "cannot read Drizzle migration ledger; verify the table and journal timestamps"
            })?
        } else {
            Vec::new()
        };
    Ok((
        ledger_exists,
        history::reconcile(files, &canonical, &atlas, &sqlx_history, &drizzle)?,
    ))
}

pub(super) async fn inspect<'a>(db: &mut PgConnection, files: &'a Files) -> Result<Report<'a>> {
    let mut tx = db
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await
        .map_err(|_| "cannot start read-only ledger snapshot")?;
    let (_, report) = history(&mut tx, files).await?;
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
    tokio::time::timeout(Duration::from_secs(600), apply_locked(db, tree, release))
        .await
        .map_err(|_| "migration run exceeded 10m; inspect the ledger before retrying".to_string())?
}

async fn lock_writer(db: &mut PgConnection) -> Result<()> {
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
    let role_safe: bool = sqlx::query_scalar(
        "SELECT NOT rolsuper AND NOT rolbypassrls FROM pg_catalog.pg_roles WHERE rolname = current_user",
    ).fetch_one(&mut *db).await.map_err(|_| "cannot verify PostgreSQL migrator role")?;
    if !role_safe {
        return Err(
            "apply requires a dedicated migrator role without SUPERUSER or BYPASSRLS".into(),
        );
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
) -> Result<(bool, Report<'a>)> {
    if let Some((target, _)) = release {
        target.check_session(db).await?;
    }
    let (ledger_exists, report) = history(db, &tree.files).await?;
    if let Some((target, expected)) = release {
        if tree.seal(target, &report)? != expected {
            return Err("native migration plan changed before apply; no writes made".into());
        }
    }
    runtime_roles::verify(db, &tree.runtime_roles).await?;
    Ok((ledger_exists, report))
}

pub(super) async fn verify_data_migrate_release(
    db: &mut PgConnection,
    tree: &SourceTree,
    target: &ReleaseTarget,
    expected: &str,
) -> Result<bool> {
    lock_writer(db).await?;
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
) -> Result<Apply<'a>> {
    let files = &tree.files;
    let roles = &tree.runtime_roles;
    lock_writer(db).await?;
    let mut tx = db
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ")
        .await
        .map_err(|_| "cannot start migration ledger transaction")?;
    let (ledger_exists, report) = checked_history(&mut tx, tree, release).await?;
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
        if checked.concurrent {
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
            let mut tx = db
                .begin()
                .await
                .map_err(|_| "cannot start migration transaction")?;
            for span in checked.spans {
                if let Some(grant) = checked.function_grants.get(&span.start) {
                    runtime_roles::apply_function_grant(&mut tx, grant).await?;
                } else {
                    execute(&mut *tx, m, &m.sql[span]).await?;
                }
            }
            sync_runtime_role_grants(
                &mut tx,
                roles,
                tree.receipt_reader,
                tree.explicit_runtime_acl,
            )
            .await?;
            record(&mut *tx, m, Source::Sylphx, true, &checked.overrides).await?;
            tx.commit().await.map_err(|_| {
                format!(
                    "cannot confirm commit for migration {}; inspect ledger before retrying",
                    m.id
                )
            })?;
        }
    }
    let (_, report) = history(db, files).await?;
    if !report.pending.is_empty() {
        return Err(
            "migration run finished with pending entries; inspect the target ledger".into(),
        );
    }
    Ok(Apply::Applied(report))
}

async fn confirm_concurrent<'e>(db: impl PgExecutor<'e>, m: &Migration) -> Result<()> {
    let updated = sqlx::query(
        "UPDATE public._sylphx_migrations SET finished_at = clock_timestamp()
                               WHERE id = $1 AND sha256 = $2 AND finished_at IS NULL",
    )
    .bind(m.id)
    .bind(&m.sha256)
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

async fn execute<'e>(db: impl PgExecutor<'e>, migration: &Migration, sql: &str) -> Result<()> {
    // Extended protocol refuses more than one command per prepared statement.
    // Emit only SQLSTATE: server detail/context may contain customer data.
    sqlx::query(sql)
        .persistent(false)
        .execute(db)
        .await
        .map_err(|err| {
            let state = err.as_database_error().and_then(|e| e.code());
            format!(
                "migration {} ({}) failed (SQLSTATE {})",
                migration.id,
                migration.file,
                state.as_deref().unwrap_or("unknown")
            )
        })?;
    Ok(())
}
