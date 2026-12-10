use super::super::SourceTree;
use super::{reconcile, AtlasRevision, Recorded, Source};
use std::collections::BTreeMap;

// Pinned outputs from Atlas migrate hash for each staged directory, not hashes
// computed by the verifier under test. Notify also matches an actual Atlas
// non-linear apply on disposable PostgreSQL.
const FIRST: &str = "9mCTjzmWRpHPmi+i+3OLimPxAmh3qnzsAWNgW+aPR5M=";
const SECOND: &str = "gwON8k+73jehIguybyflQhbVimRxuOxKGaUrjGBwBMI=";
const THIRD_LINEAR: &str = "IZd5awvGcDIbyjzq6Z/dTEqEK0SXRRkZf1MfPJQoHn0=";
const FOURTH_LINEAR: &str = "FYovzeHwT2fWnzOjtINAi7tibcsm4A26Crdoz8n7m7s=";
const FIFTH_LINEAR: &str = "4AhFLxo4e01L/K06UNpev8E3XV1BK/7/FguqsfuJBQU=";
const THIRD_EARLY: &str = "7Z0s9ScEj0Qh2zsPuJuU44Hx3PDW76LWOrMGynssB7g=";
const NOTIFY: &[(i64, i64, &str)] = &[
    (22, 1, FIRST),
    (24, 2, THIRD_EARLY),
    (25, 2, "Ont5Pi85Z0uHVfO/hh3wdhAF4KLR1/KdTSTl3jYD4BA="),
    (23, 3, SECOND),
    (27, 4, FIFTH_LINEAR),
];
// Four lower filenames were added in two batches around another higher file.
const AGENTS: &[(i64, i64, &str)] = &[
    (22, 1, FIRST),
    (27, 2, "/uosD4KIkrfYKKJfc0ohwQfeB7FveXpVO6SA41ZtM7g="),
    (23, 3, SECOND),
    (24, 3, THIRD_LINEAR),
    (28, 4, "ZpI1ZnVBJ7Rjh4G4UacrkiYDYoDnzqJDmjMkaX1kJ0I="),
    (25, 5, FOURTH_LINEAR),
    (26, 5, "JFkKTgcr2UAHcA5IMnbbTg91OaNv4aKHrFCgwnVe01I="),
    (29, 5, "s+fAV6OhQ45I/zyf6GNgSynLC1RCsIrKV9RhaqiCs/s="),
];
// Two independent inversions, separated by a fully reconciled prefix.
const SANDBOXES: &[(i64, i64, &str)] = &[
    (22, 1, FIRST),
    (24, 2, THIRD_EARLY),
    (23, 3, SECOND),
    (26, 4, "LCac1yu3GwuY0rOk3vmo2ycZ9Srb3DmJGjXcCl0X5Wo="),
    (27, 4, "MqiZZ+P2cvk6vPLm0riPpWf30++tCIQBBTkVxVwYmKI="),
    (25, 5, FOURTH_LINEAR),
    (28, 6, "B+na/djYNkhrBUkf7nT6q3cm90GSdHgtAFLxDaVQoJg="),
];

fn fixture(rows: &[(i64, i64, &str)]) -> (SourceTree, BTreeMap<i64, AtlasRevision>) {
    let mut entries = vec![("21_pending.sql".into(), "SELECT 1;".into())];
    let atlas = rows
        .iter()
        .map(|&(id, executed_at_us, hash)| {
            let slug = match id {
                22 => "first",
                23 => "second",
                24 => "third",
                25 => "fourth",
                27 => "fifth",
                _ => "extra",
            };
            entries.push((
                format!("{id}_{slug}.sql"),
                format!("CREATE TABLE fixture_{id} (id integer);\n"),
            ));
            (
                id,
                AtlasRevision {
                    hash: Some(hash.into()),
                    executed_at_us,
                },
            )
        })
        .collect();
    (SourceTree::from_blobs(entries, None).unwrap(), atlas)
}

fn assert_imports(rows: &[(i64, i64, &str)]) {
    let (tree, atlas) = fixture(rows);
    let report = reconcile(&tree.files, &BTreeMap::new(), &atlas, &BTreeMap::new(), &[]).unwrap();
    assert_eq!(
        report.imports,
        atlas
            .keys()
            .map(|&id| (id, Source::Atlas))
            .collect::<Vec<_>>()
    );
    assert_eq!(report.applied.len(), rows.len());
    assert_eq!(report.pending.len(), 1);
    assert_eq!(report.pending[0].id, "21");
}

#[test]
fn atlas_linear_history_ignores_pending_files() {
    assert_imports(&[
        (22, 1, FIRST),
        (23, 2, SECOND),
        (24, 3, THIRD_LINEAR),
        (25, 3, FOURTH_LINEAR),
        (27, 4, FIFTH_LINEAR),
    ]);
}

#[test]
fn atlas_nonlinear_histories_verify_each_historical_prefix() {
    for rows in [NOTIFY, AGENTS, SANDBOXES] {
        assert_imports(rows);
        for &(id, _, _) in rows {
            let (mut tree, atlas) = fixture(rows);
            tree.files.get_mut(&id).unwrap().sql.replace_range(..1, "c");
            let err = reconcile(&tree.files, &BTreeMap::new(), &atlas, &BTreeMap::new(), &[])
                .err()
                .expect("a one-byte change to any applied SQL file must be rejected");
            assert!(err.contains("Atlas checksum drift"), "{err}");
        }
    }
}

#[test]
fn atlas_rejects_wrong_hashes_and_missing_files() {
    let (mut tree, mut atlas) = fixture(NOTIFY);
    let wrong_hash = atlas[&25].hash.clone();
    let old_hash = std::mem::replace(&mut atlas.get_mut(&24).unwrap().hash, wrong_hash);
    assert_eq!(
        reconcile(&tree.files, &BTreeMap::new(), &atlas, &BTreeMap::new(), &[],)
            .err()
            .as_deref(),
        Some("Atlas checksum drift or unsupported revision lineage for migration 24")
    );
    atlas.get_mut(&24).unwrap().hash = old_hash;
    tree.files.remove(&24);
    assert_eq!(
        reconcile(&tree.files, &BTreeMap::new(), &atlas, &BTreeMap::new(), &[],)
            .err()
            .as_deref(),
        Some("legacy migration 24 is missing locally; supply the complete history")
    );
}

#[test]
fn atlas_baseline_adopts_exact_skipped_prefix_and_verifies_executed_rows() {
    let (mut tree, mut atlas) = fixture(&[(22, 1, FIRST), (23, 2, SECOND), (24, 3, THIRD_LINEAR)]);
    atlas.remove(&22);
    atlas.get_mut(&23).unwrap().hash = None;
    // The squashed Drizzle script is no longer part of the Atlas source.
    let retired = [(1700000000000, "retired".into())];
    let check = |tree: &SourceTree, atlas: &BTreeMap<i64, AtlasRevision>| {
        let report = reconcile(
            &tree.files,
            &BTreeMap::new(),
            atlas,
            &BTreeMap::new(),
            &retired,
        )?;
        Ok::<_, String>((
            report.imports,
            report
                .pending
                .iter()
                .map(|f| f.id.clone())
                .collect::<Vec<_>>(),
        ))
    };
    tree.files.remove(&21);
    assert_eq!(
        check(&tree, &atlas).unwrap(),
        (
            vec![
                (22, Source::AtlasBaseline),
                (23, Source::AtlasBaseline),
                (24, Source::Atlas)
            ],
            vec![]
        )
    );
    for id in [22, 23, 24] {
        let file = tree.files.get_mut(&id).unwrap();
        file.sql.push(' ');
        assert!(check(&tree, &atlas)
            .unwrap_err()
            .contains("Atlas checksum drift"));
        tree.files.get_mut(&id).unwrap().sql.pop();
    }
    atlas.get_mut(&24).unwrap().executed_at_us = 1;
    assert!(check(&tree, &atlas)
        .unwrap_err()
        .contains("must be the first revision"));
}

#[test]
fn atlas_baseline_without_a_later_hash_requires_exact_pins() {
    let (mut tree, mut atlas) = fixture(&[(22, 1, FIRST)]);
    tree.files.remove(&21);
    atlas.get_mut(&22).unwrap().hash = None;
    let check = |tree: &SourceTree| {
        reconcile(&tree.files, &BTreeMap::new(), &atlas, &BTreeMap::new(), &[])
            .map(|report| report.imports)
    };
    assert!(check(&tree)
        .unwrap_err()
        .contains("Atlas baseline has no checksum"));
    let file = &tree.files[&22];
    let pin = serde_json::json!([{
        "file": file.file, "sha256": file.sha256, "findings": [],
        "atlas_baseline": true, "justification": "Verified against archived cutover source"
    }])
    .to_string();
    let load = |bytes: String| {
        SourceTree::from_blobs(vec![(file.file.clone(), bytes)], Some(pin.as_bytes()))
    };
    let pinned = load(file.sql.clone()).unwrap();
    assert_eq!(check(&pinned).unwrap(), [(22, Source::AtlasBaseline)]);
    assert!(load(format!("{} ", file.sql))
        .err()
        .unwrap()
        .contains("checksum drift"));
    assert_eq!(
        reconcile(
            &pinned.files,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &[],
        )
        .unwrap()
        .pending[0]
            .id,
        "22"
    );
}

#[test]
fn drizzle_import_requires_the_exact_ordered_prefix() {
    let (mut tree, _) = fixture(&[(22, 1, FIRST), (23, 2, SECOND), (24, 3, THIRD_LINEAR)]);
    tree.files.remove(&21);
    let mut drizzle = [
        (1700000000000, tree.files[&22].sha256.clone()),
        (1700000000001, tree.files[&23].sha256.clone()),
    ];
    let check = |rows: &[(i64, String)]| {
        reconcile(
            &tree.files,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            rows,
        )
    };
    let report = check(&drizzle).unwrap();
    assert_eq!(
        report.imports,
        [(22, Source::Drizzle), (23, Source::Drizzle)]
    );
    assert_eq!(report.pending[0].id, "24");
    drizzle.swap(0, 1);
    assert!(check(&drizzle)
        .err()
        .unwrap()
        .contains("journal timestamps"));
    drizzle.swap(0, 1);
    drizzle[1].1 = tree.files[&24].sha256.clone();
    assert!(check(&drizzle)
        .err()
        .unwrap()
        .contains("checksum or journal order mismatch for migration 23"));
}

#[test]
fn drizzle_import_stops_once_native_history_exists() {
    let tree = SourceTree::from_blobs(
        vec![
            ("1_first.sql".into(), "SELECT 1;".into()),
            ("2_second.sql".into(), "SELECT 2;".into()),
        ],
        None,
    )
    .unwrap();
    let rows = [
        (1700000000000, tree.files[&1].sha256.clone()),
        (1700000000001, tree.files[&2].sha256.clone()),
    ];
    let check = |canonical: &BTreeMap<i64, Recorded>| {
        reconcile(
            &tree.files,
            canonical,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &rows,
        )
    };
    assert_eq!(
        check(&BTreeMap::new()).unwrap().imports,
        [(1, Source::Drizzle), (2, Source::Drizzle)]
    );
    let canonical = BTreeMap::from([(
        1,
        Recorded {
            sha256: tree.files[&1].sha256.clone(),
            source: Source::Drizzle,
            done: true,
        },
    )]);
    assert_eq!(
        check(&canonical).err().as_deref(),
        Some("legacy migration 2 appeared after cutover; stop the legacy writer")
    );
}
