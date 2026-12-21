//! Multi-ledger inspection, takeover detection, writer advisory lock, and
//! canonical `data-migrate` seal verification.
use std::collections::BTreeSet;

use sqlx::{Connection, PgConnection};

use super::{
    data_migrate, exists, history_with_qualified, qualified, verify_qualified, TakeoverKind,
    VerifyOutcome,
};
use crate::{
    history::{Report, Source},
    File, Files, ReceiptReader, ReleaseTarget, Result, SourceTree,
};

const LOCK: i64 = 0x7379_6c70_6878_6d67;
const ATLAS_DEFAULT_LOCK: i64 = 2_686_470_616;

// A qualified index is pending only if neither ledger records it. Merge
// verified writer receipts before checking the catalog, in the same snapshot.
async fn history_any<'a>(
    db: &mut PgConnection,
    files: &'a Files,
    declarations: &qualified::Declarations,
) -> Result<(bool, Report<'a>, BTreeSet<i64>)> {
    let (legacy_exists, mut report, interrupted) =
        history_with_qualified(db, files, declarations).await?;
    let mut receipts = BTreeSet::new();
    if exists(db, "_data_migrate._data_schema_migrations").await? {
        let mut seen: BTreeSet<i64> = report
            .applied
            .iter()
            .filter_map(|f| f.id.parse::<i64>().ok())
            .collect();
        for (id, checksum, origin, complete) in sqlx::query_as::<_, (i64, String, String, bool)>(
            "SELECT version, checksum, origin, completed FROM ONLY _data_migrate._data_schema_migrations ORDER BY version",
        )
        .fetch_all(&mut *db)
        .await
        .map_err(|_| "cannot read data-migrate history")?
        {
            if !complete {
                return Err(format!("data-migrate receipt {id} is incomplete"));
            }
            let file = files
                .get(&id)
                .ok_or_else(|| format!("data-migrate receipt {id} has no source file"))?;
            if file.sha256 != checksum {
                return Err(format!("checksum drift for applied migration {id}"));
            }
            if !receipts.insert(id) {
                return Err(format!("duplicate data-migrate receipt {id}"));
            }
            if interrupted.is_some_and(|(version, _)| version == id) {
                return Err(format!("interrupted migration {id} has a data-migrate receipt"));
            }
            if seen.insert(id) {
                let source = match origin.as_str() {
                    "native" | "sha256_takeover" => Source::Sylphx,
                    "atlas_takeover" => Source::Atlas,
                    "sqlx_takeover" => Source::Sqlx,
                    _ => return Err(format!("unknown data-migrate origin for migration {id}")),
                };
                report.applied.push(File::new(file, Some(source)));
            }
        }
        report
            .pending
            .retain(|f| f.id.parse::<i64>().is_ok_and(|id| !seen.contains(&id)));
        report
            .applied
            .sort_by_key(|f| f.id.parse::<i64>().expect("checked migration ID"));
    }
    verify_qualified(db, files, declarations, &mut report, interrupted).await?;
    Ok((legacy_exists, report, receipts))
}

pub(crate) async fn inspect_any<'a>(
    db: &mut PgConnection,
    tree: &'a SourceTree,
) -> Result<Report<'a>> {
    let declarations = qualified::declarations(&tree.files)?;
    let mut tx = db
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await
        .map_err(|_| "cannot start read-only ledger snapshot")?;
    let (_, report, _) = history_any(&mut tx, &tree.files, &declarations).await?;
    tx.commit()
        .await
        .map_err(|_| "cannot close read-only ledger snapshot")?;
    Ok(report)
}

pub(crate) async fn detect_takeover(db: &mut PgConnection, files: &Files) -> Result<VerifyOutcome> {
    let declarations = qualified::declarations(files)?;
    let mut tx = db
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await
        .map_err(|_| "cannot start read-only ledger snapshot")?;
    let (legacy_exists, report, receipts) = history_any(&mut tx, files, &declarations).await?;
    let outcome = if legacy_exists {
        let legacy_ids = data_migrate::legacy_versions(&mut tx).await?;
        VerifyOutcome {
            legacy_exists: true,
            kind: TakeoverKind::Sha256,
            needs_import: legacy_ids.iter().any(|id| !receipts.contains(id)),
            legacy_versions: legacy_ids,
        }
    } else if !report.applied.is_empty() && receipts.is_empty() {
        let kind = if exists(&mut tx, "atlas_schema_revisions.atlas_schema_revisions").await? {
            TakeoverKind::Atlas("atlas_schema_revisions.atlas_schema_revisions")
        } else if exists(&mut tx, "public.atlas_schema_revisions").await? {
            TakeoverKind::Atlas("public.atlas_schema_revisions")
        } else if exists(&mut tx, "public._sqlx_migrations").await? {
            TakeoverKind::Sqlx
        } else {
            TakeoverKind::None
        };
        VerifyOutcome {
            legacy_exists: false,
            kind,
            needs_import: kind != TakeoverKind::None,
            legacy_versions: report.takeover_versions(kind),
        }
    } else {
        VerifyOutcome {
            legacy_exists: false,
            kind: TakeoverKind::None,
            needs_import: false,
            legacy_versions: BTreeSet::new(),
        }
    };
    tx.commit()
        .await
        .map_err(|_| "cannot close read-only ledger snapshot")?;
    Ok(outcome)
}

pub(crate) async fn lock_writer(db: &mut PgConnection, allow_superuser: bool) -> Result<()> {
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
        )
        .fetch_one(&mut *db)
        .await
        .map_err(|_| "cannot verify PostgreSQL migrator role")?;
        if !role_safe {
            return Err(
                "apply requires a dedicated migrator role without SUPERUSER or BYPASSRLS".into(),
            );
        }
    }
    Ok(())
}

pub(crate) async fn verify_data_migrate_release_with(
    db: &mut PgConnection,
    tree: &SourceTree,
    target: &ReleaseTarget,
    expected: &str,
    receipt_reader: Option<ReceiptReader>,
    explicit_runtime_acl: bool,
) -> Result<VerifyOutcome> {
    lock_writer(db, false).await?;
    let (report, seal, outcome) = data_migrate::report_with(
        db,
        tree,
        target,
        &tree.runtime_roles,
        receipt_reader,
        explicit_runtime_acl,
    )
    .await?;
    let equal = seal.len() == expected.len()
        && seal
            .bytes()
            .zip(expected.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0;
    if tree.files.is_empty() {
        return Err("data-migrate plan has no forward migrations; no writes made".into());
    }
    if !equal {
        // A digest alone cannot distinguish protocol skew from changed inputs.
        return Err(format!(
            "data-migrate plan changed before apply; no writes made. Check migration inputs and ledger, then re-plan with matching planner and CLI release-seal protocol versions (CLI: {})",
            crate::release::DATA_MIGRATE_PROTOCOL
        ));
    }
    tree.release_pending(&report, explicit_runtime_acl.then_some(&tree.runtime_roles))?;
    Ok(outcome)
}
