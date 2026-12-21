//! Read-only PostgreSQL migration tree validation, ledger inspection,
//! concurrent-index recovery, and deterministic Release v2 plan sealing shared
//! by the Sylphx CLI and controllers.

mod baseline;
pub mod concurrent_recovery;
mod history;
mod lint;
pub mod lock_retry;
mod postgres;
mod release;
mod runtime_roles;
mod sql;

use std::{collections::BTreeMap, fs, path::Path};

use sha2::{Digest, Sha256};

pub type Result<T> = std::result::Result<T, String>;
type Files = BTreeMap<i64, Migration>;

pub use history::{File, Report, Source};
pub use lint::Diagnostic;
pub use postgres::{connect, TakeoverKind, VerifyOutcome};
pub use release::{ReleasePlan, ReleasePlanError, ReleaseTarget, DATA_MIGRATE_PROTOCOL};
pub use runtime_roles::{grant_data_migrate_receipt_reads, ReceiptReader, RuntimeRoles};

pub struct SourceTree {
    files: Files,
    baseline_sha: Option<String>,
    runtime_roles: RuntimeRoles,
    receipt_reader: Option<ReceiptReader>,
    explicit_runtime_acl: bool,
}

struct Migration {
    id: i64,
    file: String,
    sql: String,
    sha256: String,
    legacy: baseline::Legacy,
    atlas_baseline_pin: bool,
    legacy_destructive_reason: Option<String>,
}

fn valid_id(raw: &str) -> Option<i64> {
    let id = raw.parse::<i64>().ok()?;
    (id > 0 && id.to_string() == raw).then_some(id)
}

impl SourceTree {
    /// Read each SQL file once so the checked bytes are the executed bytes.
    pub fn load(dir: &Path, baseline: Option<&Path>) -> Result<Self> {
        let invalid = |e| format!("cannot load migration directory {}: {e}", dir.display());
        let mut entries = Vec::new();
        for entry in fs::read_dir(dir).map_err(invalid)? {
            let entry = entry.map_err(invalid)?;
            let file = entry
                .file_name()
                .into_string()
                .map_err(|_| "non-UTF-8 migration filename")?;
            if file.ends_with(".sql") {
                if !entry.file_type().map_err(invalid)?.is_file() {
                    return Err(format!("migration must be a regular file: {file}"));
                }
                entries.push((file, fs::read_to_string(entry.path()).map_err(invalid)?));
            }
        }
        let baseline = baseline
            .map(fs::read)
            .transpose()
            .map_err(|_| "cannot read legacy lint baseline")?;
        Self::from_blobs(entries, baseline.as_deref())
    }

    /// Exact regular blobs of the nominated source directory.
    pub fn from_blobs(entries: Vec<(String, String)>, baseline: Option<&[u8]>) -> Result<Self> {
        let mut files = Files::new();
        for (file, sql) in entries {
            let Some(stem) = file.strip_suffix(".sql") else {
                continue;
            };
            let (name, down) = match stem.strip_suffix(".down") {
                Some(name) => (name, true),
                None => (stem.strip_suffix(".up").unwrap_or(stem), false),
            };
            let (id, slug) = name
                .split_once('_')
                .ok_or_else(|| format!("expected <id>_<name>.sql: {file}"))?;
            let id = valid_id(id)
                .ok_or_else(|| format!("invalid positive decimal migration ID: {file}"))?;
            if slug.is_empty() || file.contains(['/', '\\']) || file.chars().any(char::is_control) {
                return Err(format!("invalid migration filename: {file}"));
            }
            if down {
                continue;
            }
            let sha256 = format!("{:x}", Sha256::digest(sql.as_bytes()));
            if files
                .insert(
                    id,
                    Migration {
                        id,
                        file,
                        sql,
                        sha256,
                        legacy: baseline::Legacy::Strict,
                        atlas_baseline_pin: false,
                        legacy_destructive_reason: None,
                    },
                )
                .is_some()
            {
                return Err(format!("duplicate migration ID {id}"));
            }
        }
        if let Some(bytes) = baseline {
            baseline::verify(bytes, &mut files)?;
        }
        let baseline_sha = baseline.map(|bytes| format!("{:x}", Sha256::digest(bytes)));
        Ok(Self {
            files,
            baseline_sha,
            runtime_roles: RuntimeRoles::default(),
            receipt_reader: None,
            explicit_runtime_acl: false,
        })
    }

    /// Set the additive runtime grants for apply and bind them to release seals.
    pub fn with_runtime_roles(mut self, roles: RuntimeRoles) -> Self {
        self.runtime_roles = roles;
        self
    }

    /// Seal role identity without synthesizing broad object privileges. Object
    /// ACLs are authored as migration DDL in this mode.
    pub fn with_explicit_runtime_acl(mut self) -> Self {
        self.explicit_runtime_acl = true;
        self
    }

    /// Returns `true` when the lowest forward migration ID uses sequential numbering (`< 10_000_000`).
    pub fn has_sequential_versions(&self) -> bool {
        self.files.keys().next().is_some_and(|id| *id < 10_000_000)
    }

    /// Re-hash the supplied legacy lint baseline path to refuse drift since validation.
    pub fn verify_baseline_path(&self, path: &Path) -> Result<()> {
        let bytes = fs::read(path).map_err(|_| "cannot reread legacy lint baseline")?;
        let digest = format!("{:x}", Sha256::digest(bytes));
        if self.baseline_sha.as_ref() != Some(&digest) {
            return Err("legacy lint baseline changed after validation".into());
        }
        Ok(())
    }

    /// The already-validated forward SQL bytes bound by a Release seal.
    pub fn forward_sql(&self) -> impl Iterator<Item = (&str, &str)> {
        self.files
            .values()
            .map(|m| (m.file.as_str(), m.sql.as_str()))
    }

    /// Forward SQL files paired with their canonical numeric migration IDs.
    pub fn forward_sql_with_ids(&self) -> impl Iterator<Item = (i64, &str, &str)> {
        self.files
            .values()
            .map(|m| (m.id, m.file.as_str(), m.sql.as_str()))
    }

    pub fn lint(&self) -> Vec<Diagnostic<'_>> {
        self.files
            .values()
            .flat_map(|file| lint::admitted(file, false).diagnostics)
            .collect()
    }

    pub async fn inspect(&self, db: &mut sqlx::PgConnection) -> Result<Report<'_>> {
        postgres::inspect(db, &self.files).await
    }

    /// Inspect any active ledger (`_data_migrate._data_schema_migrations`,
    /// `public._sylphx_migrations`, `atlas_schema_revisions`, `_sqlx_migrations`,
    /// or `drizzle`) without writing anything.
    pub async fn inspect_any(&self, db: &mut sqlx::PgConnection) -> Result<Report<'_>> {
        postgres::inspect_any(db, self).await
    }

    /// Inspect which legacy ledger (if any) requires import into
    /// `_data_migrate._data_schema_migrations` for unsealed runs.
    pub async fn detect_takeover(&self, db: &mut sqlx::PgConnection) -> Result<VerifyOutcome> {
        postgres::detect_takeover(db, &self.files).await
    }

    /// Opt in to column-only receipt reads for the sealed runtime roles.
    pub fn with_receipt_reader(mut self, reader: ReceiptReader) -> Self {
        self.receipt_reader = Some(reader);
        self
    }

    /// Split contract directives (`-- sylphx:contract` / `-- migrate:phase contract`)
    /// for two-phase Expand -> Drain -> Contract releases without changing historical checksums.
    pub fn split_two_phase(&self) -> (Vec<String>, Vec<String>) {
        let mut expand = Vec::new();
        let mut contract = Vec::new();
        for m in self.files.values() {
            if is_contract_migration(&m.sql) {
                contract.push(m.file.clone());
            } else {
                expand.push(m.file.clone());
            }
        }
        (expand, contract)
    }

    /// Filter migrations strictly before or through an upper ID bound
    /// (used by disposable CI migration tests).
    pub fn retain_up_to(mut self, max_id: i64, inclusive: bool) -> Self {
        self.files
            .retain(|&id, _| if inclusive { id <= max_id } else { id < max_id });
        self
    }

    /// Retain only Expand files (`!is_contract_migration`) or only Contract
    /// files when planning one phase of a Two-Phase Release.
    pub fn retain_phase(mut self, contract_phase: bool) -> Self {
        self.files
            .retain(|_, m| is_contract_migration(&m.sql) == contract_phase);
        self
    }

    /// Compute per-file SHA-256 hex digest and file name for every forward SQL file.
    pub fn file_digests(&self) -> Vec<(i64, &str, &str)> {
        self.files
            .values()
            .map(|m| (m.id, m.file.as_str(), m.sha256.as_str()))
            .collect()
    }
}

/// Matches the repository-wide `-- sylphx:contract` line directive (ADR-2673 / Expand-Drain-Contract)
/// or `data-migrate`'s leading `-- migrate:phase contract` header directive.
pub fn is_contract_migration(sql: &str) -> bool {
    if sql
        .lines()
        .any(|line| line.trim().eq_ignore_ascii_case("-- sylphx:contract"))
    {
        return true;
    }
    for line in sql.split(['\r', '\n']) {
        let line = line.trim_ascii_start();
        if line.is_empty() {
            continue;
        }
        let Some(comment) = line.strip_prefix("--") else {
            break;
        };
        let mut words = comment.split_ascii_whitespace();
        if words.next() == Some("migrate:phase")
            && words.next() == Some("contract")
            && words.next().is_none()
        {
            return true;
        }
    }
    false
}
