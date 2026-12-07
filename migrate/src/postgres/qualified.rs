use std::collections::BTreeMap;

use base64::{engine::general_purpose::STANDARD, Engine};
use sha2::{Digest, Sha256};
use sqlx::{postgres::PgRow, Connection, PgConnection, Row};

use super::history::IndexIdentity;
use crate::{Files, Result};
use serde::Deserialize;

const HEADER: &str = "-- atlas:txmode none\n\n";
const DECLARATION: &str = "-- migration:concurrent-index-v1 ";

/// This intentionally accepts only the SQL subset qualified by the upstream
/// migration guard, not arbitrary CREATE INDEX statements.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Declaration {
    pub schema: String,
    pub table: String,
    pub index: String,
    pub columns: Vec<String>,
    pub where_null: Option<String>,
    pub lock_timeout_ms: u32,
    pub statement_timeout_ms: u32,
}

fn quote(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= 63 && !value.chars().any(|c| c < ' ' || c == '\u{7f}')
}

impl Declaration {
    pub(super) fn sql(&self) -> String {
        let columns = self
            .columns
            .iter()
            .map(|v| quote(v))
            .collect::<Vec<_>>()
            .join(", ");
        let predicate = self
            .where_null
            .as_ref()
            .map(|v| format!(" WHERE {} IS NULL", quote(v)))
            .unwrap_or_default();
        format!(
            "CREATE INDEX CONCURRENTLY {} ON {}.{} USING btree ({columns}){predicate};",
            quote(&self.index),
            quote(&self.schema),
            quote(&self.table)
        )
    }

    pub(super) fn parse(file: &str) -> Result<Option<Self>> {
        if !file.contains("migration:concurrent-index-v1") {
            return Ok(None);
        }
        let rest = file
            .strip_prefix(HEADER)
            .ok_or("qualified index requires a detached atlas:txmode none header")?;
        let (line, sql) = rest
            .split_once('\n')
            .ok_or("qualified index declaration requires SQL")?;
        let json = line
            .strip_prefix(DECLARATION)
            .ok_or("qualified index declaration must immediately follow the header")?;
        // serde's struct visitor rejects duplicate fields, unlike a JSON map.
        let declaration: Self =
            serde_json::from_str(json).map_err(|_| "invalid concurrent-index-v1 declaration")?;
        if ![&declaration.schema, &declaration.table, &declaration.index]
            .into_iter()
            .all(|v| identifier(v))
            || declaration.columns.is_empty()
            || !declaration.columns.iter().all(|v| identifier(v))
            || !declaration
                .where_null
                .as_ref()
                .is_none_or(|v| identifier(v))
            || declaration.lock_timeout_ms == 0
            || declaration.lock_timeout_ms > 3000
            || declaration.statement_timeout_ms <= declaration.lock_timeout_ms
            || declaration.statement_timeout_ms > 240_000
        {
            return Err("unsupported concurrent-index identifiers or bounds".into());
        }
        if sql.trim() != declaration.sql() {
            return Err(
                "qualified file must contain exactly the declared concurrent CREATE".into(),
            );
        }
        Ok(Some(declaration))
    }
}

pub(super) type Declarations = BTreeMap<i64, Declaration>;

pub(super) fn declarations(files: &Files, explicit: bool) -> Result<Declarations> {
    if !explicit {
        return Ok(BTreeMap::new());
    }
    files
        .values()
        .filter_map(|m| {
            Declaration::parse(&m.sql)
                .map(|d| d.map(|d| (m.id, d)))
                .map_err(|e| format!("invalid qualified migration {}: {e}", m.file))
                .transpose()
        })
        .collect()
}

/// The exact Atlas directory hash (not the native per-file SHA-256, nor atlas.sum
/// supplied by the caller). Do not guess a hash for a different directory.
fn atlas_hash(files: &Files, id: i64) -> Result<String> {
    let mut prefix = files
        .values()
        .filter(|m| m.file <= files[&id].file)
        .collect::<Vec<_>>();
    prefix.sort_by_key(|m| &m.file);
    let mut digest = Sha256::new();
    for m in prefix {
        if m.sql
            .lines()
            .any(|line| line.trim() == "-- atlas:sum ignore")
        {
            return Err("checksum-ignored migration in qualified Atlas prefix".into());
        }
        digest.update(m.file.as_bytes());
        digest.update(m.sql.as_bytes());
    }
    Ok(STANDARD.encode(digest.finalize()))
}

pub(super) async fn interrupted_atlas(
    db: &mut PgConnection,
    ledger: &str,
    files: &Files,
    id: i64,
    raw: &str,
    d: &Declaration,
) -> Result<()> {
    let row = sqlx::query(&format!(
        "SELECT hash, applied::bigint AS applied, total::bigint AS total,
        type::bigint AS type, partial_hashes::text AS partial_hashes, error, error_stmt
        FROM {ledger} WHERE version = $1"
    ))
    .bind(raw)
    .fetch_one(db)
    .await
    .map_err(|_| "cannot read exact interrupted Atlas revision")?;
    let partial = row
        .try_get::<Option<String>, _>("partial_hashes")
        .map_err(|_| "cannot read Atlas partial hashes")?;
    let empty = partial.as_deref().is_none_or(|value| {
        serde_json::from_str::<Option<Vec<String>>>(value)
            .is_ok_and(|hashes| hashes.is_none_or(|v| v.is_empty()))
    });
    let expected_hash = atlas_hash(files, id)?;
    if row.try_get::<String, _>("hash").ok().as_deref() != Some(&expected_hash)
        || row.try_get::<i64, _>("applied").ok() != Some(0)
        || row.try_get::<i64, _>("total").ok() != Some(1)
        || row.try_get::<i64, _>("type").ok() != Some(2)
        || !empty
        || !row
            .try_get::<String, _>("error")
            .is_ok_and(|s| !s.is_empty())
        || row.try_get::<String, _>("error_stmt").ok().as_deref() != Some(d.sql().as_str())
    {
        return Err(format!(
            "qualified Atlas revision {id} lacks exact interrupted statement evidence"
        ));
    }
    Ok(())
}

async fn catalog(connection: &mut PgConnection, d: &Declaration) -> Result<Option<PgRow>> {
    // PostgreSQL %I quotes only identifiers that require it, just like its
    // pg_catalog.pg_get_expr deparser: deleted_at stays bare; mixed-case names stay quoted.
    // Compare those canonical spellings, not our always-quoted CREATE source.
    sqlx::query(r#"
SELECT t.oid::bigint AS table_oid, idx.oid::bigint AS index_oid, i.indisvalid, i.indisready, i.indislive, i.indisunique, i.indisprimary, i.indisexclusion,
       idx.relkind = 'i' AND t.relkind = 'r' AND idx.reloptions IS NULL AND ns.nspname = $1 AND t.relname = $2 AND am.amname = 'btree' AND i.indexprs IS NULL
       AND i.indnkeyatts = pg_catalog.cardinality($4::text[]) AND i.indnatts = i.indnkeyatts
       AND ARRAY(SELECT a.attname::text FROM pg_catalog.unnest(i.indkey) WITH ORDINALITY k(attnum, ord)
                 JOIN pg_catalog.pg_attribute a ON a.attrelid = t.oid AND a.attnum = k.attnum ORDER BY ord) = $4
       AND NOT EXISTS(SELECT 1 FROM pg_catalog.unnest(i.indoption) v WHERE v <> 0)
       AND NOT EXISTS(SELECT 1 FROM pg_catalog.unnest(i.indclass) WITH ORDINALITY o(opclass, ord)
                      JOIN pg_catalog.pg_opclass c ON c.oid = o.opclass WHERE NOT c.opcdefault)
       AND NOT EXISTS(SELECT 1 FROM pg_catalog.unnest(i.indcollation) WITH ORDINALITY c(collation_oid, ord)
                      JOIN pg_catalog.unnest(i.indkey) WITH ORDINALITY k(attnum, ord) USING (ord)
                      JOIN pg_catalog.pg_attribute a ON a.attrelid = t.oid AND a.attnum = k.attnum WHERE c.collation_oid <> a.attcollation)
       AND CASE WHEN $5::text IS NULL THEN i.indpred IS NULL
                ELSE pg_catalog.pg_get_expr(i.indpred, i.indrelid) = pg_catalog.format('(%I IS NULL)', $5::text) END AS matches,
       EXISTS(SELECT 1 FROM pg_catalog.pg_constraint c WHERE c.conindid = idx.oid) AS constrained,
       EXISTS(SELECT 1 FROM pg_catalog.pg_depend dep
              WHERE (dep.refclassid = 'pg_catalog.pg_class'::regclass AND dep.refobjid = idx.oid)
                 OR (dep.classid = 'pg_catalog.pg_class'::regclass AND dep.objid = idx.oid
                     AND dep.deptype IN ('i', 'e', 'P', 'S'))) AS dependent,
       EXISTS(SELECT 1 FROM pg_catalog.pg_stat_progress_create_index p WHERE p.index_relid = idx.oid OR p.relid = t.oid) AS active,
       EXISTS(SELECT 1 FROM pg_catalog.pg_locks l WHERE l.relation IN (idx.oid, t.oid) AND l.pid IS DISTINCT FROM pg_catalog.pg_backend_pid() AND l.mode IN ('ShareUpdateExclusiveLock', 'ShareLock', 'ShareRowExclusiveLock', 'ExclusiveLock', 'AccessExclusiveLock')) AS locked
FROM pg_catalog.pg_class idx JOIN pg_catalog.pg_namespace ins ON ins.oid = idx.relnamespace
LEFT JOIN pg_catalog.pg_index i ON i.indexrelid = idx.oid
LEFT JOIN pg_catalog.pg_class t ON t.oid = i.indrelid LEFT JOIN pg_catalog.pg_namespace ns ON ns.oid = t.relnamespace
LEFT JOIN pg_catalog.pg_am am ON am.oid = idx.relam
WHERE ins.nspname = $1 AND idx.relname = $3
"#).bind(&d.schema).bind(&d.table).bind(&d.index).bind(&d.columns).bind(&d.where_null).fetch_optional(connection).await.map_err(|_| "cannot inspect qualified index catalog".to_owned())
}

fn flags(row: &PgRow, keys: &[&str], value: bool) -> bool {
    keys.iter()
        .all(|key| row.try_get::<bool, _>(*key).ok() == Some(value))
}

fn matches(row: &PgRow) -> bool {
    flags(row, &["matches", "indislive"], true)
        && flags(
            row,
            &[
                "indisunique",
                "indisprimary",
                "indisexclusion",
                "constrained",
                "dependent",
            ],
            false,
        )
}

pub(super) async fn verify(db: &mut PgConnection, d: &Declaration) -> Result<()> {
    if catalog(db, d)
        .await?
        .is_some_and(|row| matches(&row) && flags(&row, &["indisvalid", "indisready"], true))
    {
        Ok(())
    } else {
        Err(format!(
            "qualified index {} is missing, mismatched, or not valid and ready",
            d.index
        ))
    }
}

/// Identify the particular invalid object eligible for exactly one drop.
pub(super) async fn pending(
    db: &mut PgConnection,
    d: &Declaration,
    interrupted: bool,
) -> Result<Option<IndexIdentity>> {
    let Some(row) = catalog(db, d).await? else {
        return Ok(None);
    };
    if !flags(&row, &["indisvalid"], false) {
        return Err(format!(
            "valid or conflicting object {} with pending qualified migration is preserved",
            d.index
        ));
    }
    if !interrupted || !matches(&row) || !flags(&row, &["active", "locked"], false) {
        return Err(format!("invalid index {} lacks exact interrupted evidence, differs from declaration, has dependencies or is active; preserved", d.index));
    }
    let table_oid = row
        .try_get("table_oid")
        .map_err(|_| "cannot read qualified table OID")?;
    let index_oid = row
        .try_get("index_oid")
        .map_err(|_| "cannot read qualified index OID")?;
    Ok(Some(IndexIdentity {
        table_oid,
        index_oid,
    }))
}

async fn session_timeouts(db: &mut PgConnection, lock: &str, statement: &str) -> Result<()> {
    sqlx::query("SELECT pg_catalog.set_config('lock_timeout', $1, false), pg_catalog.set_config('statement_timeout', $2, false)")
        .bind(lock).bind(statement).execute(db).await.map(|_| ()).map_err(|_| "cannot set qualified migration timeouts".into())
}

pub(super) async fn drop_invalid(
    db: &mut PgConnection,
    d: &Declaration,
    expected: IndexIdentity,
) -> Result<()> {
    // Use a fresh snapshot after locking, not the ledger transaction's snapshot.
    let mut tx = db
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await
        .map_err(|_| "cannot start qualified invalid-index cleanup")?;
    let attempt = async {
        sqlx::query(&format!(
            "LOCK TABLE ONLY {}.{} IN ACCESS EXCLUSIVE MODE NOWAIT",
            quote(&d.schema),
            quote(&d.table)
        ))
        .execute(&mut *tx)
        .await
        .map_err(|error| {
            let code = error.as_database_error().and_then(|e| e.code());
            format!(
                "cannot lock qualified index table NOWAIT (SQLSTATE {}); preserved",
                code.as_deref().unwrap_or("unknown")
            )
        })?;
        let locked: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_locks
              WHERE locktype = 'relation' AND relation::bigint = $1 AND granted
                AND pid = pg_catalog.pg_backend_pid() AND mode = 'AccessExclusiveLock')",
        )
        .bind(expected.table_oid)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| "cannot confirm qualified table lock")?;
        if !locked || pending(&mut tx, d, true).await? != Some(expected) {
            return Err(
                "qualified table or index identity changed before cleanup; preserved".into(),
            );
        }
        sqlx::query(&format!(
            "DROP INDEX {}.{} RESTRICT",
            quote(&d.schema),
            quote(&d.index)
        ))
        .execute(&mut *tx)
        .await
        .map_err(|_| "bounded qualified invalid-index cleanup failed; preserved")?;
        // Index-only rename can race even with the parent locked. If DROP
        // resolved a different object, the expected OID remains: roll back.
        let remains: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_class WHERE oid::bigint = $1)",
        )
        .bind(expected.index_oid)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| "cannot confirm dropped qualified index identity")?;
        if remains {
            return Err("qualified index identity changed during cleanup; preserved".into());
        }
        Ok(())
    }
    .await;
    if let Err(error) = attempt {
        tx.rollback()
            .await
            .map_err(|_| "cannot confirm rollback of qualified cleanup")?;
        return Err(error);
    }
    tx.commit()
        .await
        .map_err(|_| "cannot confirm qualified invalid-index cleanup commit".into())
}

pub(super) async fn build(
    db: &mut PgConnection,
    d: &Declaration,
    expected: Option<IndexIdentity>,
) -> Result<()> {
    let (lock, statement): (String, String) = sqlx::query_as("SELECT pg_catalog.current_setting('lock_timeout'), pg_catalog.current_setting('statement_timeout')")
        .fetch_one(&mut *db).await.map_err(|_| "cannot read qualified migration timeouts")?;
    // Keep the AccessExclusiveLock interval short even if catalog/DDL stalls.
    let attempt = async {
        if let Some(expected) = expected {
            let short = format!("{}ms", d.lock_timeout_ms);
            session_timeouts(db, &short, &short).await?;
            drop_invalid(db, d, expected).await?;
        } else {
            pending(db, d, false).await?;
        }
        // CREATE has no IF NOT EXISTS: a post-cleanup collision is an error,
        // never permission to drop again or bless somebody else's index.
        session_timeouts(
            db,
            &format!("{}ms", d.lock_timeout_ms),
            &format!("{}ms", d.statement_timeout_ms),
        )
        .await?;
        sqlx::query(&d.sql())
            .execute(&mut *db)
            .await
            .map_err(|error| {
                let code = error.as_database_error().and_then(|e| e.code());
                format!(
                    "bounded qualified CREATE INDEX failed (SQLSTATE {})",
                    code.as_deref().unwrap_or("unknown")
                )
            })?;
        Ok(())
    }
    .await;
    session_timeouts(db, &lock, &statement).await?;
    attempt
}

#[cfg(test)]
mod tests {
    use super::*;
    const JSON: &str = r#"{"schema":"public","table":"events","index":"events_owner_idx","columns":["owner_id"],"where_null":"deleted_at","lock_timeout_ms":3000,"statement_timeout_ms":240000}"#;
    const SQL: &str = "CREATE INDEX CONCURRENTLY \"events_owner_idx\" ON \"public\".\"events\" USING btree (\"owner_id\") WHERE \"deleted_at\" IS NULL;";
    fn file(json: &str, sql: &str) -> String {
        format!("{HEADER}{DECLARATION}{json}\n{sql}\n")
    }

    #[test]
    fn accepts_exact_guard_contract() {
        let d = Declaration::parse(&file(JSON, SQL)).unwrap().unwrap();
        assert_eq!(d.sql(), SQL);
        assert_eq!(quote("odd\"name"), "\"odd\"\"name\"");
    }
    #[test]
    fn refuses_unqualified_and_amplified_shapes() {
        for text in [
            file(JSON, &format!("{SQL}\nSELECT 1;")),
            file(
                JSON,
                &SQL.replace("INDEX CONCURRENTLY", "UNIQUE INDEX CONCURRENTLY"),
            ),
            file(&JSON.replace("3000", "3001"), SQL),
            file(
                &JSON.replace("\"schema\":", "\"schema\":\"other\",\"schema\":"),
                SQL,
            ),
            file(
                &JSON.replace("\"columns\":", "\"extra\":1,\"columns\":"),
                SQL,
            ),
            file(JSON, SQL).replacen("\n\n", "\n", 1),
        ] {
            assert!(Declaration::parse(&text).is_err(), "{text}");
        }
    }
}
