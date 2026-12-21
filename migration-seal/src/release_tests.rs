use super::*;

#[test]
fn runtime_roles_version_and_bind_the_seal_without_changing_v1() {
    let target = ReleaseTarget {
        host: "127.0.0.1".into(),
        port: 5432,
        database: "fixture".into(),
        role: "writer".into(),
        verified_network: false,
    };
    let mut tree = SourceTree::from_blobs(
        vec![(
            "1_fixture.sql".into(),
            "CREATE TABLE fixture (id bigint);".into(),
        )],
        None,
    )
    .unwrap();
    let report = Report {
        applied: vec![],
        pending: vec![crate::File {
            id: "1".into(),
            file: "1_fixture.sql",
            sha256: &tree.files[&1].sha256,
            source: None,
        }],
        imports: vec![],
        qualified_recovery: None,
    };
    let legacy = tree.seal(&target, &report).unwrap();
    assert_eq!(
        legacy,
        "c9ab6c8a146e5e401448e295004cd20a0ac43e3ace4a4c7b50577e8ce2c29c51"
    );
    tree.runtime_roles = crate::RuntimeRoles::new(["api_runtime"]).unwrap();
    let one = tree.seal(&target, &report).unwrap();
    assert_eq!(
        one,
        "2184ecef12120b20c3d8983678a348d9de250576bf62aae2d900d64d3a49b99d"
    );
    tree.runtime_roles = crate::RuntimeRoles::new(["worker_runtime", "api_runtime"]).unwrap();
    let two = tree.seal(&target, &report).unwrap();
    assert_ne!(one, two);
    tree.runtime_roles = crate::RuntimeRoles::new(["api_runtime", "worker_runtime"]).unwrap();
    assert_eq!(two, tree.seal(&target, &report).unwrap());
}

#[test]
fn qualified_recovery_seals_v6_for_explicit_acl_and_v7_otherwise() {
    let target = ReleaseTarget {
        host: "127.0.0.1".into(),
        port: 5432,
        database: "fixture".into(),
        role: "writer".into(),
        verified_network: false,
    };
    let tree = SourceTree::from_blobs(
        vec![(
            "20270119000000_fixture.sql".into(),
            "CREATE INDEX CONCURRENTLY idx ON public.t(id);".into(),
        )],
        None,
    )
    .unwrap();
    let sha256 = tree.files[&20270119000000].sha256.clone();
    let normal_report = Report {
        applied: vec![],
        pending: vec![crate::File {
            id: "20270119000000".into(),
            file: "20270119000000_fixture.sql",
            sha256: &sha256,
            source: None,
        }],
        imports: vec![],
        qualified_recovery: None,
    };
    let recovery_report = Report {
        applied: vec![],
        pending: vec![crate::File {
            id: "20270119000000".into(),
            file: "20270119000000_fixture.sql",
            sha256: &sha256,
            source: None,
        }],
        imports: vec![],
        qualified_recovery: Some((20270119000000, "native", None)),
    };
    let normal_v1 = tree.seal(&target, &normal_report).unwrap();
    let v7 = tree.seal(&target, &recovery_report).unwrap();
    assert_ne!(normal_v1, v7);
    let explicit_tree = tree.with_explicit_runtime_acl();
    let v6 = explicit_tree.seal(&target, &recovery_report).unwrap();
    assert_ne!(v6, v7);
    assert_ne!(explicit_tree.seal(&target, &normal_report).unwrap(), v6);
}

#[test]
fn contract_directive_supports_sylphx_and_data_migrate_headers() {
    assert!(crate::is_contract_migration(
        "-- sylphx:contract\nDROP TABLE old;"
    ));
    assert!(crate::is_contract_migration(
        "-- comment\n-- migrate:phase contract\nDROP TABLE old;"
    ));
    assert!(!crate::is_contract_migration(
        "CREATE TABLE t (id int);\n-- migrate:phase contract"
    ));
    assert!(!crate::is_contract_migration(
        "-- migrate:phase expand\nCREATE TABLE t (id int);"
    ));
}
