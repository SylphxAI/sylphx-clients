//! A Release seal binds the exact source and reconciled pending set to the
//! target. The Job re-derives it under the native writer lock before DDL.
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{postgres::PgConnectOptions, PgConnection};
use url::Url;

use super::{postgres, runtime_roles, ReceiptReader, Report, Result, RuntimeRoles, SourceTree};

pub(super) const DATA_MIGRATE_PROTOCOL: &str = "sylphx-release-data-migrate-v1";

#[derive(Serialize)]
pub struct ReleaseTarget {
    host: String,
    port: u16,
    database: String,
    role: String,
    verified_network: bool,
}

fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

impl ReleaseTarget {
    /// No query overrides of host, user, database or session parameters. For
    /// a Job on a network, require the explicit direct, verified TLS URL.
    pub fn parse(url: &str) -> Result<Self> {
        Self::parse_for(url, false)
    }

    /// The data-migrate Job accepts just one extra connection input: a CA path.
    pub fn parse_for_data_migrate(url: &str) -> Result<Self> {
        Self::parse_for(url, true)
    }

    fn parse_for(url: &str, data_migrate: bool) -> Result<Self> {
        let bad = || {
            "native migration needs an explicit PostgreSQL role, database and direct verify-full URL".to_string()
        };
        let parsed = Url::parse(url).map_err(|_| bad())?;
        let host = parsed
            .host_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(bad)?;
        let database = parsed
            .path()
            .strip_prefix('/')
            .filter(|s| identifier(s))
            .ok_or_else(bad)?;
        let role = parsed.username();
        if !matches!(parsed.scheme(), "postgres" | "postgresql")
            || !identifier(role)
            || parsed.fragment().is_some()
        {
            return Err(bad());
        }
        let pairs: Vec<_> = parsed.query_pairs().collect();
        let socket = host == "localhost"
            && matches!(pairs.as_slice(), [(key, path), (ssl, mode)] if key == "host" && path.starts_with('/') && ssl == "sslmode" && mode == "disable");
        let loopback = host == "127.0.0.1"
            && matches!(pairs.as_slice(), [(ssl, mode)] if ssl == "sslmode" && mode == "disable");
        let verified_tls = matches!(pairs.as_slice(), [(ssl, mode)] if ssl == "sslmode" && mode == "verify-full")
            || data_migrate
                && matches!(pairs.as_slice(), [(ssl, mode), (ca, _)] | [(ca, _), (ssl, mode)]
                    if ssl == "sslmode" && mode == "verify-full" && ca == "sslrootcert");
        if !(socket && !data_migrate
            || loopback && !data_migrate
            || (parsed.password().is_some_and(|p| !p.is_empty()) && verified_tls))
        {
            return Err(bad());
        }
        let options = url.parse::<PgConnectOptions>().map_err(|_| bad())?;
        if options.get_port() != parsed.port().unwrap_or(5432)
            || options.get_database() != Some(database)
            || options.get_username() != role
            || options.get_socket().is_some() != socket
            || std::env::var_os("PGOPTIONS").is_some()
        {
            return Err(bad());
        }
        Ok(Self {
            host: if socket {
                pairs[0].1.to_string()
            } else {
                host.to_ascii_lowercase()
            },
            port: parsed.port().unwrap_or(5432),
            database: database.into(),
            role: role.into(),
            verified_network: verified_tls,
        })
    }

    pub fn verified_network(&self) -> bool {
        self.verified_network
    }

    pub fn matches(&self, host: &str, database: &str, role: &str) -> bool {
        self.host == host && self.database == database && self.role == role
    }

    // Mirror Identity::safe_catalog: private, migrator-owned report schema only.
    pub async fn check_session(&self, conn: &mut PgConnection) -> Result<()> {
        let safe: Option<bool> = sqlx::query_scalar(
            "SELECT current_database() = $1 AND current_user = $2 AND session_user = $2
                 AND NOT pg_is_in_recovery() AND NOT rolsuper AND NOT rolbypassrls
                 AND NOT rolcreaterole AND NOT rolcreatedb
                 AND NOT has_database_privilege(current_database(), 'CREATE')
                 AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace n WHERE n.nspname <> 'public'
                       AND CASE WHEN n.nspname = '_data_migrate' THEN n.nspowner <> r.oid
                                WHEN n.nspname = 'desk_report' THEN n.nspowner <> r.oid OR EXISTS
                                  (SELECT FROM pg_catalog.aclexplode(n.nspacl) a WHERE a.grantee = 0)
                                ELSE has_schema_privilege(r.oid, n.oid, 'CREATE') END)
               FROM pg_catalog.pg_roles r WHERE rolname = current_user",
        )
        .bind(&self.database)
        .bind(&self.role)
        .fetch_optional(conn)
        .await
        .map_err(|_| "cannot verify native migration session identity")?;
        if safe != Some(true) {
            return Err(
                "native migration target or dedicated migrator privileges do not match".into(),
            );
        }
        Ok(())
    }
}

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

    /// Plan a sealed Release using the runtime_roles, receipt_reader, and
    /// explicit_runtime_acl already attached to this `SourceTree`.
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

    // Reason: the seal must bind both the grant policy and the observed ledger in one digest.
    #[allow(
        clippy::too_many_arguments,
        reason = "the seal binds runtime access policy and legacy ledger evidence together"
    )]
    pub(super) fn seal_data_migrate(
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

    pub(super) fn release_pending(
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
                let checked = super::lint::admitted(m, true);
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

    // Read-only inspection and sealing have no DDL execution phase.
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_roles_version_and_bind_the_seal_without_changing_v1() {
        let target = ReleaseTarget {
            host: "127.0.0.1".into(),
            port: 5432,
            database: "fixture".into(),
            role: "writer".into(),
            verified_network: false,
        };
        let mut tree = SourceTree::from_blobs(
            vec![(
                "1_fixture.sql".into(),
                "CREATE TABLE fixture (id bigint);".into(),
            )],
            None,
        )
        .unwrap();
        let report = Report {
            applied: vec![],
            pending: vec![super::super::File {
                id: "1".into(),
                file: "1_fixture.sql",
                sha256: &tree.files[&1].sha256,
                source: None,
            }],
            imports: vec![],
            qualified_recovery: None,
        };
        let legacy = tree.seal(&target, &report).unwrap();
        assert_eq!(
            legacy,
            "c9ab6c8a146e5e401448e295004cd20a0ac43e3ace4a4c7b50577e8ce2c29c51"
        );
        tree.runtime_roles = super::RuntimeRoles::new(["api_runtime"]).unwrap();
        let one = tree.seal(&target, &report).unwrap();
        assert_eq!(
            one,
            "2184ecef12120b20c3d8983678a348d9de250576bf62aae2d900d64d3a49b99d"
        );
        tree.runtime_roles = super::RuntimeRoles::new(["worker_runtime", "api_runtime"]).unwrap();
        let two = tree.seal(&target, &report).unwrap();
        assert_ne!(one, two);
        tree.runtime_roles = super::RuntimeRoles::new(["api_runtime", "worker_runtime"]).unwrap();
        assert_eq!(two, tree.seal(&target, &report).unwrap());
    }

    #[test]
    fn qualified_recovery_seals_v6_for_explicit_acl_and_v7_otherwise() {
        let target = ReleaseTarget {
            host: "127.0.0.1".into(),
            port: 5432,
            database: "fixture".into(),
            role: "writer".into(),
            verified_network: false,
        };
        let tree = SourceTree::from_blobs(
            vec![(
                "20270119000000_fixture.sql".into(),
                "CREATE INDEX CONCURRENTLY idx ON public.t(id);".into(),
            )],
            None,
        )
        .unwrap();
        let sha256 = tree.files[&20270119000000].sha256.clone();
        let normal_report = Report {
            applied: vec![],
            pending: vec![super::super::File {
                id: "20270119000000".into(),
                file: "20270119000000_fixture.sql",
                sha256: &sha256,
                source: None,
            }],
            imports: vec![],
            qualified_recovery: None,
        };
        let recovery_report = Report {
            applied: vec![],
            pending: vec![super::super::File {
                id: "20270119000000".into(),
                file: "20270119000000_fixture.sql",
                sha256: &sha256,
                source: None,
            }],
            imports: vec![],
            qualified_recovery: Some((20270119000000, "native", None)),
        };
        let normal_v1 = tree.seal(&target, &normal_report).unwrap();
        let v7 = tree.seal(&target, &recovery_report).unwrap();
        assert_ne!(normal_v1, v7);
        let explicit_tree = tree.with_explicit_runtime_acl();
        let v6 = explicit_tree.seal(&target, &recovery_report).unwrap();
        assert_ne!(v6, v7);
        assert_ne!(explicit_tree.seal(&target, &normal_report).unwrap(), v6);
    }

    #[test]
    fn target_url_requires_an_unambiguous_verified_network_identity() {
        let url = "postgresql://migrator:fixture@db.example.invalid/build?sslmode=verify-full";
        let target = ReleaseTarget::parse(url).unwrap();
        assert!(target.verified_network());
        assert!(target.matches("db.example.invalid", "build", "migrator"));
        assert!(!target.matches("other.example.invalid", "build", "migrator"));
        assert!(!target.matches("db.example.invalid", "other", "migrator"));
        for invalid in [
            format!("{url}&dbname=other"),
            format!("{url}&hostaddr=127.0.0.1"),
            format!("{url}&sslmode=disable"),
            url.replace("verify-full", "require"),
        ] {
            assert!(ReleaseTarget::parse(&invalid).is_err());
        }
    }
}
