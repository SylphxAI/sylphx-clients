//! Read-only PostgreSQL connection, ledger inspection, and seal verification.
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use sqlx::{
    postgres::{PgConnectOptions, PgConnection},
    Connection, Executor,
};

use crate::{
    history::{self, AtlasRevision, Recorded, Report, Source},
    valid_id, Files, Result,
};

pub(crate) mod data_migrate;
pub(crate) mod qualified;
mod takeover;

pub(crate) use takeover::{detect_takeover, inspect_any, verify_data_migrate_release_with};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TakeoverKind {
    None,
    Sha256,
    Atlas(&'static str),
    Sqlx,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyOutcome {
    pub legacy_exists: bool,
    pub kind: TakeoverKind,
    pub needs_import: bool,
    pub legacy_versions: BTreeSet<i64>,
}

#[derive(Clone, Copy)]
enum Interrupted {
    Native,
    Atlas(&'static str),
}

type History<'a> = (bool, Report<'a>, Option<(i64, Interrupted)>);
const LEDGER: &str = "public._sylphx_migrations";
const SQLX: &str = "public._sqlx_migrations";
const DRIZZLE: &str = "drizzle.__drizzle_migrations";
const ATLAS: [&str; 2] = [
    "atlas_schema_revisions.atlas_schema_revisions",
    "public.atlas_schema_revisions",
];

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
    let report = history::reconcile(files, &canonical, &atlas, &sqlx_history, &drizzle)?;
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
    Ok((ledger_exists, report, interrupted))
}

async fn verify_qualified(
    db: &mut PgConnection,
    files: &Files,
    declarations: &qualified::Declarations,
    report: &mut Report<'_>,
    interrupted: Option<(i64, Interrupted)>,
) -> Result<()> {
    for (id, d) in declarations {
        if report
            .applied
            .iter()
            .any(|file| file.file == files[id].file)
        {
            let later = report
                .applied
                .iter()
                .any(|f| f.id.parse::<i64>().is_ok_and(|n| n > *id));
            qualified::verify(db, d, later).await?;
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
    Ok(())
}

pub(crate) async fn inspect<'a>(db: &mut PgConnection, files: &'a Files) -> Result<Report<'a>> {
    let declarations = qualified::declarations(files)?;
    let mut tx = db
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await
        .map_err(|_| "cannot start read-only ledger snapshot")?;
    let (_, mut report, interrupted) =
        history_with_qualified(&mut tx, files, &declarations).await?;
    verify_qualified(&mut tx, files, &declarations, &mut report, interrupted).await?;
    tx.commit()
        .await
        .map_err(|_| "cannot close read-only ledger snapshot")?;
    Ok(report)
}
