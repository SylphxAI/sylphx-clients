//! A Release seal binds the exact source and reconciled pending set to the
//! target. The Job re-derives it under the native writer lock before DDL.
mod target;

use sha2::{Digest, Sha256};
use sqlx::PgConnection;

pub use target::ReleaseTarget;

use crate::{postgres, runtime_roles, ReceiptReader, Report, Result, RuntimeRoles, SourceTree};

pub const DATA_MIGRATE_PROTOCOL: &str = "sylphx-release-data-migrate-v1";

pub struct ReleasePlan {
    pub seal: String,
    pub pending: Vec<(String, String)>,
}

/// A policy refusal is safe to project. Other planning failures (including
/// connection and ledger errors) are not a verdict on this commit.
#[derive(Debug)]
pub enum ReleasePlanError {
    LintRefused {
        reason: &'static str,
        diagnostic: String,
    },
    Planning(String),
}

impl From<String> for ReleasePlanError {
    fn from(error: String) -> Self {
        Self::Planning(error)
    }
}

impl From<ReleasePlanError> for String {
    fn from(error: ReleasePlanError) -> Self {
        match error {
            ReleasePlanError::LintRefused { diagnostic, .. } => diagnostic,
            ReleasePlanError::Planning(error) => error,
        }
    }
}

impl SourceTree {
    pub fn seal(&self, target: &ReleaseTarget, report: &Report<'_>) -> Result<String> {
        self.seal_with_runtime_roles(
            target,
            report,
            &self.runtime_roles,
            self.receipt_reader,
            self.explicit_runtime_acl,
        )
    }

    fn seal_with_runtime_roles(
        &self,
        target: &ReleaseTarget,
        report: &Report<'_>,
        roles: &RuntimeRoles,
        receipt_reader: Option<ReceiptReader>,
        explicit_runtime_acl: bool,
    ) -> Result<String> {
        let bytes =
            if let (true, Some(recovery)) = (explicit_runtime_acl, report.qualified_recovery) {
                serde_json::to_vec(&(
                    "sylphx-release-migrate-v6-qualified-recovery",
                    target,
                    &self.baseline_sha,
                    &report.applied,
                    &report.pending,
                    roles.as_slice(),
                    receipt_reader.map(ReceiptReader::columns),
                    recovery,
                ))
            } else if let Some(recovery) = report.qualified_recovery {
                serde_json::to_vec(&(
                    "sylphx-release-migrate-v7-qualified-recovery",
                    target,
                    &self.baseline_sha,
                    &report.applied,
                    &report.pending,
                    roles.as_slice(),
                    receipt_reader.map(ReceiptReader::columns),
                    recovery,
                ))
            } else if explicit_runtime_acl {
                serde_json::to_vec(&(
                    "sylphx-release-migrate-v4-explicit-acl",
                    target,
                    &self.baseline_sha,
                    &report.applied,
                    &report.pending,
                    roles.as_slice(),
                    receipt_reader.map(ReceiptReader::columns),
                ))
            } else if let Some(reader) = receipt_reader {
                if roles.is_empty() {
                    return Err("receipt-reader requires verified runtime roles".into());
                }
                serde_json::to_vec(&(
                    "sylphx-release-migrate-v3-receipt-reader",
                    target,
                    &self.baseline_sha,
                    &report.applied,
                    &report.pending,
                    roles.as_slice(),
                    reader.columns(),
                ))
            } else if roles.is_empty() {
                serde_json::to_vec(&(
                    "sylphx-release-migrate-v1",
                    target,
                    &self.baseline_sha,
                    &report.applied,
                    &report.pending,
                ))
            } else {
                serde_json::to_vec(&(
                    "sylphx-release-migrate-v2",
                    target,
                    &self.baseline_sha,
                    &report.applied,
                    &report.pending,
                    roles.as_slice(),
                ))
            }
            .map_err(|_| "cannot encode migration plan")?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }

    /// Reconcile on the authenticated target before classifying pending SQL.
    pub async fn release_plan(
        &self,
        conn: &mut PgConnection,
        target: &ReleaseTarget,
    ) -> Result<ReleasePlan> {
        self.release_plan_with_runtime_roles(conn, target, &self.runtime_roles)
            .await
            .map_err(String::from)
    }

    /// Plan against an authoritative role list without rebuilding the SQL source tree.
    pub async fn release_plan_with_runtime_roles(
        &self,
        conn: &mut PgConnection,
        target: &ReleaseTarget,
        roles: &RuntimeRoles,
    ) -> std::result::Result<ReleasePlan, ReleasePlanError> {
        self.plan_native(
            conn,
            target,
            roles,
            self.receipt_reader,
            self.explicit_runtime_acl,
        )
        .await
    }

    /// Plan the receipt-reader variant against verified serving roles.
    pub async fn release_plan_with_receipt_reader(
        &self,
        conn: &mut PgConnection,
        target: &ReleaseTarget,
        roles: &RuntimeRoles,
        reader: ReceiptReader,
    ) -> std::result::Result<ReleasePlan, ReleasePlanError> {
        self.plan_native(conn, target, roles, Some(reader), self.explicit_runtime_acl)
            .await
    }

    /// Managed Release bridge; roles authorize named ACLs without blanket grants.
    pub async fn release_plan_with_explicit_runtime_acl(
        &self,
        conn: &mut PgConnection,
        target: &ReleaseTarget,
        roles: &RuntimeRoles,
    ) -> std::result::Result<ReleasePlan, ReleasePlanError> {
        self.plan_native(conn, target, roles, None, true).await
    }

    async fn plan_native(
        &self,
        conn: &mut PgConnection,
        target: &ReleaseTarget,
        roles: &RuntimeRoles,
        receipt_reader: Option<ReceiptReader>,
        explicit_runtime_acl: bool,
    ) -> std::result::Result<ReleasePlan, ReleasePlanError> {
        if self.files.is_empty() {
            return Err("native migration source is empty".to_string().into());
        }
        target.check_session(conn).await?;
        runtime_roles::verify(conn, roles).await?;
        let report = postgres::inspect(conn, &self.files).await?;
        let pending = self.release_pending(&report, explicit_runtime_acl.then_some(roles))?;
        Ok(ReleasePlan {
            seal: self.seal_with_runtime_roles(
                target,
                &report,
                roles,
                receipt_reader,
                explicit_runtime_acl,
            )?,
            pending,
        })
    }

    /// Plan a sealed Release using the `runtime_roles`, `receipt_reader`, and
    /// `explicit_runtime_acl` already attached to this `SourceTree`.
    pub async fn release_plan_for_data_migrate_configured(
        &self,
        conn: &mut PgConnection,
        target: &ReleaseTarget,
    ) -> std::result::Result<ReleasePlan, ReleasePlanError> {
        self.release_plan_for_data_migrate_with(
            conn,
            target,
            &self.runtime_roles,
            self.receipt_reader,
            self.explicit_runtime_acl,
        )
        .await
    }

    /// Plan a sealed Release on the canonical PostgreSQL ledger (`_data_migrate`).
    pub async fn release_plan_for_data_migrate(
        &self,
        conn: &mut PgConnection,
        target: &ReleaseTarget,
        roles: &RuntimeRoles,
    ) -> std::result::Result<ReleasePlan, ReleasePlanError> {
        self.release_plan_for_data_migrate_with(
            conn,
            target,
            roles,
            self.receipt_reader,
            self.explicit_runtime_acl,
        )
        .await
    }

    /// Plan a sealed Release on `_data_migrate` with explicit command-derived
    /// receipt reader and ACL flags.
    pub async fn release_plan_for_data_migrate_with(
        &self,
        conn: &mut PgConnection,
        target: &ReleaseTarget,
        roles: &RuntimeRoles,
        receipt_reader: Option<ReceiptReader>,
        explicit_runtime_acl: bool,
    ) -> std::result::Result<ReleasePlan, ReleasePlanError> {
        if self.files.is_empty() {
            return Err("native migration source is empty".to_string().into());
        }
        if receipt_reader.is_some() && roles.is_empty() {
            return Err("receipt-reader requires verified runtime roles"
                .to_string()
                .into());
        }
        if explicit_runtime_acl && roles.is_empty() {
            return Err("--explicit-runtime-acl requires verified runtime roles"
                .to_string()
                .into());
        }
        let (report, seal, _) = postgres::data_migrate::report_with(
            conn,
            self,
            target,
            roles,
            receipt_reader,
            explicit_runtime_acl,
        )
        .await?;
        Ok(ReleasePlan {
            seal,
            pending: self.release_pending(&report, explicit_runtime_acl.then_some(roles))?,
        })
    }

    /// Revalidate the exact canonical seal without writing. The caller must retain
    /// this dedicated session (and its writer locks) through delegated execution.
    pub async fn verify_data_migrate_release(
        &self,
        db: &mut PgConnection,
        target: &ReleaseTarget,
        expected: &str,
    ) -> Result<bool> {
        let outcome = postgres::verify_data_migrate_release_with(
            db,
            self,
            target,
            expected,
            self.receipt_reader,
            self.explicit_runtime_acl,
        )
        .await?;
        Ok(outcome.legacy_exists)
    }

    /// Revalidate the canonical seal and return full takeover source metadata.
    pub async fn verify_data_migrate_release_with_takeover(
        &self,
        db: &mut PgConnection,
        target: &ReleaseTarget,
        expected: &str,
    ) -> Result<postgres::VerifyOutcome> {
        postgres::verify_data_migrate_release_with(
            db,
            self,
            target,
            expected,
            self.receipt_reader,
            self.explicit_runtime_acl,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn seal_data_migrate(
        &self,
        target: &ReleaseTarget,
        report: &Report<'_>,
        roles: &RuntimeRoles,
        receipt_reader: Option<ReceiptReader>,
        explicit_runtime_acl: bool,
        legacy_oid: Option<i64>,
        receipts: &std::collections::BTreeMap<i64, String>,
    ) -> Result<String> {
        let seal = self.seal_with_runtime_roles(
            target,
            report,
            roles,
            receipt_reader,
            explicit_runtime_acl,
        )?;
        let bytes = serde_json::to_vec(&(DATA_MIGRATE_PROTOCOL, seal, legacy_oid, receipts))
            .map_err(|_| "cannot encode data-migrate plan")?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }

    pub(crate) fn release_pending(
        &self,
        report: &Report<'_>,
        native_roles: Option<&RuntimeRoles>,
    ) -> std::result::Result<Vec<(String, String)>, ReleasePlanError> {
        // Pending SQL must pass the runner's lint before a release can roll.
        report
            .pending
            .iter()
            .map(|file| {
                let m = &self.files[&file.id.parse::<i64>().expect("checked migration ID")];
                let checked = crate::lint::admitted(m, true);
                if let Some(d) = checked.diagnostics.first() {
                    return Err(ReleasePlanError::LintRefused {
                        reason: d.rule_id,
                        diagnostic: format!(
                            "native migration lint failed: {} ({})",
                            file.file, d.rule_id
                        ),
                    });
                }
                checked
                    .require_function_grant_authority(native_roles)
                    .map_err(|reason| ReleasePlanError::LintRefused {
                        reason,
                        diagnostic: reason.into(),
                    })?;
                Ok((m.file.clone(), m.sql.clone()))
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "release_session_tests.rs"]
mod session_tests;

#[cfg(test)]
#[path = "release_tests.rs"]
mod tests;
