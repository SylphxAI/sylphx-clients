use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::super::{lint, SourceTree};
use super::Legacy;

const FILE: &str = "1_immutable.sql";

fn review(sql: &str, findings: &[(usize, &str)], autocommit: bool) -> Value {
    json!([{
        "file": FILE,
        "sha256": format!("{:x}", Sha256::digest(sql.as_bytes())),
        "findings": findings.iter().map(|(line, rule_id)| json!({"line":line,"rule_id":rule_id})).collect::<Vec<_>>(),
        "justification": "Approved fixture: historical bytes already recorded by Atlas",
        "autocommit": autocommit,
    }])
}

fn load(sql: &str, pin: &Value) -> super::super::Result<SourceTree> {
    SourceTree::from_blobs(
        vec![(FILE.into(), sql.into())],
        Some(&pin.to_string().into_bytes()),
    )
}

#[test]
fn exact_pins_cover_every_legacy_rule_and_never_cover_ledgers() {
    for (sql, rule) in [
        ("/* unterminated", "MIG001"),
        ("UPDATE t SET x = 1;", "MIG002"),
        ("ALTER TABLE t ADD x int NOT NULL;", "MIG101"),
        ("ALTER TABLE t ALTER x TYPE bigint;", "MIG102"),
        ("ALTER TABLE t ADD CONSTRAINT c CHECK (x > 0);", "MIG103"),
        ("CREATE INDEX i ON t (x);", "MIG104"),
        ("DROP TABLE t;", "MIG105"),
        ("CREATE TABLE t (org_id text);", "MIG106"),
        (
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS i ON t (x);",
            "MIG107",
        ),
        ("COMMIT;", "MIG108"),
    ] {
        let pin = review(sql, &[(1, rule)], false);
        let mut tree = load(sql, &pin).unwrap();
        assert!(tree.lint().is_empty(), "{sql}");
        assert!(load(&format!("{sql} "), &pin)
            .err()
            .unwrap()
            .contains("checksum drift"));
        let mut duplicate = pin.clone();
        duplicate[0]["findings"]
            .as_array_mut()
            .unwrap()
            .push(json!({"line":1,"rule_id":rule}));
        assert!(load(sql, &duplicate)
            .err()
            .unwrap()
            .contains("findings differ"));
        // An otherwise identical new migration is still strict.
        let strict = SourceTree::from_blobs(vec![("2_new.sql".into(), sql.into())], None).unwrap();
        tree.files.extend(strict.files);
        assert_eq!(tree.lint()[0].rule_id, rule);
        assert_eq!(tree.lint()[0].file, "2_new.sql");
        let pending = lint::admitted(&tree.files[&1], true);
        assert_eq!(
            pending.diagnostics.len(),
            usize::from(matches!(rule, "MIG001" | "MIG107" | "MIG108"))
        );
        if rule == "MIG105" {
            assert_eq!(
                pending.overrides,
                [pin[0]["justification"].as_str().unwrap()]
            );
        }
    }
    for (sql, findings) in [
        (
            "COMMENT ON TABLE public._sylphx_migrations IS 'no';",
            vec![(1, "MIG109")],
        ),
        (
            "DROP TABLE public._sylphx_migrations;\n/* unfinished",
            vec![(1, "MIG109"), (2, "MIG001")],
        ),
    ] {
        assert!(load(sql, &review(sql, &findings, false))
            .err()
            .unwrap()
            .contains("not eligible"));
    }
}

#[test]
fn exact_concurrent_replay_shape_requires_opt_in_and_rejects_unrelated_statements() {
    let sql = "SET lock_timeout = 0;\nDROP INDEX CONCURRENTLY IF EXISTS i;\nCREATE INDEX CONCURRENTLY i ON t (x);\nRESET lock_timeout;";
    let findings = [(1, "MIG002"), (2, "MIG107"), (3, "MIG107"), (4, "MIG002")];
    let pinned = load(sql, &review(sql, &findings, true)).unwrap();
    let file = &pinned.files[&1];
    assert_eq!(file.legacy, Legacy::Concurrent);
    let checked = lint::admitted(file, true);
    assert!(checked.concurrent);
    assert!(checked.diagnostics.is_empty());
    assert_eq!(
        checked
            .spans
            .iter()
            .map(|s| &sql[s.clone()])
            .collect::<Vec<_>>(),
        sql.lines()
            .map(|s| s.trim_end_matches(';'))
            .collect::<Vec<_>>()
    );
    let adoption = load(sql, &review(sql, &findings, false)).unwrap();
    assert_eq!(adoption.files[&1].legacy, Legacy::ImportOnly);
    assert_eq!(
        lint::admitted(&adoption.files[&1], true).diagnostics.len(),
        2
    );
    for other in [
        "UPDATE t SET x = 1;",
        "SET search_path = other;",
        "SET LOCAL lock_timeout = '0s';",
    ] {
        let sql = format!("{other}\nCREATE INDEX CONCURRENTLY i ON t(x);");
        assert!(
            load(&sql, &review(&sql, &[(1, "MIG002"), (2, "MIG107")], true))
                .err()
                .unwrap()
                .contains("supported index SQL")
        );
    }
    let sql = "BEGIN;\nCREATE INDEX CONCURRENTLY i ON t(x);\nCOMMIT;";
    assert!(load(
        sql,
        &review(sql, &[(1, "MIG108"), (2, "MIG107"), (3, "MIG108")], true)
    )
    .is_err());
}

#[test]
fn only_a_plain_begin_commit_envelope_is_replaced_by_the_runner_transaction() {
    let sql = "BEGIN;\nCREATE TABLE t (x int);\nCOMMIT;";
    let tree = load(sql, &review(sql, &[(1, "MIG108"), (3, "MIG108")], false)).unwrap();
    let file = &tree.files[&1];
    assert_eq!(file.legacy, Legacy::Envelope);
    let checked = lint::admitted(file, true);
    assert!(checked.diagnostics.is_empty());
    assert!(!checked.concurrent);
    assert_eq!(checked.spans.len(), 1);
    assert_eq!(&sql[checked.spans[0].clone()], "CREATE TABLE t (x int)");
    let nested = "BEGIN;\nSAVEPOINT s;\nCOMMIT;";
    let tree = load(
        nested,
        &review(
            nested,
            &[(1, "MIG108"), (2, "MIG108"), (3, "MIG108")],
            false,
        ),
    )
    .unwrap();
    let file = &tree.files[&1];
    assert_eq!(file.legacy, Legacy::ImportOnly);
    assert_eq!(lint::admitted(file, true).diagnostics.len(), 3);
}

#[test]
fn writer_only_pin_is_exact_and_does_not_authorize_an_atlas_baseline() {
    let sql = "ALTER TABLE t VALIDATE CONSTRAINT t_check;";
    let mut pin = review(sql, &[], false);
    assert!(load(sql, &pin).is_err());
    pin[0]["justification"] = json!("data-migrate:  ");
    assert!(load(sql, &pin).is_err());
    pin[0]["justification"] = json!("data-migrate: historical contract step");
    let tree = load(sql, &pin).unwrap();
    assert!(!tree.files[&1].atlas_baseline_pin);
    assert_eq!(tree.files[&1].legacy, Legacy::Strict);
    assert!(load(&format!("{sql} "), &pin).is_err());
    let destructive = "DROP TABLE t;";
    let mut omitted = review(destructive, &[], false);
    omitted[0]["justification"] = pin[0]["justification"].clone();
    assert!(load(destructive, &omitted).is_err());
}

#[test]
fn retired_mig002_pins_remain_valid_while_other_drift_is_still_refused() {
    // Legacy baseline recorded MIG002 on SET LOCAL lock_timeout before the
    // static DDL grammar admitted it; MIG104 still fires and matches exactly.
    let sql = "SET LOCAL lock_timeout = '3s';\nCREATE INDEX i ON t (x);";
    let pin = review(sql, &[(1, "MIG002"), (2, "MIG104")], false);
    let tree = load(sql, &pin).unwrap();
    assert!(tree.lint().is_empty());

    // Pure retired MIG002 file still validates cleanly under exact SHA-256 pin.
    let pure_sql = "SET LOCAL lock_timeout = '3s';\nGRANT USAGE ON SCHEMA public TO app, xt;";
    let pure_pin = review(pure_sql, &[(1, "MIG002"), (2, "MIG002")], false);
    assert!(load(pure_sql, &pure_pin).unwrap().lint().is_empty());

    // Duplicate retired MIG002 pin is still refused.
    let dup_pin = review(sql, &[(1, "MIG002"), (1, "MIG002"), (2, "MIG104")], false);
    assert!(load(sql, &dup_pin).is_err());

    // Missing non-MIG002 finding or unreviewed live finding is still refused.
    let missing_non_mig002 = review(sql, &[(1, "MIG101"), (2, "MIG104")], false);
    assert!(load(sql, &missing_non_mig002).is_err());
    let unreviewed = review(sql, &[(1, "MIG002")], false);
    assert!(load(sql, &unreviewed).is_err());
}

#[test]
fn engine_finding_acknowledges_data_migrate_rules_and_rejects_malformed_pins() {
    let sql = "ALTER TABLE t VALIDATE CONSTRAINT t_check;";
    for rule in [
        "MIG002", "MIG101", "MIG103", "MIG105", "MIG106", "MIG110", "MIG111", "MIG112",
    ] {
        let mut pin = review(sql, &[], false);
        pin[0]["engine_finding"] = json!(rule);
        let tree = load(sql, &pin).unwrap();
        assert_eq!(tree.files[&1].legacy, Legacy::Strict);
        assert!(!tree.files[&1].atlas_baseline_pin);
    }
    for bad in ["", "MIG109", "MIG999"] {
        let mut pin = review(sql, &[], false);
        pin[0]["engine_finding"] = json!(bad);
        assert!(load(sql, &pin)
            .err()
            .unwrap()
            .contains("invalid engine acknowledgement"));
    }
    let mut with_findings = review("DROP TABLE t;", &[(1, "MIG105")], false);
    with_findings[0]["engine_finding"] = json!("MIG105");
    assert!(load("DROP TABLE t;", &with_findings)
        .err()
        .unwrap()
        .contains("invalid engine acknowledgement"));

    let mut no_reason = review(sql, &[], false);
    no_reason[0]["engine_finding"] = json!("MIG111");
    no_reason[0]["justification"] = json!("   ");
    assert!(load(sql, &no_reason)
        .err()
        .unwrap()
        .contains("invalid engine acknowledgement"));
}

#[test]
fn mig112_grandfathered_for_pinned_legacy_files_but_still_linted_for_new_files() {
    let sql = "CREATE SCHEMA IF NOT EXISTS desk_report;\nCREATE FUNCTION desk_report.f(x int) RETURNS int LANGUAGE sql AS $$ SELECT x $$;";
    let pre_mig112_pin = review(sql, &[(2, "MIG002")], false);
    assert!(load(sql, &pre_mig112_pin).unwrap().lint().is_empty());

    let explicit_pin = review(sql, &[(1, "MIG112"), (2, "MIG002")], false);
    assert!(load(sql, &explicit_pin).unwrap().lint().is_empty());

    let unpinned =
        SourceTree::from_blobs(vec![("20261219000001_new.sql".into(), sql.into())], None).unwrap();
    assert!(unpinned.lint().iter().any(|d| d.rule_id == "MIG112"));
}
