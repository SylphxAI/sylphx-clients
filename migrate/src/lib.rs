//! Shared PostgreSQL migration engine.
mod baseline;
mod history;
mod lint;
pub mod platform;
mod postgres;
mod runtime_roles;
mod sql;

use std::{collections::BTreeMap, fs, path::Path};

use sha2::{Digest, Sha256};

pub type Result<T> = std::result::Result<T, String>;
type Files = BTreeMap<i64, Migration>;

pub use history::{File, Report, Source};
pub use lint::Diagnostic;
pub use postgres::{connect, Apply};
pub use runtime_roles::{ReceiptReader, RuntimeRoles};

mod release;
pub use release::{ReleasePlan, ReleasePlanError, ReleaseTarget};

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

    /// The already-validated forward SQL bytes bound by a Release seal.
    pub fn forward_sql(&self) -> impl Iterator<Item = (&str, &str)> {
        self.files
            .values()
            .map(|m| (m.file.as_str(), m.sql.as_str()))
    }

    pub fn lint(&self) -> Vec<Diagnostic<'_>> {
        self.files
            .values()
            .flat_map(|file| lint::admitted(file, false).diagnostics)
            .collect()
    }

    pub async fn inspect(&self, db: &mut sqlx::PgConnection) -> Result<Report<'_>> {
        postgres::inspect(db, &self.files, self.explicit_runtime_acl).await
    }

    /// Opt in to column-only receipt reads for the sealed runtime roles.
    pub fn with_receipt_reader(mut self, reader: ReceiptReader) -> Self {
        self.receipt_reader = Some(reader);
        self
    }

    pub async fn apply(&self, db: &mut sqlx::PgConnection) -> Result<Apply<'_>> {
        if self.receipt_reader.is_some() {
            return Err("receipt-reader requires sealed native apply".into());
        }
        postgres::apply(db, self, None).await
    }

    /// Disposable CI / local test apply that optionally permits superuser roles
    /// and upper version bounds. Never exposed on sealed Release apply paths.
    pub async fn apply_ci(
        &self,
        db: &mut sqlx::PgConnection,
        allow_superuser: bool,
    ) -> Result<Apply<'_>> {
        if self.receipt_reader.is_some() {
            return Err("receipt-reader requires sealed native apply".into());
        }
        postgres::apply_ci(db, self, allow_superuser).await
    }

    /// Filter migrations strictly before or through an upper ID bound
    /// (used by disposable CI migration tests).
    pub fn retain_up_to(mut self, max_id: i64, inclusive: bool) -> Self {
        self.files
            .retain(|&id, _| if inclusive { id <= max_id } else { id < max_id });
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
