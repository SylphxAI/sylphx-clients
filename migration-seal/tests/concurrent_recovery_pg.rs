//! Live PostgreSQL proof for fail-closed incomplete `CREATE INDEX CONCURRENTLY` recovery.

use std::process::Command;

use sqlx::Executor;
use sylphx_migration_seal::concurrent_recovery::{
    find_single_incomplete_native_version, recover_incomplete_concurrent_index, RecoveryAction,
};

#[test]
#[ignore = "requires SYLPHX_DCP_TEST_DATABASE_URL"]
fn recovers_absent_invalid_and_valid_concurrent_index_and_refuses_non_concurrent() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
    let url =
        std::env::var("SYLPHX_DCP_TEST_DATABASE_URL").expect("set SYLPHX_DCP_TEST_DATABASE_URL");
    let mut db = sylphx_migration_seal::connect(&url).await.unwrap();

    db.execute(
        "CREATE SCHEMA IF NOT EXISTS _data_migrate;
         CREATE TABLE IF NOT EXISTS _data_migrate._data_schema_migrations (
             version BIGINT PRIMARY KEY,
             checksum TEXT NOT NULL,
             origin TEXT NOT NULL,
             completed BOOLEAN NOT NULL,
             concurrent_index_table_oid BIGINT
         );
         DROP TABLE IF EXISTS public.conc_rec_probe CASCADE;
         CREATE TABLE public.conc_rec_probe (id int PRIMARY KEY, k text);
         INSERT INTO public.conc_rec_probe (id, k) VALUES (1, 'dup'), (2, 'dup');
         DELETE FROM _data_migrate._data_schema_migrations WHERE version IN (20270204123003, 20270204123004, 20270204123005);",
    )
    .await
    .unwrap();

    let table_oid: i64 = sqlx::query_scalar(
        "SELECT oid::bigint FROM pg_catalog.pg_class WHERE oid = 'public.conc_rec_probe'::regclass",
    )
    .fetch_one(&mut db)
    .await
    .unwrap();

    let dir = std::env::temp_dir().join(format!("conc_rec_proof_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let idx_sql = "-- atlas:txmode none\n\n-- migration:concurrent-index-v1 {\"schema\":\"public\",\"table\":\"conc_rec_probe\",\"index\":\"conc_rec_probe_k_idx\",\"columns\":[\"k\"],\"lock_timeout_ms\":3000,\"statement_timeout_ms\":180000}\nCREATE INDEX CONCURRENTLY \"conc_rec_probe_k_idx\" ON \"public\".\"conc_rec_probe\" USING btree (\"k\");\n";
    let uniq_sql = "-- atlas:txmode none\nCREATE UNIQUE INDEX CONCURRENTLY \"conc_rec_probe_uniq_k_idx\" ON \"public\".\"conc_rec_probe\" (\"k\");\n";
    std::fs::write(dir.join("20270204123003_conc_rec_probe_k_idx.sql"), idx_sql).unwrap();
    std::fs::write(
        dir.join("20270204123004_non_concurrent.sql"),
        "ALTER TABLE public.conc_rec_probe ADD COLUMN IF NOT EXISTS extra text;\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("20270204123005_conc_rec_probe_uniq_k_idx.sql"),
        uniq_sql,
    )
    .unwrap();

    // Case C: absent index (standard 55P03 before build) -> clears incomplete intent row.
    sqlx::query(
        "INSERT INTO _data_migrate._data_schema_migrations (version, checksum, origin, completed, concurrent_index_table_oid)
         VALUES (20270204123003, 'deadbeef', 'native', false, $1)",
    )
    .bind(table_oid)
    .execute(&mut db)
    .await
    .unwrap();
    assert_eq!(
        find_single_incomplete_native_version(&url).await.unwrap(),
        Some(20270204123003)
    );
    let act = recover_incomplete_concurrent_index(&url, &dir, 20270204123003, || {
        Command::new("/bin/false")
    })
    .await
    .unwrap();
    assert_eq!(act, RecoveryAction::ClearedAbsentIntent);
    assert_eq!(
        find_single_incomplete_native_version(&url).await.unwrap(),
        None
    );

    // Case B: genuine PG18 invalid shell index (indisvalid = false) -> DROP INDEX CONCURRENTLY + clear intent.
    let err = db
        .execute("CREATE UNIQUE INDEX CONCURRENTLY \"conc_rec_probe_uniq_k_idx\" ON \"public\".\"conc_rec_probe\" (\"k\")")
        .await
        .expect_err("duplicate values must leave an invalid concurrent index");
    assert!(err.to_string().contains("unique"), "{err}");
    sqlx::query(
        "INSERT INTO _data_migrate._data_schema_migrations (version, checksum, origin, completed, concurrent_index_table_oid)
         VALUES (20270204123005, 'deadbeef', 'native', false, $1)",
    )
    .bind(table_oid)
    .execute(&mut db)
    .await
    .unwrap();
    let act = recover_incomplete_concurrent_index(&url, &dir, 20270204123005, || {
        Command::new("/bin/false")
    })
    .await
    .unwrap();
    assert_eq!(act, RecoveryAction::ClearedInvalidAndIntent);
    let exists_after: bool =
        sqlx::query_scalar("SELECT to_regclass('public.conc_rec_probe_uniq_k_idx') IS NOT NULL")
            .fetch_one(&mut db)
            .await
            .unwrap();
    assert!(!exists_after, "invalid index must be dropped");
    assert_eq!(
        find_single_incomplete_native_version(&url).await.unwrap(),
        None
    );

    // Case A: valid index exists -> invokes reconcile-concurrent-index command and preserves index.
    db.execute("CREATE INDEX CONCURRENTLY \"conc_rec_probe_k_idx\" ON \"public\".\"conc_rec_probe\" USING btree (\"k\")")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO _data_migrate._data_schema_migrations (version, checksum, origin, completed, concurrent_index_table_oid)
         VALUES (20270204123003, 'deadbeef', 'native', false, $1)",
    )
    .bind(table_oid)
    .execute(&mut db)
    .await
    .unwrap();
    let act = recover_incomplete_concurrent_index(&url, &dir, 20270204123003, || {
        Command::new("/bin/true")
    })
    .await
    .unwrap();
    assert_eq!(act, RecoveryAction::ReconciledValid);
    db.execute("DELETE FROM _data_migrate._data_schema_migrations WHERE version = 20270204123003")
        .await
        .unwrap();

    // Case D: non-concurrent migration -> FAIL CLOSED, ledger row untouched.
    sqlx::query(
        "INSERT INTO _data_migrate._data_schema_migrations (version, checksum, origin, completed, concurrent_index_table_oid)
         VALUES (20270204123004, 'deadbeef', 'native', false, NULL)",
    )
    .execute(&mut db)
    .await
    .unwrap();
    let refused = recover_incomplete_concurrent_index(&url, &dir, 20270204123004, || {
        Command::new("/bin/true")
    })
    .await
    .expect_err("non-concurrent migration must be refused");
    assert!(refused.contains("refusing auto-recovery"), "{refused}");
    assert_eq!(
        find_single_incomplete_native_version(&url).await.unwrap(),
        Some(20270204123004)
    );

    // Cleanup
    db.execute("DELETE FROM _data_migrate._data_schema_migrations WHERE version = 20270204123004; DROP TABLE IF EXISTS public.conc_rec_probe CASCADE;")
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    });
}
