use super::*;

const ADMIN: &str = "postgresql://postgres@127.0.0.1:15432/postgres?sslmode=disable";
const VERSION: &str = "20270111060820";

async fn run(db: &mut PgConnection, sql: &str) {
    db.execute(sql).await.unwrap();
}

async fn oid(db: &mut PgConnection, index: &str) -> (i64, bool, bool) {
    sqlx::query_as("SELECT indexrelid::bigint, indisvalid, indisready FROM pg_index WHERE indexrelid = to_regclass($1)")
        .bind(format!("public.{index}")).fetch_one(db).await.unwrap()
}

async fn state(db: &mut PgConnection) -> (String, bool) {
    sqlx::query_as(
        "SELECT source, finished_at IS NOT NULL FROM public._sylphx_migrations WHERE id = $1",
    )
    .bind(VERSION.parse::<i64>().unwrap())
    .fetch_one(db)
    .await
    .unwrap()
}

// Compare every field and the tuple identity, not just the surviving row count.
async fn atlas_row(db: &mut PgConnection) -> (String, String, String) {
    sqlx::query_as(
        "SELECT to_jsonb(r)::text, xmin::text, ctid::text FROM public.atlas_schema_revisions r",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

async fn cancel_waiting_create(db: &mut PgConnection, table: &str) {
    let pid: i32 = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if let Some(pid) = sqlx::query_scalar("SELECT pid FROM pg_stat_progress_create_index WHERE relid = to_regclass($1) AND phase = 'waiting for writers before build'")
                .bind(format!("public.{table}")).fetch_optional(&mut *db).await.unwrap() {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("concurrent CREATE must reach the PostgreSQL writer wait phase");
    let cancelled: bool = sqlx::query_scalar("SELECT pg_cancel_backend($1)")
        .bind(pid)
        .fetch_one(db)
        .await
        .unwrap();
    assert!(cancelled);
}

fn spawn_cancellation(table: String) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut observer = connect(ADMIN).await.unwrap();
        cancel_waiting_create(&mut observer, &table).await;
    })
}

async fn plan(tree: &SourceTree, url: &str, target: &ReleaseTarget) -> Result<String> {
    let mut db = connect(url).await?;
    Ok(tree
        .release_plan_with_explicit_runtime_acl(&mut db, target, &Default::default())
        .await?
        .seal)
}

async fn apply(tree: &SourceTree, url: &str, target: &ReleaseTarget, seal: &str) -> Result<()> {
    let mut db = connect(url).await?;
    match tree.apply_release(&mut db, target, seal).await? {
        Apply::Applied(report) => assert!(report.pending.is_empty()),
        Apply::LintFailed(diagnostics) => panic!("lint failed: {diagnostics:?}"),
    }
    Ok(())
}

#[test]
fn workflows_immutable_files_match_exact_qualification() {
    for (name, index) in [
        (
            "20270111060820_schedule_view_lookup_indexes.sql",
            "dead_letters_tick_source_latest_idx",
        ),
        (
            "20270111060821_schedule_auto_pause_index.sql",
            "operations_schedule_auto_pause_idx",
        ),
    ] {
        let sql = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../services/workflows/migrations")
                .join(name),
        )
        .unwrap();
        let d = qualified::Declaration::parse(&sql).unwrap().unwrap();
        assert_eq!(d.index, index);
        assert_eq!(d.lock_timeout_ms, 3000);
        assert_eq!(d.statement_timeout_ms, 180000);
        let tree =
            SourceTree::from_blobs(vec![(format!("{VERSION}_fixture.sql"), sql)], None).unwrap();
        assert!(tree.lint().is_empty());
    }
}

#[test]
fn agents_immutable_file_matches_exact_qualification_without_explicit_acl() {
    let sql =
        std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(
            "../../services/agents/migrations/20270119000000_agents_checkpoint_kind_index.sql",
        ))
        .unwrap();
    let d = qualified::Declaration::parse(&sql).unwrap().unwrap();
    assert_eq!(d.index, "agent_turn_checkpoints_session_turn_kind_seq_idx");
    assert_eq!(d.lock_timeout_ms, 3000);
    assert_eq!(d.statement_timeout_ms, 180000);
    let tree = SourceTree::from_blobs(
        vec![(
            "20270119000000_agents_checkpoint_kind_index.sql".into(),
            sql,
        )],
        None,
    )
    .unwrap();
    assert!(tree.lint().is_empty());
    let declarations = qualified::declarations(&tree.files).unwrap();
    assert_eq!(declarations.get(&20270119000000), Some(&d));
}

#[test]
#[ignore = "requires Atlas and the disposable localhost PostgreSQL at port 15432; uses fixed protocol ledger names"]
fn postgres_qualified_recovery_proof() {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        let mut admin = connect(ADMIN).await.unwrap();
        for name in [LEDGER, ATLAS[0], ATLAS[1], SQLX, DRIZZLE] {
            assert!(!exists(&mut admin, name).await.unwrap(), "fixture refuses to touch existing ledger {name}");
        }
        let tag = format!("anq_{}", std::process::id());
        let table = format!("{tag}_table");
        let index = format!("{tag}_idx");
        let user = format!("{tag}_writer");
        let file = format!("{VERSION}_fixture.sql");
        let create = format!(r#"CREATE INDEX CONCURRENTLY "{index}" ON "public"."{table}" USING btree ("id") WHERE "deleted_at" IS NULL;"#);
        let sql = format!("-- atlas:txmode none\n\n-- migration:concurrent-index-v1 {{\"schema\":\"public\",\"table\":\"{table}\",\"index\":\"{index}\",\"columns\":[\"id\"],\"where_null\":\"deleted_at\",\"lock_timeout_ms\":3000,\"statement_timeout_ms\":180000}}\n{create}\n");
        let url = ADMIN.replace("postgres@", &format!("{user}@"));
        let target = ReleaseTarget::parse(&url).unwrap();
        let dir = std::env::temp_dir().join(format!("sylphx-qualified-{tag}"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join(&file), &sql).unwrap();
        let tree = SourceTree::from_blobs(vec![(file, sql)], None).unwrap().with_explicit_runtime_acl();
        let plain = SourceTree::from_blobs(
            vec![(
                format!("{VERSION}_fixture.sql"),
                format!("-- atlas:txmode none\n{create}\n"),
            )],
            None,
        )
        .unwrap();
        run(&mut admin, &format!("CREATE ROLE {user} LOGIN; GRANT CREATE ON SCHEMA public TO {user}; CREATE TABLE public.{table} (id int, other int, deleted_at date); ALTER TABLE public.{table} OWNER TO {user};")).await;
        let (table, index) = (table.clone(), index.clone());
        let cleanup_table = table.clone();
        let cleanup_user = user.clone();
        let task = tokio::spawn(async move {
            let mut observer = connect(ADMIN).await.unwrap();
            // Cancel actual CREATE, not a fabricated Atlas error / catalog row.
            let atlas_dir = format!("file://{}", dir.display());
            let atlas = |args: &[&str]| {
                let mut cmd = std::process::Command::new("atlas");
                cmd.env("ATLAS_NO_UPDATE_NOTIFIER", "true").args(args);
                cmd
            };
            assert!(atlas(&["migrate", "hash", "--dir", &atlas_dir]).status().unwrap().success());
            let mut blocker = connect(ADMIN).await.unwrap();
            run(&mut blocker, &format!("BEGIN; INSERT INTO public.{table}(id) VALUES (1)")).await;
            let mut atlas_child = atlas(&["migrate", "apply", "--dir", &atlas_dir, "--url", &url, "--revisions-schema", "public", "--allow-dirty", "--tx-mode", "file"]).spawn().unwrap();
            cancel_waiting_create(&mut observer, &table).await;
            assert!(!atlas_child.wait().unwrap().success());
            run(&mut blocker, "ROLLBACK").await;
            let invalid = oid(&mut observer, &index).await;
            assert!(!invalid.1 && !invalid.2);
            let atlas_evidence: (i64, i64, i64, String, String) = sqlx::query_as("SELECT applied, total, type, partial_hashes::text, error_stmt FROM public.atlas_schema_revisions")
                .fetch_one(&mut observer).await.unwrap();
            assert_eq!(atlas_evidence, (0, 1, 2, "null".into(), create.clone()));
            assert!(plain.inspect(&mut observer).await.err().unwrap().contains("Atlas revision"));
            let seal = plan(&tree, &url, &target).await.unwrap();
            let archived = atlas_row(&mut observer).await;
            // Same declaration/statement, different file bytes: the exact Atlas
            // prefix hash must fail without modifying the genuine witness.
            let m = &tree.files[&VERSION.parse::<i64>().unwrap()];
            let drifted = SourceTree::from_blobs(vec![(m.file.clone(), format!("{}\n", m.sql))], None)
                .unwrap().with_explicit_runtime_acl();
            let error = apply(&drifted, &url, &target, &seal).await.unwrap_err();
            assert!(error.contains("lacks exact interrupted statement evidence"), "{error}");
            assert_eq!(oid(&mut observer, &index).await, invalid);
            assert!(!exists(&mut observer, LEDGER).await.unwrap());
            assert_eq!(atlas_row(&mut observer).await, archived);
            // Enforce SELECT-only at the database, not just by comparing outputs.
            run(&mut observer, &format!("ALTER TABLE public.atlas_schema_revisions OWNER TO postgres; REVOKE ALL ON public.atlas_schema_revisions FROM {user}; GRANT SELECT ON public.atlas_schema_revisions TO {user}")).await;
            let can_write: bool = sqlx::query_scalar("SELECT has_table_privilege($1, 'public.atlas_schema_revisions', 'INSERT,UPDATE,DELETE,TRUNCATE')")
                .bind(&user).fetch_one(&mut observer).await.unwrap();
            assert!(!can_write);

            // AccessShare is not blocked by the optimistic catalog probe, and an open
            // transaction holding AccessShare bounds concurrent DROP INDEX wait by
            // statement_timeout (SQLSTATE 57014) without taking an ACCESS EXCLUSIVE lock.
            run(&mut blocker, &format!("BEGIN; LOCK TABLE public.{table} IN ACCESS SHARE MODE")).await;
            let error = apply(&tree, &url, &target, &seal).await.unwrap_err();
            assert!(error.contains("concurrent invalid-index cleanup failed (SQLSTATE 57014)"), "{error}");
            assert_eq!(oid(&mut observer, &index).await, invalid);
            assert_eq!(atlas_row(&mut observer).await, archived);
            assert_eq!(state(&mut observer).await, ("sylphx".into(), false));
            run(&mut blocker, "ROLLBACK").await;

            run(&mut observer, &format!("UPDATE {LEDGER} SET file = file || '.wrong' WHERE id = {VERSION}")).await;
            assert!(plan(&tree, &url, &target).await.unwrap_err().contains("differs from exact source identity"));
            run(&mut observer, &format!("UPDATE {LEDGER} SET file = replace(file, '.wrong', '') WHERE id = {VERSION}")).await;
            let retry = plan(&tree, &url, &target).await.unwrap();
            assert_ne!(seal, retry);
            apply(&tree, &url, &target, &retry).await.unwrap();
            let rebuilt = oid(&mut observer, &index).await;
            assert!(rebuilt.0 != invalid.0 && rebuilt.1 && rebuilt.2);
            assert_eq!(state(&mut observer).await, ("sylphx".into(), true));
            let mut reader = connect(&url).await.unwrap();
            let report = tree.inspect(&mut reader).await.unwrap();
            assert!(report.pending.is_empty());
            assert_eq!(report.applied[0].source, Some(Source::Sylphx));
            let no_op = plan(&tree, &url, &target).await.unwrap();
            apply(&tree, &url, &target, &no_op).await.unwrap();
            assert_eq!(oid(&mut observer, &index).await, rebuilt);
            assert_eq!(atlas_row(&mut observer).await, archived);
            eprintln!("read-only Atlas 0/1 row and invalid {invalid:?} preserved on concurrent cleanup timeout 57014; same-ID native intent retried to {rebuilt:?}; idempotent native receipt with exact Atlas tuple unchanged");

            run(&mut observer, &format!("UPDATE {LEDGER} SET file = file || '.wrong' WHERE id = {VERSION}")).await;
            assert!(plan(&tree, &url, &target).await.unwrap_err().contains("differs from exact source identity"));
            run(&mut observer, &format!("UPDATE {LEDGER} SET file = replace(file, '.wrong', '') WHERE id = {VERSION}")).await;
            run(&mut observer, &format!("DROP INDEX public.{index}")).await;
            assert!(plan(&tree, &url, &target).await.unwrap_err().contains("missing, mismatched"));
            assert_eq!(atlas_row(&mut observer).await, archived);

            // A completed Atlas receipt still imports only after catalog proof.
            run(&mut observer, &format!("DROP TABLE {LEDGER}; DROP TABLE public.atlas_schema_revisions")).await;
            assert!(atlas(&["migrate", "apply", "--dir", &atlas_dir, "--url", &url, "--revisions-schema", "public", "--allow-dirty", "--tx-mode", "file"]).status().unwrap().success());
            let verified = oid(&mut observer, &index).await;
            let seal = plan(&tree, &url, &target).await.unwrap();
            run(&mut observer, &format!("DROP INDEX public.{index}")).await;
            let e = apply(&tree, &url, &target, &seal).await.unwrap_err();
            assert!(e.contains("missing, mismatched"), "{e}");
            assert!(!exists(&mut observer, LEDGER).await.unwrap());
            run(&mut observer, &create).await;
            apply(&tree, &url, &target, &seal).await.unwrap();
            assert_eq!(state(&mut observer).await, ("atlas".into(), true));
            assert_ne!(verified.0, oid(&mut observer, &index).await.0);
            eprintln!("complete Atlas history with missing catalog index refused; exact valid index imported without replay");

            // Generate real native intent with the same PostgreSQL cancellation.
            run(&mut observer, &format!("DROP TABLE public.atlas_schema_revisions; DROP TABLE {LEDGER}; DROP INDEX public.{index}")).await;
            let fresh = plan(&tree, &url, &target).await.unwrap();
            run(&mut blocker, &format!("BEGIN; INSERT INTO public.{table}(id) VALUES (2)")).await;
            let cancel = spawn_cancellation(table.clone());
            let attempt = apply(&tree, &url, &target, &fresh).await;
            cancel.await.unwrap();
            assert!(attempt.unwrap_err().contains("57014"));
            run(&mut blocker, "ROLLBACK").await;
            assert_eq!(state(&mut observer).await, ("sylphx".into(), false));
            assert!(plain.inspect(&mut observer).await.err().unwrap().contains("unconfirmed concurrent"));
            let invalid = oid(&mut observer, &index).await;
            let retry = plan(&tree, &url, &target).await.unwrap();
            assert_ne!(fresh, retry);
            assert!(apply(&tree, &url, &target, &fresh).await.unwrap_err().contains("plan changed"));
            assert_eq!(oid(&mut observer, &index).await, invalid);
            // Simulate OID drift after validation: even an exact replacement
            // cannot be dropped using the previous identity under the table lock.
            let d = qualified::Declaration::parse(&tree.files[&VERSION.parse::<i64>().unwrap()].sql).unwrap().unwrap();
            let original_identity = qualified::pending(&mut observer, &d, true).await.unwrap().unwrap();
            run(&mut observer, &format!("DROP INDEX public.{index}")).await;
            run(&mut blocker, &format!("BEGIN; INSERT INTO public.{table}(id) VALUES (4)")).await;
            let cancel = spawn_cancellation(table.clone());
            assert!(observer.execute(create.as_str()).await.is_err());
            cancel.await.unwrap();
            run(&mut blocker, "ROLLBACK").await;
            let replacement = oid(&mut observer, &index).await;
            let e = qualified::drop_invalid(&mut observer, &d, original_identity).await.unwrap_err();
            assert!(e.contains("identity changed before cleanup"), "{e}");
            assert_eq!(oid(&mut observer, &index).await, replacement);
            assert!(apply(&tree, &url, &target, &retry).await.unwrap_err().contains("plan changed"));
            assert_eq!(oid(&mut observer, &index).await, replacement);
            eprintln!("same-definition replacement {replacement:?} preserved by locked OID recheck and stale seal refusal");
            let retry = plan(&tree, &url, &target).await.unwrap();
            apply(&tree, &url, &target, &retry).await.unwrap();
            let rebuilt = oid(&mut observer, &index).await;
            assert!(rebuilt.0 != invalid.0 && rebuilt.1 && rebuilt.2);
            assert_eq!(state(&mut observer).await, ("sylphx".into(), true));
            eprintln!("native interrupted CREATE: invalid {invalid:?} replaced by {rebuilt:?}, receipt completed with new seal");

            // Pending valid, mismatching invalid and unowned exact invalid must survive.
            run(&mut observer, &format!("UPDATE {LEDGER} SET finished_at = NULL")).await;
            assert!(plan(&tree, &url, &target).await.unwrap_err().contains("valid or conflicting object"));
            assert_eq!(oid(&mut observer, &index).await, rebuilt);
            let mut wrong = connect(ADMIN).await.unwrap();
            for sql in [create.replace("\"id\"", "\"other\""), create.clone()] {
                run(&mut observer, &format!("DROP INDEX public.{index}")).await;
                if sql == create {
                    run(&mut observer, &format!("DELETE FROM {LEDGER}")).await;
                }
                run(&mut blocker, &format!("BEGIN; INSERT INTO public.{table}(id) VALUES (3)")).await;
                let cancel = spawn_cancellation(table.clone());
                let ddl = wrong.execute(sql.as_str()).await;
                cancel.await.unwrap();
                assert!(ddl.is_err());
                run(&mut blocker, "ROLLBACK").await;
                let invalid = oid(&mut observer, &index).await;
                assert!(plan(&tree, &url, &target).await.unwrap_err().contains("is active; preserved"));
                assert_eq!(oid(&mut observer, &index).await, invalid);
            }
            eprintln!("valid pending, mismatched invalid, and exact unowned invalid objects refused and preserved");

            // A committed intent with no catalog object can occur when a
            // process dies before CREATE. It may retry without a DROP.
            let mut writer = connect(&url).await.unwrap();
            record(&mut writer, &tree.files[&VERSION.parse::<i64>().unwrap()], Source::Sylphx, false, &[]).await.unwrap();
            let active_lock = format!("BEGIN; LOCK TABLE public.{table} IN SHARE UPDATE EXCLUSIVE MODE");
            run(&mut blocker, &active_lock).await;
            let occupied = oid(&mut observer, &index).await;
            assert!(plan(&tree, &url, &target).await.unwrap_err().contains("is active; preserved"));
            assert_eq!(oid(&mut observer, &index).await, occupied);
            run(&mut blocker, "ROLLBACK").await;
            run(&mut observer, &format!("DROP INDEX public.{index}; CREATE TABLE public.{index}(id integer)")).await;
            assert!(plan(&tree, &url, &target).await.unwrap_err().contains("valid or conflicting object"));
            assert!(exists(&mut observer, &format!("public.{index}")).await.unwrap());
            run(&mut observer, &format!("DROP TABLE public.{index}")).await;
            let retry = plan(&tree, &url, &target).await.unwrap();
            apply(&tree, &url, &target, &retry).await.unwrap();
            assert_eq!(state(&mut observer).await, ("sylphx".into(), true));
            assert!(oid(&mut observer, &index).await.1);
            eprintln!("active lock and non-index name collision preserved; exact missing-object intent retried");
        });
        let result = task.await;
        run(&mut admin, &format!("DROP TABLE IF EXISTS public.atlas_schema_revisions; DROP TABLE IF EXISTS {LEDGER}; DROP TABLE public.{cleanup_table}; DROP TABLE IF EXISTS public.{tag}_idx; REVOKE CREATE ON SCHEMA public FROM {cleanup_user}; DROP ROLE {cleanup_user};")).await;
        std::fs::remove_dir_all(std::env::temp_dir().join(format!("sylphx-qualified-{tag}"))).unwrap();
        result.unwrap();
    });
}
