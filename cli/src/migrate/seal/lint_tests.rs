use super::super::{lint, SourceTree};

fn rules(sql: &str) -> Vec<&'static str> {
    SourceTree::from_blobs(vec![("1_case.sql".into(), sql.into())], None)
        .unwrap()
        .lint()
        .iter()
        .map(|d| d.rule_id)
        .collect()
}

#[test]
fn postgres_fast_defaults_do_not_allow_volatile_or_unresolved_expressions() {
    for sql in [
        "ALTER TABLE t ADD COLUMN IF NOT EXISTS x jsonb NOT NULL DEFAULT '{}'::jsonb;",
        "ALTER TABLE t ADD x pg_catalog.jsonb DEFAULT '[]'::pg_catalog.jsonb NOT NULL;",
        "ALTER TABLE t ADD x timestamptz NOT NULL DEFAULT now();",
        "ALTER TABLE t ADD x pg_catalog.timestamptz DEFAULT pg_catalog.now();",
    ] {
        assert!(rules(sql).is_empty(), "{sql}");
    }
    for sql in [
        "ALTER TABLE t ADD x jsonb NOT NULL DEFAULT '{}'::other.jsonb;",
        "ALTER TABLE t ADD x custom_domain NOT NULL DEFAULT '{}'::jsonb;",
        "ALTER TABLE t ADD x jsonb NOT NULL DEFAULT '{}'::jsonb || jsonb_build_object('x', random());",
        "ALTER TABLE t ADD x jsonb NOT NULL DEFAULT '{}'::jsonb[], ADD y int;",
        "ALTER TABLE t ADD x timestamptz NOT NULL DEFAULT clock_timestamp();",
        "ALTER TABLE t ADD x timestamptz NOT NULL DEFAULT other.now();",
        "ALTER TABLE t ADD x timestamptz NOT NULL DEFAULT now() + random() * interval '1 day';",
        "ALTER TABLE t ADD x text GENERATED ALWAYS AS (id::text) STORED;",
    ] {
        assert_eq!(rules(sql), ["MIG101"], "{sql}");
    }
    assert_eq!(
        rules("ALTER TABLE t ADD x jsonb NOT NULL DEFAULT '{}'::jsonb CHECK (x IS NOT NULL);"),
        ["MIG103"],
        "a fast default does not waive the separate CHECK validation rule"
    );
}

#[test]
fn sequence_creation_is_additive_and_limited_to_literal_settings() {
    for sql in [
        "CREATE SEQUENCE seq;",
        "CREATE SEQUENCE IF NOT EXISTS public.data_object_revision_seq AS bigint START WITH 281474976710656 CACHE 1 NO CYCLE;",
    ] {
        assert!(rules(sql).is_empty(), "{sql}");
    }
    for sql in [
        "CREATE SEQUENCE;",
        "CREATE SEQUENCE s START WITH 1 + 2;",
        "CREATE SEQUENCE s OWNED BY legacy.id;",
        "CREATE SEQUENCE s AS text;",
        "CREATE SEQUENCE s CACHE 0;",
        "CREATE SEQUENCE s CYCLE;",
        "CREATE TEMP SEQUENCE s;",
        "ALTER SEQUENCE s RESTART WITH 1;",
        "DROP SEQUENCE s;",
        "CREATE SEQUENCE s; SELECT setval('s', 1);",
    ] {
        assert_eq!(rules(sql), ["MIG002"], "{sql}");
    }
    assert_eq!(
        rules("CREATE SEQUENCE public._sylphx_migrations;"),
        ["MIG109"]
    );
}

#[test]
fn enum_allowance_is_append_only_and_ignores_literal_keywords() {
    assert_eq!(
        rules("ALTER TYPE public.t ADD VALUE IF NOT EXISTS 'DROP INDEX;';"),
        Vec::<&str>::new()
    );
    for sql in [
        "ALTER TYPE t RENAME VALUE 'old' TO 'new';",
        "ALTER TYPE t ADD ATTRIBUTE x int CASCADE;",
        "ALTER TYPE t ADD VALUE '_sylphx_migrations' BEFORE 'old';",
    ] {
        assert_eq!(rules(sql), ["MIG002"], "{sql}");
    }
    assert_eq!(
        rules("ALTER TYPE public._sqlx_migrations ADD VALUE 'label';"),
        ["MIG109"]
    );
}

#[test]
fn unicode_strings_preserve_statement_boundaries_but_do_not_guess_identifier_identity() {
    let tree = SourceTree::from_blobs(
        vec![(
            "1_case.sql".into(),
            r"COMMENT ON TABLE t IS U&'\0061''; DROP TABLE _sylphx_migrations';
ALTER TABLE t VALIDATE CONSTRAINT y;"
                .into(),
        )],
        None,
    )
    .unwrap();
    let file = &tree.files[&1];
    let spans = lint::check(file).spans;
    assert_eq!(spans.len(), 2);
    assert_eq!(
        &file.sql[spans[1].clone()],
        "ALTER TABLE t VALIDATE CONSTRAINT y"
    );
    assert!(tree.lint().is_empty());
    assert_eq!(
        rules(r"COMMENT ON TABLE t IS U&'\0061'; DROP TABLE t;"),
        ["MIG105"]
    );
    assert_eq!(rules(r#"ALTER TABLE U&"\0074" DROP COLUMN x;"#), ["MIG001"]);
    assert_eq!(rules(r"COMMENT ON TABLE t IS U&'unfinished"), ["MIG001"]);
    assert_eq!(
        rules("DROP TABLE public._sylphx_migrations;\n/* unfinished"),
        ["MIG109", "MIG001"]
    );
}

#[test]
fn existing_index_targets_remain_strict_even_with_guarded_create() {
    assert_eq!(
        rules("CREATE TABLE public.t (x int); CREATE INDEX i ON t(x);"),
        Vec::<&str>::new()
    );
    assert_eq!(
        rules("CREATE TABLE IF NOT EXISTS t (x int); CREATE INDEX i ON t(x);"),
        ["MIG104"]
    );
    assert_eq!(
        rules("CREATE INDEX CONCURRENTLY IF NOT EXISTS i ON t(x);"),
        ["MIG107"]
    );
}

#[test]
fn drop_policy_requires_a_statement_local_destructive_review() {
    for sql in [
        "DROP POLICY p ON t;",
        "drop policy if exists p on app.t restrict;",
        "DROP POLICY p ON db.app.select;",
        r#"DROP POLICY "on" ON "App"."table" CASCADE;"#,
    ] {
        assert_eq!(rules(sql), ["MIG105"], "{sql}");
    }
    let sql = "-- sylphx:allow-destructive TICKET-1: replace policy atomically\n\
               DROP POLICY IF EXISTS p ON app.t;\n\
               CREATE POLICY p ON app.t AS RESTRICTIVE FOR ALL USING (true);";
    let tree = SourceTree::from_blobs(vec![("1_case.sql".into(), sql.into())], None).unwrap();
    let checked = lint::check(&tree.files[&1]);
    assert!(checked.diagnostics.is_empty());
    assert!(!checked.concurrent);
    assert_eq!(checked.spans.len(), 2);
    assert_eq!(checked.overrides, ["TICKET-1: replace policy atomically"]);
    assert_eq!(
        rules("-- sylphx:allow-destructive TICKET-1: replace policy\nDROP POLICY p ON t; DROP POLICY q ON t;"),
        ["MIG105"]
    );
    assert_eq!(
        rules("-- sylphx:allow-destructive TICKET-1:\nDROP POLICY p ON t;"),
        ["MIG105"]
    );
}

#[test]
fn drop_policy_does_not_waive_other_lint_rules() {
    for sql in [
        "DROP POLICY;",
        "DROP POLICY IF p ON t;",
        "DROP POLICY p t;",
        "DROP POLICY p ON;",
        "DROP POLICY app.p ON app.t;",
        "DROP POLICY p ON app.;",
        "DROP POLICY p ON a.b.c.d;",
        "DROP POLICY p ON 't';",
        r#"DROP POLICY "" ON t;"#,
        "DROP POLICY p ON SELECT;",
        "DROP POLICY ON ON t;",
        "DROP POLICY p ON t CASCADE RESTRICT;",
        "DROP POLICY p ON t CASCADE DROP TABLE t;",
        "DROP POLICY p ON t, other;",
    ] {
        assert_eq!(rules(sql), ["MIG002"], "{sql}");
        assert_eq!(
            rules(&format!(
                "-- sylphx:allow-destructive TICKET-1: reviewed\n{sql}"
            )),
            ["MIG002"],
            "{sql}"
        );
    }
    assert_eq!(
        rules("-- sylphx:allow-destructive TICKET-1: reviewed\nDROP POLICY p ON t; SELECT 1;"),
        ["MIG002"]
    );
    assert_eq!(
        rules(
            r#"-- sylphx:allow-destructive TICKET-1: reviewed
DROP POLICY p ON public."_sylphx_migrations";"#
        ),
        ["MIG109"]
    );
    assert!(
        rules("ALTER POLICY p ON app.t TO app_reader USING (true) WITH CHECK (true);").is_empty()
    );
}

#[test]
fn exact_desk_report_must_start_closed() {
    for ddl in [
        "CREATE SCHEMA desk_report;",
        r#"CREATE SCHEMA IF NOT EXISTS "desk_report";"#,
    ] {
        assert_eq!(rules(ddl), ["MIG112"]);
    }
    let create = "CREATE FUNCTION desk_report.report() RETURNS jsonb LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$ SELECT pg_catalog.jsonb_build_object('ready', true) $$;";
    let revoke = "REVOKE EXECUTE ON FUNCTION desk_report.report() FROM PUBLIC;";
    assert!(rules(&format!("{create}{revoke}")).is_empty());
    for sql in [
        create.to_owned(),
        format!("{create}{revoke}").replace("desk_report", "public"),
        format!("{create}CREATE SCHEMA other;{revoke}"),
        format!("{create}{}", revoke.replace(".report", ".other")),
        format!("{create}{}", revoke.replace("()", "(text)")),
        format!(
            "{}{revoke}",
            create.replace("pg_catalog, pg_temp", "pg_temp, pg_catalog")
        ),
        format!(
            "{}{revoke}",
            create.replace("pg_catalog, pg_temp", "pg_catalog")
        ),
        format!("{}{revoke}", create.replace("STABLE", "VOLATILE")),
        format!(
            "{}{revoke}",
            create.replace("CREATE FUNCTION", "CREATE OR REPLACE FUNCTION")
        ),
        format!(
            "{}{revoke}",
            create.replace(
                "SELECT pg_catalog.jsonb_build_object('ready', true)",
                "SELECT to_jsonb(1); SELECT to_jsonb(2)"
            )
        ),
        format!(
            "{}{revoke}",
            create.replace(
                "SELECT pg_catalog.jsonb_build_object('ready', true)",
                "SELECT to_jsonb(1) INTO temp_table"
            )
        ),
    ] {
        assert_eq!(rules(&sql), ["MIG002"], "{sql}");
    }
    assert_eq!(
        rules(&format!(
            "{}{revoke}",
            create.replace("'ready'", "'_sylphx_migrations'")
        )),
        ["MIG109"]
    );
}

#[test]
fn static_integrity_ddl_has_a_narrow_admission_boundary() {
    for sql in [
        "REVOKE ALL ON SCHEMA app FROM PUBLIC;",
        "REVOKE ALL ON TABLE app.items FROM PUBLIC;",
        "REVOKE USAGE, SELECT ON SEQUENCE app.ids FROM PUBLIC;",
        "REVOKE EXECUTE ON FUNCTION app.lookup(uuid) FROM PUBLIC;",
        "CREATE FUNCTION app.echo(text) RETURNS text LANGUAGE sql SET search_path = pg_catalog AS $$ SELECT $1 $$;",
        "CREATE OR REPLACE FUNCTION app.guard() RETURNS trigger LANGUAGE plpgsql SET search_path TO pg_catalog AS $f$ BEGIN RETURN NEW; END; $f$;",
        "CREATE OR REPLACE TRIGGER item_guard BEFORE UPDATE OF id ON app.items FOR EACH ROW WHEN (OLD.id IS DISTINCT FROM NEW.id) EXECUTE PROCEDURE app.guard();",
    ] {
        assert!(rules(sql).is_empty(), "{sql}");
    }
    for sql in [
        "GRANT SELECT ON TABLE app.items TO PUBLIC;",
        "REVOKE ALL ON TABLE items FROM CURRENT_USER;",
        "REVOKE ALL ON ALL TABLES IN SCHEMA app FROM PUBLIC;",
        "DO $$ BEGIN NULL; END; $$;",
        "INSERT INTO items VALUES (1);",
        "UPDATE items SET id = 1;",
        "DELETE FROM items;",
        "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$;",
        "CREATE FUNCTION f() RETURNS int LANGUAGE sql SET search_path FROM CURRENT AS $$ SELECT 1 $$;",
        "CREATE FUNCTION f() RETURNS int LANGUAGE sql SET search_path = pg_catalog SECURITY DEFINER AS $$ SELECT 1 $$;",
        "CREATE FUNCTION f() RETURNS int LANGUAGE plpythonu SET search_path = pg_catalog AS $$ SELECT 1 $$;",
        "CREATE FUNCTION f() RETURNS int LANGUAGE plpgsql SET search_path = pg_catalog AS $$ BEGIN RETURN QUERY EXECUTE 'SELECT 1'; END; $$;",
    ] {
        assert_eq!(rules(sql), ["MIG002"], "{sql}");
    }
    for sql in [
        "REVOKE ALL ON TABLE _sylphx_migrations FROM PUBLIC;",
        "CREATE TRIGGER g AFTER INSERT ON _sqlx_migrations EXECUTE FUNCTION f();",
        "CREATE FUNCTION f() RETURNS int LANGUAGE sql SET search_path = pg_catalog AS $$ SELECT 1 FROM public.\"atlas_schema_revisions\" $$;",
    ] {
        assert_eq!(rules(sql), ["MIG109"], "{sql}");
    }
}

#[test]
fn static_function_grants_require_one_qualified_overload_and_literal_role() {
    for sql in [
        "GRANT EXECUTE ON FUNCTION app.lookup() TO app_reader;",
        "GRANT EXECUTE ON FUNCTION public.lookup(uuid, pg_catalog.text[]) TO app_reader;",
        r#"GRANT EXECUTE ON FUNCTION "App"."find, me"(double precision) TO "app_reader";"#,
        "REVOKE ALL ON FUNCTION app.lookup(uuid) FROM PUBLIC; GRANT EXECUTE ON FUNCTION app.lookup(uuid) TO app_reader;",
    ] {
        assert!(rules(sql).is_empty(), "{sql}");
    }
    for sql in [
        "GRANT ALL ON FUNCTION app.lookup() TO app_reader;",
        "GRANT EXECUTE ON FUNCTION lookup() TO app_reader;",
        "GRANT EXECUTE ON FUNCTION app.lookup TO app_reader;",
        "GRANT EXECUTE ON FUNCTION app.lookup(), app.other() TO app_reader;",
        "GRANT EXECUTE ON FUNCTION app.lookup(uuid,) TO app_reader;",
        "GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA app TO app_reader;",
        "GRANT EXECUTE ON PROCEDURE app.lookup() TO app_reader;",
        "GRANT EXECUTE ON FUNCTION app.lookup() TO PUBLIC;",
        r#"GRANT EXECUTE ON FUNCTION app.lookup() TO "PUBLIC";"#,
        "GRANT EXECUTE ON FUNCTION app.lookup() TO CURRENT_USER;",
        "GRANT EXECUTE ON FUNCTION app.lookup() TO app_reader, app_writer;",
        "GRANT EXECUTE ON FUNCTION app.lookup() TO app_reader WITH GRANT OPTION;",
        "GRANT EXECUTE ON FUNCTION app.lookup() TO app_reader GRANTED BY app_admin;",
        "GRANT EXECUTE ON FUNCTION pg_catalog.now() TO app_reader;",
        "GRANT EXECUTE ON FUNCTION desk_report.state() TO app_reader;",
        "GRANT EXECUTE ON FUNCTION _data_migrate.f() TO app_reader;",
    ] {
        assert_eq!(rules(sql), ["MIG002"], "{sql}");
    }
    assert_eq!(
        rules("GRANT EXECUTE ON FUNCTION public._sylphx_migrations() TO app_reader;"),
        ["MIG109"]
    );
}

#[test]
fn static_table_grants_allow_explicit_table_and_column_privileges() {
    for sql in [
        "GRANT SELECT, INSERT ON public.items, public.item_access TO app_runtime;",
        "GRANT UPDATE (body, version, updated_at) ON TABLE public.items TO app_runtime;",
        "GRANT SELECT (id), INSERT (body), REFERENCES (id) ON app.items, app.archive TO app_writer;",
        "GRANT DELETE ON items TO app_writer;",
        r#"gRaNt UpDaTe ("first, last", "on", "to") ON TABLE "app.data"."items" TO "runtime; writer";"#,
        "GRANT SELECT /* table read */, UPDATE (body, /* revision */ version) ON app.items TO app_writer;",
        "CREATE TABLE items (org_id text, body text);\nALTER TABLE items ENABLE ROW LEVEL SECURITY;\nALTER TABLE items FORCE ROW LEVEL SECURITY;\nGRANT SELECT, UPDATE (body) ON items TO app_writer;",
    ] {
        assert!(rules(sql).is_empty(), "{sql}");
    }
    assert_eq!(
        rules("CREATE TABLE items (org_id text, body text); GRANT SELECT ON items TO app_reader;"),
        ["MIG106"],
        "a grant never waives the tenant table RLS requirement"
    );
    assert_eq!(
        rules(r#"GRANT SELECT (id) ON TABLE public."_sylphx_migrations" TO app_reader;"#),
        ["MIG109"],
        "a scoped grant never waives migration ledger isolation"
    );
}

#[test]
fn static_table_grants_refuse_ambient_authority_and_non_table_targets() {
    for sql in [
        "GRANT SELECT ON items TO PUBLIC;",
        r#"GRANT SELECT ON items TO "PUBLIC";"#,
        "GRANT SELECT ON items TO app_reader, PUBLIC;",
        "GRANT SELECT ON items TO app_reader WITH GRANT OPTION;",
        "GRANT SELECT ON items TO app_reader GRANTED BY app_admin;",
        "GRANT app_admin TO app_reader;",
        "GRANT app_admin TO app_reader WITH ADMIN OPTION;",
        "GRANT SELECT ON items TO CURRENT_USER;",
        "GRANT SELECT ON items TO CURRENT_ROLE;",
        "GRANT SELECT ON items TO SESSION_USER;",
        "GRANT ALL ON items TO app_reader;",
        "GRANT ALL PRIVILEGES ON items TO app_reader;",
        "GRANT ALL (id) ON items TO app_reader;",
        "GRANT SELECT ON ALL TABLES IN SCHEMA app TO app_reader;",
        "GRANT CREATE ON SCHEMA app TO app_reader;",
        "GRANT ALL ON SCHEMA app TO app_reader;",
        "GRANT CONNECT ON DATABASE app TO app_reader;",
        "GRANT ALL ON SEQUENCE app.ids TO app_reader;",
        "GRANT USAGE ON SEQUENCE app.ids TO PUBLIC;",
        "GRANT SELECT ON app.items* TO app_reader;",
        "GRANT TRUNCATE ON items TO app_reader;",
        "GRANT TRIGGER ON items TO app_reader;",
        "GRANT MAINTAIN ON items TO app_reader;",
        "GRANT DELETE (id) ON app.items TO app_reader;",
        "GRANT UPDATE () ON app.items TO app_reader;",
        "GRANT UPDATE (body,) ON app.items TO app_reader;",
        "GRANT UPDATE (lower(body)) ON app.items TO app_reader;",
        "GRANT UPDATE (app.body) ON app.items TO app_reader;",
        r#"GRANT UPDATE ("") ON app.items TO app_reader;"#,
        "GRANT SELECT ON app.items, TO app_reader;",
        "GRANT SELECT ON app.items.extra TO app_reader;",
        "GRANT SELECT ON app.SELECT TO app_reader;",
        "GRANT SELECT ON 'app.items' TO app_reader;",
        "GRANT SELECT ON items TO 'app_reader';",
        "DO $$ BEGIN EXECUTE 'GRANT SELECT ON items TO app_reader'; END; $$;",
        "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO app_reader;",
        "GRANT SELECT ON app.items TO app_reader; EXECUTE dynamic_grant;",
    ] {
        assert_eq!(rules(sql), ["MIG002"], "{sql}");
    }
}

#[test]
fn zero_trust_rls_and_multi_role_least_privilege_grants_pass_static_lint() {
    let rls_sql = "SET LOCAL lock_timeout = '3s';
-- data-migrate:approve MIG105 SEC-20270128: isolate xt_reason to build_xt
DROP POLICY IF EXISTS tenant ON public.build_builds;
CREATE POLICY tenant ON public.build_builds AS PERMISSIVE FOR ALL TO PUBLIC USING (org_id = current_setting('sylphx.org_id'::text, true));
CREATE POLICY tenant_xt ON public.build_builds AS PERMISSIVE FOR ALL TO build_xt USING (COALESCE(current_setting('sylphx.xt_reason'::text, true), '') <> '');
REVOKE TRUNCATE ON TABLE public.build_builds, public.usage_spool FROM PUBLIC, build_app, build_xt;";
    assert!(
        rules(rls_sql).is_empty(),
        "expected clean RLS migration: {:?}",
        rules(rls_sql)
    );

    let grants_sql = "SET LOCAL lock_timeout = '3s';
GRANT USAGE ON SCHEMA public TO build_app, build_xt;
GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE public.build_builds, public.usage_spool TO build_app, build_xt;
GRANT USAGE, SELECT ON SEQUENCE public.usage_spool_seq_seq TO build_app, build_xt;";
    assert!(
        rules(grants_sql).is_empty(),
        "expected clean grants migration: {:?}",
        rules(grants_sql)
    );

    for bad in [
        "SET lock_timeout = '3s';",
        "SET LOCAL lock_timeout = '0s';",
        "SET LOCAL search_path = 'public';",
        "SET LOCAL row_security = 'off';",
        "GRANT USAGE ON SCHEMA public TO PUBLIC;",
        "GRANT CREATE ON SCHEMA public TO build_app, build_xt;",
        "GRANT USAGE, SELECT ON SEQUENCE public.usage_spool_seq_seq TO build_app, PUBLIC;",
        "REVOKE TRUNCATE ON TABLE public.build_builds FROM PUBLIC, CURRENT_USER;",
    ] {
        assert_eq!(rules(bad), ["MIG002"], "{bad}");
    }
}

#[test]
fn views_require_explicit_enabled_security_options_before_select() {
    for sql in [
        "CREATE VIEW v WITH (security_invoker = true) AS SELECT 1;",
        "CREATE VIEW public.v WITH (security_barrier = true) AS SELECT * FROM t;",
        "CREATE VIEW v (x) WITH (security_invoker=1) AS SELECT 1;",
        r#"CrEaTe OR REPLACE VIEW "Sales"."View Name" (id, "Display, Name")
           WITH (SECURITY_INVOKER = ON, /* policy */ security_barrier = True)
           AS SELECT id, name FROM public.users;"#,
    ] {
        assert_eq!(rules(sql), Vec::<&str>::new(), "{sql}");
    }
    for sql in [
        "CREATE VIEW v AS SELECT 1;",
        "CREATE OR REPLACE VIEW public.v AS SELECT 'WITH (security_invoker=true)';",
        "CREATE VIEW v /* WITH (security_barrier=true) */ AS SELECT 1;",
        "CREATE VIEW v WITH (security_invoker=false) AS SELECT 1;",
        "CREATE VIEW v WITH (security_barrier=off) AS SELECT 1;",
        "CREATE VIEW v WITH (security_invoker=true, security_invoker=false) AS SELECT 1;",
        "CREATE VIEW v WITH (security_invoker=true, other=true) AS SELECT 1;",
        "CREATE VIEW v WITH (security_invoker='true') AS SELECT 1;",
        "CREATE VIEW v WITH () AS SELECT 1;",
        "CREATE VIEW v (x,) WITH (security_invoker=true) AS SELECT 1;",
        "CREATE VIEW v WITH (security_invoker=true) AS DELETE FROM t;",
        "CREATE VIEW v WITH (security_invoker=true) AS SELECT;",
    ] {
        assert_eq!(rules(sql), ["MIG002"], "{sql}");
    }
    assert_eq!(
        rules("CREATE VIEW v WITH (security_invoker=true) AS SELECT 1; DROP TABLE t;"),
        ["MIG105"]
    );
    assert_eq!(
        rules("CREATE VIEW v WITH (security_barrier=true) AS SELECT * FROM _sqlx_migrations;"),
        ["MIG109"]
    );
}

#[test]
fn functions_allow_on_conflict_do_while_refusing_anonymous_do() {
    let ok = "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql SET search_path = pg_catalog, public AS $$ BEGIN INSERT INTO t VALUES (1) ON CONFLICT (id) DO NOTHING; INSERT INTO t VALUES (2) ON CONFLICT (id) DO UPDATE SET v = 1; END $$;";
    assert_eq!(rules(ok), Vec::<&str>::new());
    let bad = "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql SET search_path = pg_catalog, public AS $$ BEGIN DO 'SELECT 1'; END $$;";
    assert_eq!(rules(bad), ["MIG002"]);
}
