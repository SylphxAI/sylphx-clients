use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{postgres::PgConnectOptions, Connection, Executor};

use super::*;
use crate::{Apply, ReleaseTarget, SourceTree};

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

const FIRST: &str = r#"CREATE TABLE public."Sample Rows" (tenant_id text, payload text);
ALTER TABLE public."Sample Rows" ENABLE ROW LEVEL SECURITY;
ALTER TABLE public."Sample Rows" FORCE ROW LEVEL SECURITY;
CREATE POLICY scoped_rows ON public."Sample Rows" USING (tenant_id = current_setting('fixture.part', true));
CREATE SEQUENCE public."Sample Id";
CREATE FUNCTION public.routine(integer) RETURNS integer LANGUAGE sql SECURITY INVOKER AS $$ SELECT $1 + 1 $$;
CREATE FUNCTION public.routine(text) RETURNS text LANGUAGE sql SECURITY DEFINER AS $$ SELECT $1 $$;
CREATE PROCEDURE public.proc(IN val integer) LANGUAGE sql SECURITY INVOKER AS $$ SELECT val $$;"#;
const CONCURRENT: &str =
    r#"CREATE INDEX CONCURRENTLY sample_rows_tenant ON public."Sample Rows" (tenant_id);"#;

fn source(next: Option<&str>) -> SourceTree {
    let mut blobs = vec![("1_sample.sql".into(), FIRST.into())];
    if let Some(sql) = next {
        blobs.push(("2_next.sql".into(), sql.into()));
    }
    // Current strict lint intentionally excludes explicit routines.
    // Pin only those exact MIG002 findings; there is no GRANT or REVOKE in SQL.
    let pin = serde_json::to_vec(&json!([{
        "file": "1_sample.sql",
        "sha256": format!("{:x}", Sha256::digest(FIRST.as_bytes())),
        "findings": (6..=8).map(|line| json!({"line": line, "rule_id": "MIG002"})).collect::<Vec<_>>()
    }])).unwrap();
    SourceTree::from_blobs(blobs, Some(&pin)).unwrap()
}

fn next_fixture_id() -> usize {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

struct Fixture {
    options: PgConnectOptions,
    database: String,
    writer: String,
    api: String,
    worker: String,
    admin: PgConnection,
    role_password: String,
}

impl Fixture {
    async fn new() -> Self {
        let options: PgConnectOptions = std::env::var("SYLPHX_MIGRATE_TEST_DATABASE_URL")
            .expect("set a local disposable PostgreSQL admin URL")
            .parse()
            .unwrap();
        assert!(
            options.get_socket().is_some() || options.get_host() == "127.0.0.1",
            "fixture requires a local scratch PostgreSQL cluster"
        );
        let prefix = format!("fence_{}_{}", std::process::id(), next_fixture_id());
        let database = format!("{prefix}_db");
        let writer = format!("{prefix}_writer");
        let api = format!("{prefix}_api_runtime");
        let worker = format!("{prefix}_worker_runtime");
        let mut admin = PgConnection::connect_with(&options).await.unwrap();
        // Changing usernames in SQLx keeps the original password. Use a
        // generated fixture password instead of the admin credential.
        let role_password: String = sqlx::query_scalar("SELECT pg_catalog.gen_random_uuid()::text")
            .fetch_one(&mut admin)
            .await
            .unwrap();
        for (suffix, flags) in [
            ("writer", "LOGIN"),
            ("api_runtime", "LOGIN"),
            ("worker_runtime", "LOGIN"),
            ("bypass", "LOGIN BYPASSRLS"),
            ("role_admin", "LOGIN CREATEROLE"),
            ("no_login", "NOLOGIN"),
            ("member", "LOGIN"),
            ("elevated_member", "LOGIN"),
            ("db_creator", "LOGIN"),
            ("schema_creator", "LOGIN"),
        ] {
            admin
                .execute(
                    format!("CREATE ROLE {prefix}_{suffix} {flags} PASSWORD '{role_password}'")
                        .as_str(),
                )
                .await
                .unwrap();
        }
        admin
            .execute(format!("CREATE DATABASE {database}").as_str())
            .await
            .unwrap();
        admin
            .execute(
                format!(
                    "GRANT {writer} TO {prefix}_member;
            GRANT {prefix}_bypass TO {prefix}_elevated_member;
            GRANT CREATE ON DATABASE {database} TO {prefix}_db_creator"
                )
                .as_str(),
            )
            .await
            .unwrap();
        let options = options.database(&database);
        let mut setup = PgConnection::connect_with(&options).await.unwrap();
        setup
            .execute(
                format!(
                    "GRANT CREATE ON SCHEMA public TO {writer}, {prefix}_schema_creator;
            CREATE TABLE public.foreign_owner_only (id bigint)"
                )
                .as_str(),
            )
            .await
            .unwrap();
        let fixture = Self {
            options,
            database,
            writer,
            api,
            worker,
            admin,
            role_password,
        };
        let mut writer_db = fixture.session(&fixture.writer).await;
        let writer = &fixture.writer;
        let api = &fixture.api;
        // The release writer cannot CREATE schemas. Prepare an owned table in a
        // different schema using the admin fixture connection instead.
        setup
            .execute(
                format!(
                    "CREATE SCHEMA private_fixture;
            GRANT CREATE ON SCHEMA private_fixture TO {writer};
            CREATE TABLE private_fixture.writer_only (id bigint);
            ALTER TABLE private_fixture.writer_only OWNER TO {writer};
            REVOKE CREATE ON SCHEMA private_fixture FROM {writer};
            GRANT USAGE ON SCHEMA private_fixture TO {api}"
                )
                .as_str(),
            )
            .await
            .unwrap();
        writer_db
            .execute(
                "ALTER DEFAULT PRIVILEGES REVOKE EXECUTE ON ROUTINES FROM PUBLIC;
            CREATE TABLE public.schema_migrations (id bigint)",
            )
            .await
            .unwrap();
        fixture
    }

    fn role_options(&self, role: &str) -> PgConnectOptions {
        self.options
            .clone()
            .username(role)
            .password(&self.role_password)
    }

    async fn session(&self, role: &str) -> PgConnection {
        let mut session = PgConnection::connect_with(&self.role_options(role))
            .await
            .unwrap();
        session
            .execute(
                "SET search_path = public; SET lock_timeout = '2s'; SET statement_timeout = '10s'",
            )
            .await
            .unwrap();
        session
    }

    fn target(&self) -> ReleaseTarget {
        let mut url = url::Url::parse(&format!(
            "postgresql://{}@127.0.0.1:{}/{}",
            self.writer,
            self.options.get_port(),
            self.database
        ))
        .unwrap();
        if let Some(socket) = self.options.get_socket() {
            url.set_host(Some("localhost")).unwrap();
            url.query_pairs_mut()
                .append_pair("host", socket.to_str().unwrap());
        }
        url.query_pairs_mut().append_pair("sslmode", "disable");
        ReleaseTarget::parse(url.as_str()).unwrap()
    }

    async fn finish(mut self) {
        self.admin
            .execute(format!("DROP DATABASE {} WITH (FORCE)", self.database).as_str())
            .await
            .unwrap();
        let prefix = self.database.trim_end_matches("_db");
        for suffix in [
            "writer",
            "api_runtime",
            "worker_runtime",
            "bypass",
            "role_admin",
            "no_login",
            "member",
            "elevated_member",
            "db_creator",
            "schema_creator",
        ] {
            self.admin
                .execute(format!("DROP ROLE {prefix}_{suffix}").as_str())
                .await
                .unwrap();
        }
    }
}

async fn denied(db: &mut PgConnection, sql: &str) {
    let err = db.execute(sql).await.unwrap_err();
    assert_eq!(
        err.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("42501"),
        "{sql}: {err}"
    );
}

async fn missing(db: &mut PgConnection, name: &str) -> bool {
    sqlx::query_scalar("SELECT to_regclass($1) IS NULL")
        .bind(name)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn prove_preflight(f: &Fixture) {
    let prefix = f.database.trim_end_matches("_db");
    let mut reader = f.session(&f.api).await;
    for suffix in [
        "missing",
        "writer",
        "bypass",
        "role_admin",
        "no_login",
        "member",
        "elevated_member",
        "db_creator",
        "schema_creator",
    ] {
        let roles = RuntimeRoles::new([f.api.clone(), format!("{prefix}_{suffix}")]).unwrap();
        assert!(
            source(None)
                .with_runtime_roles(roles)
                .apply(&mut f.session(&f.writer).await)
                .await
                .err()
                .unwrap()
                .contains("runtime role must exist"),
            "{suffix}"
        );
        assert!(missing(&mut reader, "public._sylphx_migrations").await);
        assert!(missing(&mut reader, r#"public."Sample Rows""#).await);
    }
    let mut writer = f.session(&f.writer).await;
    writer
        .execute(
            format!(
                "ALTER DEFAULT PRIVILEGES GRANT INSERT ON TABLES TO {}",
                f.api
            )
            .as_str(),
        )
        .await
        .unwrap();
    let roles = RuntimeRoles::new([&f.api]).unwrap();
    assert!(source(None)
        .with_runtime_roles(roles)
        .apply(&mut writer)
        .await
        .err()
        .unwrap()
        .contains("write privileges on the canonical migration ledger"));
    assert!(missing(&mut reader, "public._sylphx_migrations").await);
    writer
        .execute(
            format!(
                "ALTER DEFAULT PRIVILEGES REVOKE INSERT ON TABLES FROM {}",
                f.api
            )
            .as_str(),
        )
        .await
        .unwrap();
}

async fn prove_first_commit(f: &Fixture) {
    const FAILS: &str = "CREATE TABLE public.must_rollback (id bigint); ALTER TABLE public.missing ADD COLUMN x int;";
    let target = f.target();
    let tree = source(Some(FAILS)).with_runtime_roles(RuntimeRoles::new([&f.api]).unwrap());
    let mut writer = f.session(&f.writer).await;
    let plan = tree.release_plan(&mut writer, &target).await.unwrap();
    for roles in [
        RuntimeRoles::default(),
        RuntimeRoles::new([&f.worker]).unwrap(),
        RuntimeRoles::new([&f.api, &f.worker]).unwrap(),
    ] {
        let changed = source(Some(FAILS)).with_runtime_roles(roles);
        let mut other = f.session(&f.writer).await;
        assert!(changed
            .apply_release(&mut other, &target, &plan.seal)
            .await
            .err()
            .unwrap()
            .contains("plan changed before apply"));
        assert!(missing(&mut other, "public._sylphx_migrations").await);
    }
    // The later migration fails. The first commit must already have runtime
    // grants; no successful end-of-run reconciliation could have supplied them.
    assert!(tree
        .apply_release(&mut writer, &target, &plan.seal)
        .await
        .err()
        .unwrap()
        .contains("42P01"));
    assert!(missing(&mut writer, "public.must_rollback").await);
    let receipts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public._sylphx_migrations WHERE finished_at IS NOT NULL",
    )
    .fetch_one(&mut writer)
    .await
    .unwrap();
    assert_eq!(receipts, 1);
}

async fn prove_runtime_access(f: &Fixture) {
    let mut api = f.session(&f.api).await;
    denied(&mut api, READY_RECEIPTS).await;
    let table = r#"public."Sample Rows""#;
    api.execute(
        format!(
            "SET fixture.part = 'left'; INSERT INTO {table} VALUES ('left', 'kept');
        SET fixture.part = 'right'; INSERT INTO {table} VALUES ('right', 'hidden');
        SET fixture.part = 'left'"
        )
        .as_str(),
    )
    .await
    .unwrap();
    let actual: Vec<String> = sqlx::query_scalar(&format!("SELECT payload FROM {table}"))
        .fetch_all(&mut api)
        .await
        .unwrap();
    assert_eq!(actual, ["kept"]);
    assert_eq!(
        api.execute(format!("UPDATE {table} SET payload = 'x' WHERE tenant_id = 'right'").as_str())
            .await
            .unwrap()
            .rows_affected(),
        0
    );
    assert_eq!(
        api.execute(format!("DELETE FROM {table} WHERE tenant_id = 'right'").as_str())
            .await
            .unwrap()
            .rows_affected(),
        0
    );
    denied(
        &mut api,
        &format!("INSERT INTO {table} VALUES ('right', 'refused')"),
    )
    .await;
    denied(
        &mut api,
        &format!("UPDATE {table} SET tenant_id='right' WHERE tenant_id='left'"),
    )
    .await;
    let mut writer = f.session(&f.writer).await;
    let forced_count: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
        .fetch_one(&mut writer)
        .await
        .unwrap();
    assert_eq!(forced_count, 0, "FORCE RLS applies even to the owner");
    let next: i64 = sqlx::query_scalar(r#"SELECT nextval('public."Sample Id"')"#)
        .fetch_one(&mut api)
        .await
        .unwrap();
    assert_eq!(next, 1);
    let value: i32 = sqlx::query_scalar("SELECT public.routine(1)")
        .fetch_one(&mut api)
        .await
        .unwrap();
    assert_eq!(value, 2);
    api.execute("CALL public.proc(1)").await.unwrap();
    for sql in [
        "SELECT * FROM public._sylphx_migrations",
        "INSERT INTO public._sylphx_migrations (id) VALUES (9)",
        "UPDATE public._sylphx_migrations SET id = 8",
        "DELETE FROM public._sylphx_migrations",
        "TRUNCATE public._sylphx_migrations",
        "CREATE TABLE public.denied (id bigint)",
        "SELECT public.routine('safe'::text)",
        "SELECT * FROM public.schema_migrations",
        "SELECT * FROM public.foreign_owner_only",
        "SELECT * FROM private_fixture.writer_only",
    ] {
        denied(&mut api, sql).await;
    }
    denied(&mut api, &format!("TRUNCATE {table}")).await;
}

async fn prove_reconciliation(f: &Fixture) {
    let mut worker = f.session(&f.worker).await;
    denied(
        &mut worker,
        r#"INSERT INTO public."Sample Rows" VALUES ('left', 'worker')"#,
    )
    .await;
    // Zero pending; a new login gets DML without re-running unguarded CREATE SQL.
    for _ in 0..2 {
        let roles = RuntimeRoles::new([&f.api, &f.worker]).unwrap();
        let tree = source(None).with_runtime_roles(roles);
        let mut writer = f.session(&f.writer).await;
        let Apply::Applied(report) = tree.apply(&mut writer).await.unwrap() else {
            panic!("reconciliation linted unexpectedly")
        };
        assert_eq!(report.applied.len(), 1);
        assert!(report.pending.is_empty());
    }
    worker.execute(r#"SET fixture.part = 'left'; INSERT INTO public."Sample Rows" VALUES ('left', 'worker');"#).await.unwrap();
    let mut writer = f.session(&f.writer).await;
    // Explicit reader grants survive reconciliation; column writes do not pass
    // the effective ledger check. Keep the prior application ACLs unchanged.
    writer
        .execute(
            format!(
                "GRANT SELECT, UPDATE(file) ON public._sylphx_migrations TO {}",
                f.worker
            )
            .as_str(),
        )
        .await
        .unwrap();
    let roles = RuntimeRoles::new([&f.worker]).unwrap();
    assert!(source(None)
        .with_runtime_roles(roles)
        .apply(&mut writer)
        .await
        .err()
        .unwrap()
        .contains("write privileges on the canonical migration ledger"));
    writer
        .execute(
            format!(
                "REVOKE UPDATE(file) ON public._sylphx_migrations FROM {}",
                f.worker
            )
            .as_str(),
        )
        .await
        .unwrap();
    writer.close().await.unwrap();
    let mut writer = f.session(&f.writer).await;
    writer
        .execute(
            format!(
                r#"REVOKE INSERT ON TABLE public."Sample Rows" FROM {}"#,
                f.worker
            )
            .as_str(),
        )
        .await
        .unwrap();
    let roles = RuntimeRoles::new([&f.worker]).unwrap();
    let tree = source(Some(CONCURRENT)).with_runtime_roles(roles);
    let Apply::Applied(report) = tree.apply(&mut writer).await.unwrap() else {
        panic!("concurrent migration linted unexpectedly")
    };
    assert_eq!(report.applied.len(), 2);
    assert!(report.pending.is_empty());
    worker.execute(r#"INSERT INTO public."Sample Rows" VALUES ('left', 'after concurrent'); SELECT id FROM public._sylphx_migrations"#).await.unwrap();
}

const READY_RECEIPTS: &str = "SELECT id, sha256, finished_at::text, source
    FROM public._sylphx_migrations WHERE finished_at IS NOT NULL ORDER BY id";

async fn ready_receipts(db: &mut PgConnection) -> Vec<(i64, String, String, String)> {
    sqlx::query_as(READY_RECEIPTS).fetch_all(db).await.unwrap()
}

async fn prove_legacy_import(f: &Fixture, atlas: bool, prior_attempt: bool) {
    const FIRST_FILE: &str = "22_first.sql";
    const SECOND_FILE: &str = "23_second.sql";
    const THIRD_FILE: &str = "24_third.sql";
    const FIRST: &str = "CREATE TABLE fixture_22 (id integer);\n";
    const SECOND: &str = "CREATE TABLE fixture_23 (id integer);\n";
    const THIRD: &str = "CREATE TABLE fixture_24 (id integer);\n";
    const ATLAS_HASH: &str = "IZd5awvGcDIbyjzq6Z/dTEqEK0SXRRkZf1MfPJQoHn0=";
    let tree = |first: &str| {
        SourceTree::from_blobs(
            vec![
                (FIRST_FILE.into(), first.into()),
                (SECOND_FILE.into(), SECOND.into()),
                (THIRD_FILE.into(), THIRD.into()),
                (
                    "25_new.sql".into(),
                    "ALTER TABLE fixture_24 ADD COLUMN payload text;".into(),
                ),
            ],
            None,
        )
        .unwrap()
    };
    let mut seed = PgConnection::connect_with(&f.options).await.unwrap();
    seed.execute(format!("CREATE SCHEMA drizzle;
        CREATE TABLE drizzle.__drizzle_migrations (id serial PRIMARY KEY, hash text NOT NULL, created_at bigint);
        GRANT USAGE ON SCHEMA drizzle TO {};
        GRANT SELECT ON drizzle.__drizzle_migrations TO {}", f.writer, f.writer).as_str()).await.unwrap();
    for (when, sql) in [(1700000000000_i64, FIRST), (1700000000001, SECOND)] {
        sqlx::query("INSERT INTO drizzle.__drizzle_migrations (hash, created_at) VALUES ($1, $2)")
            .bind(format!("{:x}", Sha256::digest(sql)))
            .bind(when)
            .execute(&mut seed)
            .await
            .unwrap();
    }
    let mut writer = f.session(&f.writer).await;
    writer.execute(FIRST).await.unwrap();
    writer.execute(SECOND).await.unwrap();
    if atlas {
        // Atlas community --baseline shape; former Drizzle metadata need not
        // be readable by the dedicated migrator after the Atlas cutover.
        seed.execute(format!("REVOKE USAGE ON SCHEMA drizzle FROM {};", f.writer).as_str())
            .await
            .unwrap();
        writer.execute("CREATE TABLE public.atlas_schema_revisions (
            version text PRIMARY KEY, hash text, type bigint NOT NULL,
            applied bigint, total bigint, error text, error_stmt text, executed_at timestamptz);
            INSERT INTO public.atlas_schema_revisions VALUES ('23','',1,0,0,NULL,NULL,'2026-01-01')").await.unwrap();
        assert!(tree(FIRST)
            .inspect(&mut writer)
            .await
            .err()
            .unwrap()
            .contains("Atlas baseline has no checksum"));
        sqlx::query("INSERT INTO public.atlas_schema_revisions VALUES ('24',$1,2,1,1,NULL,NULL,'2026-01-02')")
            .bind(ATLAS_HASH).execute(&mut writer).await.unwrap();
        writer.execute(THIRD).await.unwrap();
        for (fields, reason) in [
            ("type = 6", "manually resolved"),
            ("applied = 0", "incomplete"),
            ("error = 'failure'", "incomplete"),
            ("error_stmt = 'failed statement'", "incomplete"),
        ] {
            writer
                .execute(
                    format!(
                        "UPDATE public.atlas_schema_revisions SET {fields} WHERE version = '24'"
                    )
                    .as_str(),
                )
                .await
                .unwrap();
            assert!(tree(FIRST)
                .inspect(&mut writer)
                .await
                .err()
                .unwrap()
                .contains(reason));
            // The Atlas CLI may write empty strings rather than NULL.
            writer
                .execute("UPDATE public.atlas_schema_revisions SET type = 2, applied = 1, error = '', error_stmt = '' WHERE version = '24'")
                .await
                .unwrap();
        }
    }
    let target = f.target();
    let changed = tree("CREATE TABLE divergent (id integer);");
    assert!(changed
        .release_plan(&mut writer, &target)
        .await
        .err()
        .unwrap()
        .contains(if atlas {
            "Atlas checksum drift"
        } else {
            "Drizzle checksum or journal order mismatch"
        }));
    let tree = tree(FIRST);
    if prior_attempt {
        // The pre-adoption runner committed this table before replaying SQL.
        writer
            .execute(
                "CREATE TABLE public._sylphx_migrations (
            id bigint PRIMARY KEY CHECK (id > 0),
            file text NOT NULL,
            sha256 text NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
            source text NOT NULL CHECK (source IN ('sylphx','atlas','sqlx','atlas_and_sqlx')),
            started_at timestamptz NOT NULL DEFAULT clock_timestamp(),
            finished_at timestamptz,
            destructive_overrides text[] NOT NULL DEFAULT '{}'
        )",
            )
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO public._sylphx_migrations (id, file, sha256, source, finished_at)
                     VALUES (22, $1, $2, 'sylphx', clock_timestamp())",
        )
        .bind(FIRST_FILE)
        .bind(&tree.files[&22].sha256)
        .execute(&mut writer)
        .await
        .unwrap();
        assert!(tree
            .apply(&mut writer)
            .await
            .err()
            .unwrap()
            .contains("conflicting ledger sources for migration 22"));
        assert_eq!(ready_receipts(&mut writer).await.len(), 1);
        drop(writer);
        writer = f.session(&f.writer).await;
        writer
            .execute("DELETE FROM public._sylphx_migrations")
            .await
            .unwrap();
    }
    let plan = tree.release_plan(&mut writer, &target).await.unwrap();
    assert_eq!(plan.pending.len(), if atlas { 1 } else { 2 });
    let wrong_database = format!("{}_other", f.database);
    let mut admin = PgConnection::connect_with(&f.options).await.unwrap();
    admin
        .execute(format!("CREATE DATABASE {wrong_database}").as_str())
        .await
        .unwrap();
    let mut unrelated =
        PgConnection::connect_with(&f.role_options(&f.writer).database(&wrong_database))
            .await
            .unwrap();
    assert!(tree
        .apply_release(&mut unrelated, &target, &plan.seal)
        .await
        .err()
        .unwrap()
        .contains("target or dedicated migrator privileges do not match"));
    if prior_attempt {
        assert!(ready_receipts(&mut writer).await.is_empty());
    } else {
        assert!(missing(&mut writer, "public._sylphx_migrations").await);
    }
    assert!(missing(&mut unrelated, "public._sylphx_migrations").await);
    drop(unrelated);
    admin
        .execute(format!("DROP DATABASE {wrong_database}").as_str())
        .await
        .unwrap();
    assert!(matches!(
        tree.apply_release(&mut writer, &target, &plan.seal)
            .await
            .unwrap(),
        Apply::Applied(_)
    ));
    let sources = ready_receipts(&mut writer)
        .await
        .into_iter()
        .map(|(id, _, _, origin)| (id, origin))
        .collect::<Vec<_>>();
    let prefix = if atlas { "atlas_baseline" } else { "drizzle" };
    let third = if atlas { "atlas" } else { "sylphx" };
    assert_eq!(
        sources,
        [
            (22, prefix.into()),
            (23, prefix.into()),
            (24, third.into()),
            (25, "sylphx".into())
        ]
    );
    assert!(tree
        .release_plan(&mut writer, &target)
        .await
        .unwrap()
        .pending
        .is_empty());
}

async fn prove_receipt_reader(f: &Fixture) {
    use sha2::Sha384;

    let target = f.target();
    let roles = || RuntimeRoles::new([&f.api]).unwrap();
    let tree = source(Some("CREATE TABLE public.next_payload (id bigint);"))
        .with_runtime_roles(roles())
        .with_receipt_reader(ReceiptReader::WithSource);
    let mut api = f.session(&f.api).await;
    let mut writer = f.session(&f.writer).await;
    writer.execute(FIRST).await.unwrap();
    writer.execute("CREATE TABLE public._sqlx_migrations (version bigint, checksum bytea, success boolean)")
        .await.unwrap();
    sqlx::query("INSERT INTO public._sqlx_migrations VALUES (1, $1, true)")
        .bind(Sha384::digest(FIRST).to_vec())
        .execute(&mut writer)
        .await
        .unwrap();
    let previous = source(Some("CREATE TABLE public.next_payload (id bigint);"))
        .with_runtime_roles(roles())
        .release_plan(&mut writer, &target)
        .await
        .unwrap();
    let plan = tree.release_plan(&mut writer, &target).await.unwrap();
    assert_ne!(previous.seal, plan.seal);
    assert!(source(None)
        .with_receipt_reader(ReceiptReader::WithSource)
        .release_plan(&mut writer, &target)
        .await
        .is_err());
    assert!(tree.apply(&mut writer).await.is_err());
    assert!(tree
        .apply_release(&mut writer, &target, &previous.seal)
        .await
        .is_err());
    // A default write ACL must roll back both the imported ledger and its read grant.
    drop(writer);
    let mut writer = f.session(&f.writer).await;
    writer
        .execute(
            format!(
                "ALTER DEFAULT PRIVILEGES GRANT INSERT ON TABLES TO {}",
                f.api
            )
            .as_str(),
        )
        .await
        .unwrap();
    assert!(tree
        .apply_release(&mut writer, &target, &plan.seal)
        .await
        .err()
        .unwrap()
        .contains("write privileges"));
    assert!(missing(&mut api, "public._sylphx_migrations").await);
    drop(writer);
    let mut writer = f.session(&f.writer).await;
    writer
        .execute(
            format!(
                "ALTER DEFAULT PRIVILEGES REVOKE INSERT ON TABLES FROM {};
                            CREATE TABLE public.next_payload (id bigint)",
                f.api
            )
            .as_str(),
        )
        .await
        .unwrap();
    // Force the pending SQL to fail after import so only the initial commit can supply the grant.
    assert!(tree
        .apply_release(&mut writer, &target, &plan.seal)
        .await
        .err()
        .unwrap()
        .contains("42P07"));
    let imported = ready_receipts(&mut api).await;
    assert_eq!(imported.len(), 1);
    assert_eq!((imported[0].0, imported[0].3.as_str()), (1, "sqlx"));
    assert_eq!(imported[0].1, tree.files[&1].sha256);
    drop(writer);
    let mut writer = f.session(&f.writer).await;
    writer
        .execute("DROP TABLE public.next_payload")
        .await
        .unwrap();
    // Effective column DML inherited through a different runtime login still fences apply.
    PgConnection::connect_with(&f.options)
        .await
        .unwrap()
        .execute(format!("GRANT {} TO {}", f.worker, f.api).as_str())
        .await
        .unwrap();
    writer
        .execute(
            format!(
                "GRANT UPDATE (id) ON public._sylphx_migrations TO {}",
                f.worker
            )
            .as_str(),
        )
        .await
        .unwrap();
    let plan = tree.release_plan(&mut writer, &target).await.unwrap();
    assert!(tree
        .apply_release(&mut writer, &target, &plan.seal)
        .await
        .err()
        .unwrap()
        .contains("write privileges"));
    assert!(missing(&mut api, "public.next_payload").await);
    writer
        .execute(
            format!(
                "REVOKE UPDATE (id) ON public._sylphx_migrations FROM {}",
                f.worker
            )
            .as_str(),
        )
        .await
        .unwrap();
    drop(writer);
    let mut writer = f.session(&f.writer).await;
    assert!(matches!(
        tree.apply_release(&mut writer, &target, &plan.seal)
            .await
            .unwrap(),
        Apply::Applied(_)
    ));
    let applied = ready_receipts(&mut api).await;
    assert_eq!(applied.len(), 2);
    assert_eq!((applied[1].0, applied[1].3.as_str()), (2, "sylphx"));
    assert_eq!(applied[1].1, tree.files[&2].sha256);
    denied(&mut f.session(&f.worker).await, READY_RECEIPTS).await;
    for sql in [
        "SELECT * FROM public._sylphx_migrations",
        "SELECT file FROM public._sylphx_migrations",
        "INSERT INTO public._sylphx_migrations (id) VALUES (9)",
        "UPDATE public._sylphx_migrations SET id = 9",
        "DELETE FROM public._sylphx_migrations",
        "TRUNCATE public._sylphx_migrations",
        &format!("SET ROLE {}", f.writer),
    ] {
        denied(&mut api, sql).await;
    }
    writer
        .execute(
            "INSERT INTO public._sylphx_migrations (id, file, sha256, source)
                    VALUES (3, '3_incomplete.sql', repeat('0', 64), 'sylphx')",
        )
        .await
        .unwrap();
    assert_eq!(ready_receipts(&mut api).await, applied);
}

async fn prove_basic_receipt_reader(f: &Fixture) {
    let target = f.target();
    let tree = || source(None).with_runtime_roles(RuntimeRoles::new([&f.api]).unwrap());
    let mut writer = f.session(&f.writer).await;
    let basic = tree().with_receipt_reader(ReceiptReader::Basic);
    let plan = basic.release_plan(&mut writer, &target).await.unwrap();
    let wider = tree().with_receipt_reader(ReceiptReader::WithSource);
    assert!(wider
        .apply_release(&mut writer, &target, &plan.seal)
        .await
        .err()
        .unwrap()
        .contains("plan changed"));
    assert!(missing(&mut writer, "public._sylphx_migrations").await);
    drop(writer);
    let mut writer = f.session(&f.writer).await;
    assert!(matches!(
        basic
            .apply_release(&mut writer, &target, &plan.seal)
            .await
            .unwrap(),
        Apply::Applied(_)
    ));
    let mut api = f.session(&f.api).await;
    let row = sqlx::query_as::<_, (i64, String, String)>("SELECT id, sha256, finished_at::text FROM public._sylphx_migrations WHERE finished_at IS NOT NULL")
        .fetch_one(&mut api).await.unwrap();
    assert_eq!(
        (row.0, row.1.as_str()),
        (1, basic.files[&1].sha256.as_str())
    );
    denied(&mut api, "SELECT source FROM public._sylphx_migrations").await;
}

async fn prove_scoped_static_grants(f: &Fixture) {
    let mut writer = f.session(&f.writer).await;
    let sql = format!(
        "CREATE TABLE public.scoped_items (tenant_id text, body text, immutable_version int);
         ALTER TABLE public.scoped_items ENABLE ROW LEVEL SECURITY;
         ALTER TABLE public.scoped_items FORCE ROW LEVEL SECURITY;
         CREATE POLICY scoped ON public.scoped_items USING (tenant_id = current_setting('fixture.part', true));
         GRANT SELECT, INSERT ON public.scoped_items TO {role};
         GRANT UPDATE (body) ON public.scoped_items TO {role};",
        role = f.api,
    );
    let tree = SourceTree::from_blobs(vec![("1_scoped_grants.sql".into(), sql)], None).unwrap();
    let Apply::Applied(report) = tree.apply(&mut writer).await.unwrap() else {
        panic!("scoped grants were rejected by strict lint")
    };
    assert_eq!(report.applied.len(), 1);
    assert!(report.pending.is_empty());

    let mut api = f.session(&f.api).await;
    api.execute("SET fixture.part = 'one'; INSERT INTO public.scoped_items VALUES ('one', 'before', 1);
                 SET fixture.part = 'two'; INSERT INTO public.scoped_items VALUES ('two', 'hidden', 2);
                 SET fixture.part = 'one';")
        .await.unwrap();
    assert_eq!(
        api.execute("UPDATE public.scoped_items SET body = 'after'")
            .await
            .unwrap()
            .rows_affected(),
        1
    );
    let rows: Vec<(String, String, i32)> =
        sqlx::query_as("SELECT tenant_id, body, immutable_version FROM public.scoped_items")
            .fetch_all(&mut api)
            .await
            .unwrap();
    assert_eq!(rows, [("one".into(), "after".into(), 1)]);
    denied(
        &mut api,
        "UPDATE public.scoped_items SET immutable_version = 3",
    )
    .await;
    denied(&mut api, "DELETE FROM public.scoped_items").await;
    denied(
        &mut f.session(&f.worker).await,
        "SELECT * FROM public.scoped_items",
    )
    .await;
    // Reapplication with a recorded migration neither reruns DDL nor broadens ACLs.
    let Apply::Applied(replayed) = tree.apply(&mut writer).await.unwrap() else {
        panic!("scoped grants replay was rejected")
    };
    assert!(replayed.pending.is_empty());
    denied(
        &mut api,
        "UPDATE public.scoped_items SET immutable_version = 4",
    )
    .await;
}

#[test]
#[ignore = "requires local disposable PostgreSQL admin URL: SYLPHX_MIGRATE_TEST_DATABASE_URL"]
fn postgres_explicit_runtime_acl_preserves_grants_across_redeploy() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(prove_explicit_runtime_acl());
}

async fn prove_explicit_runtime_acl() {
    let f = Fixture::new().await;
    let target = f.target();
    let roles = || RuntimeRoles::new([&f.api, &f.worker]).unwrap();
    let make = |sql: String| SourceTree::from_blobs(vec![("1_acl.sql".into(), sql)], None).unwrap();
    let forward = format!(
        "CREATE TABLE public.acl_fixture (id integer);
         GRANT SELECT ON TABLE public.acl_fixture TO {};
         CREATE FUNCTION public.acl_fixture(integer) RETURNS integer LANGUAGE sql SET search_path = pg_catalog AS 'SELECT 1';
         CREATE FUNCTION public.acl_fixture(text) RETURNS integer LANGUAGE sql SET search_path = pg_catalog AS 'SELECT 2';
         REVOKE ALL ON FUNCTION public.acl_fixture(integer) FROM PUBLIC;
         GRANT EXECUTE ON FUNCTION public.acl_fixture(integer) TO {};",
        f.api, f.worker,
    );
    let mut writer = f.session(&f.writer).await;
    let mut admin = PgConnection::connect_with(&f.options).await.unwrap();
    admin.execute(format!("CREATE FUNCTION public.unowned() RETURNS integer LANGUAGE sql AS 'SELECT 1';
        REVOKE ALL ON FUNCTION public.unowned() FROM PUBLIC;
        CREATE FUNCTION public.definer() RETURNS integer LANGUAGE sql SECURITY DEFINER AS 'SELECT 1';
        REVOKE ALL ON FUNCTION public.definer() FROM PUBLIC;
        ALTER FUNCTION public.definer() OWNER TO {};", f.writer).as_str()).await.unwrap();
    let default = make(forward.clone()).with_runtime_roles(roles());
    assert!(default
        .release_plan(&mut writer, &target)
        .await
        .err()
        .unwrap()
        .contains("explicit runtime ACL"));
    let unexpected = make(forward.replace(&format!("TO {};", f.worker), "TO not_bound;"))
        .with_explicit_runtime_acl();
    assert!(matches!(
        unexpected
            .release_plan_with_runtime_roles(&mut writer, &target, &roles())
            .await,
        Err(crate::ReleasePlanError::LintRefused { reason, .. })
            if reason.contains("authorized runtime login")
    ));
    // Existing privileged and foreign-owned functions must remain private.
    for routine in ["public.unowned()", "public.definer()"] {
        let source = make(format!("CREATE TABLE public.must_rollback (id integer); GRANT EXECUTE ON FUNCTION {routine} TO {};", f.worker))
            .with_runtime_roles(roles()).with_explicit_runtime_acl();
        let plan = source.release_plan(&mut writer, &target).await.unwrap();
        let error = source
            .apply_release(&mut writer, &target, &plan.seal)
            .await
            .err()
            .unwrap();
        assert!(error.contains("migrator-owned SECURITY INVOKER"), "{error}");
        assert!(missing(&mut writer, "public.must_rollback").await);
        writer.close().await.unwrap();
        writer = f.session(&f.writer).await;
    }
    let planner = make(forward.clone());
    let source = make(forward)
        .with_runtime_roles(roles())
        .with_explicit_runtime_acl();
    let mut api = f.session(&f.api).await;
    let mut worker = f.session(&f.worker).await;
    for pending in [1, 0] {
        let plan = planner
            .release_plan_with_explicit_runtime_acl(&mut writer, &target, &roles())
            .await
            .unwrap();
        assert_eq!(plan.pending.len(), pending);
        assert_eq!(
            source
                .release_plan(&mut writer, &target)
                .await
                .unwrap()
                .seal,
            plan.seal
        );
        assert!(
            matches!(source.apply_release(&mut writer, &target, &plan.seal).await.unwrap(), Apply::Applied(r) if r.pending.is_empty())
        );
        sqlx::query("SELECT id FROM public.acl_fixture")
            .execute(&mut api)
            .await
            .unwrap();
        denied(&mut api, "INSERT INTO public.acl_fixture VALUES (1)").await;
        denied(&mut worker, "SELECT id FROM public.acl_fixture").await;
        denied(&mut api, "SELECT public.acl_fixture(1)").await;
        denied(
            &mut worker,
            "SELECT public.acl_fixture('other overload'::text)",
        )
        .await;
        assert_eq!(
            sqlx::query_scalar::<_, i32>("SELECT public.acl_fixture(1)")
                .fetch_one(&mut worker)
                .await
                .unwrap(),
            1
        );
        writer.close().await.unwrap();
        writer = f.session(&f.writer).await;
    }
    api.close().await.unwrap();
    worker.close().await.unwrap();
    writer.close().await.unwrap();
    admin.close().await.unwrap();
    f.finish().await;
}

#[test]
#[ignore = "requires local disposable PostgreSQL admin URL: SYLPHX_MIGRATE_TEST_DATABASE_URL"]
fn postgres_closed_desk_report_owner_and_acl() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(prove_closed_desk_report_owner_and_acl());
}

async fn prove_closed_desk_report_owner_and_acl() {
    let fixture = Fixture::new().await;
    let mut setup = PgConnection::connect_with(&fixture.options).await.unwrap();
    // The test prepares a schema the owner already controls. Release identity
    // is not granted database CREATE or access to this schema by this feature.
    setup.execute(format!("CREATE SCHEMA desk_report AUTHORIZATION {}; GRANT USAGE ON SCHEMA desk_report TO {}", fixture.writer, fixture.api).as_str()).await.unwrap();
    let mut owner = fixture.session(&fixture.writer).await;
    // The blanket default in Fixture::new would mask a missing report revoke.
    owner
        .execute("ALTER DEFAULT PRIVILEGES GRANT EXECUTE ON ROUTINES TO PUBLIC")
        .await
        .unwrap();
    let report = "CREATE FUNCTION desk_report.state() RETURNS jsonb LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$ SELECT pg_catalog.jsonb_build_object('owner', current_user) $$;
REVOKE EXECUTE ON FUNCTION desk_report.state() FROM PUBLIC;";
    let tree = SourceTree::from_blobs(vec![("1_closed.sql".into(), report.into())], None).unwrap();
    assert!(
        matches!(tree.apply(&mut owner).await.unwrap(), Apply::Applied(r) if r.applied.len() == 1)
    );
    let mut reader = fixture.session(&fixture.api).await;
    denied(&mut reader, "SELECT desk_report.state()").await;
    owner
        .execute(
            format!(
                "GRANT EXECUTE ON FUNCTION desk_report.state() TO {}",
                fixture.api
            )
            .as_str(),
        )
        .await
        .unwrap();
    let result: serde_json::Value = sqlx::query_scalar("SELECT desk_report.state()")
        .fetch_one(&mut reader)
        .await
        .unwrap();
    assert_eq!(result, json!({"owner": fixture.writer}));
    assert!(
        matches!(tree.apply(&mut owner).await.unwrap(), Apply::Applied(r) if r.applied.len() == 1 && r.pending.is_empty())
    );
    owner.close().await.unwrap();
    reader.close().await.unwrap();
    setup.close().await.unwrap();
    fixture.finish().await;
}

#[test]
#[ignore = "requires local disposable PostgreSQL admin URL: SYLPHX_MIGRATE_TEST_DATABASE_URL"]
fn runtime_role_postgres_proof() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let f = Fixture::new().await;
            prove_scoped_static_grants(&f).await;
            f.finish().await;
            let f = Fixture::new().await;
            prove_preflight(&f).await;
            prove_first_commit(&f).await;
            prove_runtime_access(&f).await;
            prove_reconciliation(&f).await;
            f.finish().await;
            let f = Fixture::new().await;
            prove_receipt_reader(&f).await;
            f.finish().await;
            let f = Fixture::new().await;
            prove_basic_receipt_reader(&f).await;
            f.finish().await;
        });
}

#[test]
#[ignore = "requires local disposable PostgreSQL admin URL: SYLPHX_MIGRATE_TEST_DATABASE_URL"]
fn legacy_import_postgres_proof() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            for atlas in [false, true] {
                for prior_attempt in [false, true] {
                    let f = Fixture::new().await;
                    prove_legacy_import(&f, atlas, prior_attempt).await;
                    f.finish().await;
                }
            }
        });
}
