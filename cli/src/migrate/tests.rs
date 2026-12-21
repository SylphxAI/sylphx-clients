use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{postgres::PgConnectOptions, Connection, Executor, PgConnection};

fn pin(sql: &str, findings: &[(usize, &str)], autocommit: bool) -> Vec<u8> {
    serde_json::to_vec(&json!([{
        "file": "1_legacy_index.sql",
        "sha256": format!("{:x}", Sha256::digest(sql.as_bytes())),
        "findings": findings.iter().map(|(line,rule_id)| json!({"line":line,"rule_id":rule_id})).collect::<Vec<_>>(),
        "justification": "Fixture for immutable Atlas-era SQL",
        "autocommit": autocommit,
    }])).unwrap()
}

#[tokio::test]
async fn apply_refuses_a_single_byte_of_baseline_drift_before_url_parsing() {
    let dir =
        std::env::temp_dir().join(format!("sylphx-baseline-preflight-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let baseline = dir.join("legacy.json");
    let source = "CREATE INDEX CONCURRENTLY i ON t (x);\nRESET lock_timeout;";
    std::fs::write(
        &baseline,
        pin(source, &[(1, "MIG107"), (2, "MIG002")], true),
    )
    .unwrap();
    std::fs::write(dir.join("1_legacy_index.sql"), source.replace("(x)", "(y)")).unwrap();
    let args = super::command()
        .try_get_matches_from([
            "migrate",
            "apply",
            "--dir",
            dir.to_str().unwrap(),
            "--legacy-lint-baseline",
            baseline.to_str().unwrap(),
        ])
        .unwrap();
    let result = super::run(&args).await;
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(matches!(result, Err(crate::Failure::Usage(e)) if e.contains("checksum drift")));
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL admin URL and data-migrate: SYLPHX_MIGRATE_TEST_DATABASE_URL"]
async fn data_migrate_concurrent_index_postgres_proof() {
    let admin_raw =
        std::env::var("SYLPHX_MIGRATE_TEST_DATABASE_URL").expect("disposable admin URL required");
    let project: PgConnectOptions = admin_raw.parse().unwrap();
    let mut admin = PgConnection::connect_with(&project).await.unwrap();
    let role = format!("dm_conc_{}", std::process::id());
    admin
        .execute(
            format!("CREATE ROLE {role} LOGIN NOSUPERUSER NOBYPASSRLS PASSWORD 'fixture-only'")
                .as_str(),
        )
        .await
        .unwrap();
    let db = format!("{role}_db");
    admin
        .execute(format!("CREATE DATABASE {db} OWNER {role}").as_str())
        .await
        .unwrap();
    let mut parsed = url::Url::parse(&admin_raw).unwrap();
    parsed.set_username(&role).unwrap();
    parsed.set_password(Some("fixture-only")).unwrap();
    parsed.set_path(&format!("/{db}"));
    let url = parsed.to_string();
    let mut session = sylphx_migration_seal::connect(&url).await.unwrap();
    session
        .execute("CREATE TABLE public.t (id bigserial PRIMARY KEY, x int);")
        .await
        .unwrap();
    session.close().await.unwrap();

    let dir = std::env::temp_dir().join(format!("sylphx-dm-conc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sql = r#"-- atlas:txmode none

-- migration:concurrent-index-v1 {"schema":"public","table":"t","index":"idx_t_x","columns":["x"],"lock_timeout_ms":3000,"statement_timeout_ms":180000}
CREATE INDEX CONCURRENTLY "idx_t_x" ON "public"."t" USING btree ("x");
"#;
    std::fs::write(dir.join("20270101000001_idx.sql"), sql).unwrap();
    unsafe {
        std::env::set_var("DATABASE_URL", &url);
    }
    let args = super::command()
        .try_get_matches_from(["migrate", "apply", "--dir", dir.to_str().unwrap()])
        .unwrap();
    // Both post-apply inspection and takeover detection on rerun must see
    // the writer receipt before treating a valid index as a pending conflict.
    super::run(&args).await.unwrap();
    let report = super::run(&args).await;
    let _ = std::fs::remove_dir_all(&dir);
    assert!(report.is_ok(), "data-migrate apply failed: {report:?}");

    let mut check = sylphx_migration_seal::connect(&url).await.unwrap();
    let valid: bool = sqlx::query_scalar(
        "SELECT indisvalid FROM pg_index WHERE indexrelid = 'public.idx_t_x'::regclass",
    )
    .fetch_one(&mut check)
    .await
    .unwrap();
    assert!(valid);
    check.execute("DROP INDEX public.idx_t_x").await.unwrap();
    let tree = sylphx_migration_seal::SourceTree::from_blobs(
        vec![("20270101000001_idx.sql".into(), sql.into())],
        None,
    )
    .unwrap();
    assert!(tree
        .detect_takeover(&mut check)
        .await
        .unwrap_err()
        .contains("missing"));
    check.close().await.unwrap();
    admin
        .execute(format!("DROP DATABASE {db} WITH (FORCE)").as_str())
        .await
        .unwrap();
    admin
        .execute(format!("DROP ROLE {role}").as_str())
        .await
        .unwrap();
}

#[test]
fn runtime_role_flags_are_repeatable_and_override_the_environment() {
    for action in [vec!["apply"], vec!["plan", "--release"]] {
        let mut argv = vec!["migrate"];
        argv.extend(action);
        let matches = super::command().try_get_matches_from(&argv).unwrap();
        let (_, args) = matches.subcommand().unwrap();
        assert!(super::runtime_roles(args, None).unwrap().is_empty());
        let env_roles =
            super::runtime_roles(args, Some("worker_runtime,api_runtime".into())).unwrap();
        assert_eq!(env_roles.as_slice(), ["api_runtime", "worker_runtime"]);
        for malformed in [
            "",
            "api_runtime,",
            "api_runtime, api_runtime",
            "pg_reserved",
        ] {
            assert!(super::runtime_roles(args, Some(malformed.into())).is_err());
        }

        argv.extend([
            "--grant-runtime-role",
            "worker_runtime",
            "--grant-runtime-role",
            "api_runtime",
        ]);
        let matches = super::command().try_get_matches_from(argv).unwrap();
        let (_, args) = matches.subcommand().unwrap();
        let roles = super::runtime_roles(args, Some("pg_ignored".into())).unwrap();
        assert_eq!(roles.as_slice(), env_roles.as_slice());
    }
    for action in ["plan", "status", "lint"] {
        assert!(super::command()
            .try_get_matches_from(["migrate", action, "--grant-runtime-role", "api_runtime"])
            .is_err());
    }
}
