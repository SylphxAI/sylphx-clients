//! Opt-in, additive grants for dedicated application logins. Existing grants
//! and default ACLs remain operator-owned; do not grant PUBLIC execute on
//! SECURITY DEFINER routines intended to be private.
use sqlx::PgConnection;

use crate::Result;

/// Approved projections for managed readiness checks.
#[derive(Clone, Copy)]
pub enum ReceiptReader {
    Basic,
    WithSource,
}

impl ReceiptReader {
    pub(super) fn columns(self) -> &'static [&'static str] {
        match self {
            Self::Basic => &["id", "sha256", "finished_at"],
            Self::WithSource => &["id", "sha256", "finished_at", "source"],
        }
    }

    pub(super) fn data_migrate_columns(self) -> &'static [&'static str] {
        match self {
            Self::Basic => &["version", "checksum", "completed"],
            Self::WithSource => &["version", "checksum", "completed", "origin"],
        }
    }
}

/// Canonical runtime role list shared by the grant fence and the release seal.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RuntimeRoles(Vec<String>);

impl RuntimeRoles {
    pub fn new(roles: impl IntoIterator<Item = impl AsRef<str>>) -> Result<Self> {
        let mut names = Vec::new();
        for role in roles {
            let name = role.as_ref();
            if names.len() == 16 {
                return Err("at most 16 runtime roles are supported".into());
            }
            if !(2..=63).contains(&name.len())
                || !name.as_bytes()[0].is_ascii_lowercase()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                || name.starts_with("pg_")
                || name.starts_with("sylphx_")
                || name.ends_with("_migrator")
                || name.ends_with("_desk_ro")
                || matches!(
                    name,
                    "postgres" | "streaming_replica" | "app" | "replicator" | "public"
                )
            {
                return Err("invalid or reserved runtime role name; use 2–63 lowercase PostgreSQL identifier characters".into());
            }
            names.push(name.to_owned());
        }
        names.sort_unstable();
        if names.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err("runtime role names must be distinct".into());
        }
        Ok(Self(names))
    }

    pub fn as_slice(&self) -> &[String] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

async fn verified_grantees(db: &mut PgConnection, roles: &RuntimeRoles) -> Result<Vec<String>> {
    let grantees = sqlx::query_scalar::<_, String>(
        "SELECT pg_catalog.quote_ident(r.rolname)
           FROM pg_catalog.pg_roles r
          WHERE r.rolname::text = ANY($1)
            AND r.rolname <> current_user AND r.rolname <> session_user
            AND r.rolcanlogin
            AND NOT pg_catalog.pg_has_role(r.oid, current_user, 'MEMBER')
            AND NOT pg_catalog.has_database_privilege(r.oid, current_database(), 'CREATE')
            AND NOT pg_catalog.has_schema_privilege(r.oid, 'public', 'CREATE')
            AND NOT EXISTS (
                SELECT 1 FROM pg_catalog.pg_roles elevated
                 WHERE (elevated.rolsuper OR elevated.rolbypassrls OR elevated.rolcreaterole
                        OR elevated.rolcreatedb OR elevated.rolreplication)
                   AND pg_catalog.pg_has_role(r.oid, elevated.oid, 'MEMBER')
            )
          ORDER BY r.rolname",
    )
    .bind(roles.as_slice())
    .fetch_all(db)
    .await
    .map_err(|_| "cannot verify PostgreSQL runtime roles")?;
    if grantees.len() != roles.as_slice().len() {
        return Err("runtime role must exist, allow login and lack elevated privileges, migrator membership or CREATE access".into());
    }
    Ok(grantees)
}

pub(super) async fn verify(db: &mut PgConnection, roles: &RuntimeRoles) -> Result<()> {
    if !roles.is_empty() {
        verified_grantees(db, roles).await?;
    }
    Ok(())
}

/// Grant column-only read access to `_data_migrate._data_schema_migrations`
/// for verified release runtime roles without opening write or schema CREATE access.
pub async fn grant_data_migrate_receipt_reads(
    db: &mut PgConnection,
    roles: &RuntimeRoles,
    reader: ReceiptReader,
) -> Result<()> {
    use sqlx::{Connection, Executor};

    if roles.is_empty() {
        return Err("receipt-reader requires verified runtime roles".into());
    }
    let mut tx = db
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await
        .map_err(|_| "cannot begin receipt-reader grant transaction")?;
    let grantees = verified_grantees(&mut tx, roles).await?.join(", ");
    tx.execute(format!("GRANT USAGE ON SCHEMA _data_migrate TO {grantees}").as_str())
        .await
        .map_err(|_| "cannot grant USAGE on _data_migrate schema for receipt reads")?;
    let cols = reader.data_migrate_columns();
    tx.execute(
        format!(
            "GRANT SELECT ({}) ON TABLE _data_migrate._data_schema_migrations TO {grantees}",
            cols.join(", ")
        )
        .as_str(),
    )
    .await
    .map_err(|_| "cannot grant column SELECT on _data_migrate._data_schema_migrations")?;
    let write_leak: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM pg_catalog.pg_roles r
             WHERE r.rolname::text = ANY($1)
               AND (
                   pg_catalog.has_schema_privilege(r.oid, '_data_migrate', 'CREATE')
                   OR pg_catalog.has_table_privilege(r.oid, '_data_migrate._data_schema_migrations', 'INSERT, UPDATE, DELETE, TRUNCATE')
               )
        )",
    )
    .bind(roles.as_slice())
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| "cannot verify receipt-reader isolation privileges")?;
    if write_leak {
        return Err("runtime role unexpectedly retains write privileges on _data_migrate".into());
    }
    tx.commit()
        .await
        .map_err(|_| "cannot commit receipt-reader grant transaction")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_role_names_are_bounded_and_never_normalized_silently() {
        for invalid in [
            "",
            "a",
            "_migrator",
            "pg_foo",
            "sylphx_foo",
            "postgres",
            "streaming_replica",
            "app",
            "replicator",
            "public",
            "foo_migrator",
            "foo_desk_ro",
            "9writer",
            "A_role",
            "a-é",
            "a_role ",
            "a;role",
            r#"a"role"#,
            &"a".repeat(64),
        ] {
            assert!(
                RuntimeRoles::new([invalid]).is_err(),
                "accepted {invalid:?}"
            );
        }
        assert!(RuntimeRoles::new(["api_runtime", "api_runtime"]).is_err());
        assert!(RuntimeRoles::new((1..=16).map(|i| format!("r{i}"))).is_ok());
        assert!(RuntimeRoles::new((1..=17).map(|i| format!("r{i}"))).is_err());
        assert_eq!(
            RuntimeRoles::new([&"a".repeat(63)]).unwrap().as_slice()[0].len(),
            63
        );
        assert_eq!(
            RuntimeRoles::new(["worker_runtime", "api_runtime"])
                .unwrap()
                .as_slice(),
            ["api_runtime", "worker_runtime"]
        );
    }
}
