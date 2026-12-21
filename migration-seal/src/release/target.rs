//! Verified PostgreSQL target identity and fail-closed session checks.
use serde::Serialize;
use sqlx::{postgres::PgConnectOptions, PgConnection};
use url::Url;

use crate::Result;

#[derive(Serialize)]
pub struct ReleaseTarget {
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) database: String,
    pub(super) role: String,
    pub(super) verified_network: bool,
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
            "native migration needs an explicit PostgreSQL role, database and direct verify-full URL"
                .to_string()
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
    pub(crate) const SESSION_IDENTITY_SQL: &str =
        "SELECT current_database() = $1 AND current_user = $2 AND session_user = $2
                 AND NOT pg_is_in_recovery() AND current_setting('default_transaction_read_only') = 'off'
                 AND NOT rolsuper AND NOT rolbypassrls AND NOT rolcreaterole AND NOT rolcreatedb
                 AND NOT has_database_privilege(current_database(), 'CREATE')
                 AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace n WHERE n.nspname <> 'public'
                       AND CASE WHEN n.nspname = '_data_migrate' THEN n.nspowner <> r.oid
                                WHEN n.nspname = 'desk_report' THEN n.nspowner <> r.oid OR EXISTS
                                  (SELECT FROM pg_catalog.aclexplode(n.nspacl) a WHERE a.grantee = 0)
                                ELSE has_schema_privilege(r.oid, n.oid, 'CREATE') END),
                 current_setting('default_transaction_read_only') = 'off'
               FROM pg_catalog.pg_roles r WHERE rolname = current_user";

    pub async fn check_session(&self, conn: &mut PgConnection) -> Result<()> {
        let checked: Option<(bool, bool)> = sqlx::query_as(Self::SESSION_IDENTITY_SQL)
            .bind(&self.database)
            .bind(&self.role)
            .fetch_optional(conn)
            .await
            .map_err(|_| "cannot verify native migration session identity")?;
        match checked {
            Some((true, true)) => Ok(()),
            Some((_, false)) => Err(
                "native migration target session is read-only (default_transaction_read_only = on)"
                    .into(),
            ),
            _ => {
                Err("native migration target or dedicated migrator privileges do not match".into())
            }
        }
    }
}
