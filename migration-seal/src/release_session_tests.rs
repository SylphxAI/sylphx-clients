use super::ReleaseTarget;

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

#[test]
fn check_session_query_rejects_default_transaction_read_only_sessions() {
    let sql = ReleaseTarget::SESSION_IDENTITY_SQL;
    assert!(
        sql.contains("NOT pg_is_in_recovery()"),
        "check_session must reject standby recovery sessions: {sql}"
    );
    assert!(
        sql.contains("current_setting('default_transaction_read_only') = 'off'"),
        "check_session must fail closed when default_transaction_read_only is on: {sql}"
    );
}

#[test]
#[ignore = "postgres proof: check_session refuses default_transaction_read_only = on and succeeds inside READ ONLY snapshot when off"]
fn postgres_check_session_refuses_default_transaction_read_only() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            use sqlx::{postgres::PgConnectOptions, Connection, Executor};

            let root: PgConnectOptions = std::env::var("SYLPHX_DCP_TEST_DATABASE_URL")
                .expect("disposable PostgreSQL required")
                .parse()
                .unwrap();
            let suffix = std::process::id();
            let db = format!("seal_ro_check_{suffix}");
            let role = format!("seal_ro_mig_{suffix}");
            let mut admin = sqlx::PgConnection::connect_with(&root).await.unwrap();
            let _ = admin
                .execute(format!("DROP DATABASE IF EXISTS {db}").as_str())
                .await;
            let _ = admin
                .execute(format!("DROP ROLE IF EXISTS {role}").as_str())
                .await;
            admin
                .execute(format!("CREATE ROLE {role} LOGIN PASSWORD 'fixture'").as_str())
                .await
                .unwrap();
            admin
                .execute(format!("CREATE DATABASE {db}").as_str())
                .await
                .unwrap();
            let db_opts = root.clone().database(&db);
            let mut setup = sqlx::PgConnection::connect_with(&db_opts).await.unwrap();
            setup
                .execute(format!("GRANT CREATE ON SCHEMA public TO {role}").as_str())
                .await
                .unwrap();
            setup.close().await.unwrap();

            let url = format!("postgresql://{role}:fixture@127.0.0.1:5432/{db}?sslmode=disable");
            let target = ReleaseTarget::parse(&url).unwrap();
            let mut conn =
                sqlx::PgConnection::connect_with(&db_opts.username(&role).password("fixture"))
                    .await
                    .unwrap();

            let mut tx = conn
                .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
                .await
                .unwrap();
            target.check_session(&mut tx).await.unwrap();
            tx.commit().await.unwrap();

            conn.execute("SET default_transaction_read_only = on")
                .await
                .unwrap();
            let err = target.check_session(&mut conn).await.unwrap_err();
            assert!(
                err.contains("read-only"),
                "expected read-only refusal, got: {err}"
            );

            let mut tx = conn
                .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
                .await
                .unwrap();
            let tx_err = target.check_session(&mut tx).await.unwrap_err();
            assert!(
                tx_err.contains("read-only"),
                "expected read-only refusal inside snapshot tx, got: {tx_err}"
            );
            tx.rollback().await.unwrap();

            conn.close().await.unwrap();
            let _ = admin
                .execute(format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)").as_str())
                .await;
            let _ = admin
                .execute(format!("DROP ROLE IF EXISTS {role}").as_str())
                .await;
            admin.close().await.unwrap();
        });
}
