use super::*;
use std::{
    collections::BTreeSet,
    io::{self, Write},
    time::{Duration, Instant},
};

// Keep in sync with sylphx-migration-seal's lock_retry across Cargo workspaces.
pub(super) struct ApplyRetryPolicy {
    pub(super) max_attempts: u32,
    pub(super) max_budget: Duration,
    pub(super) base_backoff: Duration,
    pub(super) max_backoff: Duration,
}

impl Default for ApplyRetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 40,
            max_budget: Duration::from_secs(420),
            base_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(4),
        }
    }
}

fn is_retryable_lock_error(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    if lower.contains("incomplete concurrent") || lower.contains("reconcile-concurrent-index") {
        return false;
    }
    lower.contains("55p03")
        || lower.contains("lock_not_available")
        || lower.contains("canceling statement due to lock timeout")
        || lower.contains("40p01")
        || lower.contains("deadlock detected")
}

pub(super) fn snapshot(tree: &SourceTree) -> Result<tempfile::TempDir> {
    stage(tree.forward_sql())
}

fn takeover_snapshot(
    tree: &SourceTree,
    versions: &BTreeSet<i64>,
) -> Result<(tempfile::TempDir, BTreeSet<String>)> {
    if versions.is_empty() {
        return Err(Failure::Refused(
            "takeover requires verified legacy receipts".into(),
        ));
    }
    let files: Vec<_> = tree
        .forward_sql()
        .filter(|(id, _, _)| versions.contains(id))
        .collect();
    if files.len() != versions.len() {
        return Err(Failure::Refused(
            "missing migration file for verified legacy receipt".into(),
        ));
    }
    let names = files
        .iter()
        .map(|(_, name, _)| (*name).to_string())
        .collect();
    Ok((stage(files)?, names))
}

fn takeover_baseline(
    tree: &SourceTree,
    path: &Path,
    legacy_names: &BTreeSet<String>,
) -> Result<tempfile::TempDir> {
    tree.verify_baseline_path(path).map_err(Failure::Refused)?;
    let bytes =
        fs::read(path).map_err(|_| Failure::Refused("cannot read legacy lint baseline".into()))?;
    let entries: Vec<serde_json::Value> = serde_json::from_slice(&bytes).map_err(|_| {
        Failure::Refused(
            "invalid legacy lint baseline; expected a JSON array of reviewed files".into(),
        )
    })?;
    let filtered: Vec<serde_json::Value> = entries
        .into_iter()
        .filter(|entry| {
            entry
                .get("file")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|file| legacy_names.contains(file))
        })
        .collect();
    let dir = tempfile::tempdir()
        .map_err(|_| Failure::Refused("cannot stage takeover legacy lint baseline".into()))?;
    let serialized = serde_json::to_vec(&filtered)
        .map_err(|_| Failure::Refused("cannot encode takeover legacy lint baseline".into()))?;
    fs::write(dir.path().join("legacy-lint-baseline.json"), serialized)
        .map_err(|_| Failure::Refused("cannot write takeover legacy lint baseline".into()))?;
    Ok(dir)
}

fn stage<'a>(
    files: impl IntoIterator<Item = (i64, &'a str, &'a str)>,
) -> Result<tempfile::TempDir> {
    let snapshot =
        tempfile::tempdir().map_err(|_| Failure::Refused("cannot stage migration files".into()))?;
    for (_, name, sql) in files {
        fs::write(snapshot.path().join(name), sql)
            .map_err(|_| Failure::Refused("cannot write migration files".into()))?;
    }
    Ok(snapshot)
}

impl LegacyOptions<'_> {
    pub(super) fn execute(
        self,
        tree: &SourceTree,
        connection: &ConnectionArgs,
        binary: &Path,
        outcome: VerifyOutcome,
        roles: &[String],
        apply_extra: &[OsString],
    ) -> Result<()> {
        self.execute_with_retry_policy(
            tree,
            connection,
            binary,
            outcome,
            roles,
            apply_extra,
            ApplyRetryPolicy::default(),
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "tests inject retry timing independently of migration inputs"
    )]
    pub(super) fn execute_with_retry_policy(
        self,
        tree: &SourceTree,
        connection: &ConnectionArgs,
        binary: &Path,
        outcome: VerifyOutcome,
        roles: &[String],
        apply_extra: &[OsString],
        policy: ApplyRetryPolicy,
    ) -> Result<()> {
        if !binary.is_file() && binary.components().count() > 1 {
            return Err(Failure::Refused(format!(
                "missing required migration binary {}",
                binary.display()
            )));
        }
        let snapshot = snapshot(tree)?;
        if outcome.needs_import {
            let (action, table) = match outcome.kind {
                TakeoverKind::Sha256 => ("import-sha256", "public._sylphx_migrations"),
                TakeoverKind::Atlas(table) => ("import-atlas", table),
                TakeoverKind::Sqlx => ("import-sqlx", "public._sqlx_migrations"),
                TakeoverKind::None => {
                    return Err(Failure::Refused("missing takeover source".into()))
                }
            };
            let (takeover, legacy_names) = takeover_snapshot(tree, &outcome.legacy_versions)?;
            let extra: [OsString; 2] = ["--source-table".into(), table.into()];
            let mut command =
                connection.command_with_extra(binary, action, takeover.path(), roles, &extra);
            let _baseline_dir = if let Some(path) = self.baseline {
                let dir = takeover_baseline(tree, path, &legacy_names)?;
                let filtered_path = dir.path().join("legacy-lint-baseline.json");
                let import_options = LegacyOptions {
                    baseline: Some(&filtered_path),
                    sequential: self.sequential,
                };
                import_options.add_args(tree, action, &mut command);
                Some(dir)
            } else {
                self.add_args(tree, action, &mut command);
                None
            };
            run_child(&mut command)?;
        }
        let started = Instant::now();
        let max_attempts = policy.max_attempts.max(1);
        let mut backoff = policy.base_backoff.min(policy.max_backoff);
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut command =
                connection.command_with_extra(binary, "apply", snapshot.path(), roles, apply_extra);
            self.prepare(tree, "apply", &mut command)?;
            let output = command
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .map_err(|e| Failure::Refused(format!("cannot execute data-migrate: {e}")))?;
            let _ = io::stderr().write_all(&output.stderr);
            if output.status.success() {
                return Ok(());
            }
            if !output.stdout.is_empty() {
                let _ = io::stderr().write_all(&output.stdout);
            }
            if attempt >= max_attempts {
                return child_result(output.status);
            }
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let elapsed = started.elapsed();
            if elapsed >= policy.max_budget || !is_retryable_lock_error(&combined) {
                return child_result(output.status);
            }
            let delay = backoff.min(policy.max_budget - elapsed);
            eprintln!("sylphx-migrate: lock contention detected (attempt {attempt}/{max_attempts}); retrying in {}ms", delay.as_millis());
            std::thread::sleep(delay);
            backoff = backoff.saturating_mul(2).min(policy.max_backoff);
        }
    }
}

#[cfg(all(test, unix))]
mod takeover_tests {
    use super::super::tests::TLS_URL;
    use super::*;

    fn run_takeover(kind: TakeoverKind, ids: &[i64], count: i64) -> (Result<()>, String) {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let binary = tmp.path().join("data-migrate");
        fs::write(
            &binary,
            r#"#!/bin/sh
set -eu
[ "$2" = --dir ]
exec >> "$0.log"
case " $* " in
    " apply "*" --statement-timeout-ms 300000 "*) ;;
    " apply "*|*" --statement-timeout-ms "*) exit 1 ;;
esac
echo "$1"
for f in "$3"/*.sql; do
    echo "$(basename "$f"):$(cat "$f")"
done
"#,
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let files = (1..=count)
            .map(|id| (format!("{id}_step.sql"), format!("SELECT {id};")))
            .collect();
        let tree = SourceTree::from_blobs(files, None).unwrap();
        let outcome = VerifyOutcome {
            legacy_exists: kind == TakeoverKind::Sha256,
            kind,
            needs_import: true,
            legacy_versions: ids.iter().copied().collect(),
        };
        let conn = ConnectionArgs::parse(TLS_URL).unwrap();
        let extra = sealed_statement_timeout_args(None).unwrap();
        let result = LegacyOptions::default().execute(&tree, &conn, &binary, outcome, &[], &extra);
        (
            result,
            fs::read_to_string(binary.with_extension("log")).unwrap_or_default(),
        )
    }

    #[test]
    fn import_only_receipts_then_apply_entire_tree() {
        let legacy = "1_step.sql:SELECT 1;\n2_step.sql:SELECT 2;\n";
        for (kind, action) in [
            (TakeoverKind::Sha256, "import-sha256"),
            (TakeoverKind::Sqlx, "import-sqlx"),
            (
                TakeoverKind::Atlas("public.atlas_schema_revisions"),
                "import-atlas",
            ),
        ] {
            for (count, pending) in [(2, ""), (3, "3_step.sql:SELECT 3;\n")] {
                let (result, log) = run_takeover(kind, &[1, 2], count);
                result.unwrap();
                assert_eq!(log, format!("{action}\n{legacy}apply\n{legacy}{pending}"));
            }
        }
    }

    #[test]
    fn incomplete_takeover_inputs_refuse_before_launch() {
        for ids in [&[][..], &[1, 3]] {
            let (result, log) = run_takeover(TakeoverKind::Sha256, ids, 2);
            assert!(matches!(result, Err(Failure::Refused(_))));
            assert!(log.is_empty());
        }
    }

    #[test]
    fn takeover_filters_legacy_lint_baseline_to_imported_versions_only() {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let binary = tmp.path().join("data-migrate");
        fs::write(
            &binary,
            r#"#!/bin/sh
set -eu
action="$1"
baseline=""
while [ $# -gt 0 ]; do
    if [ "$1" = "--legacy-lint-baseline" ]; then
        baseline="$2"
        shift 2
    else
        shift
    fi
done
printf '%s:%s\n' "$action" "$(cat "$baseline")" >> "$0.log"
"#,
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();

        let s1 = "CREATE FUNCTION f1() RETURNS void LANGUAGE sql AS 'SELECT 1';";
        let s2 = "CREATE FUNCTION f2() RETURNS void LANGUAGE sql AS 'SELECT 2';";
        let sha1 = format!("{:x}", Sha256::digest(s1.as_bytes()));
        let sha2 = format!("{:x}", Sha256::digest(s2.as_bytes()));
        let baseline = serde_json::json!([
            {
                "file": "1_legacy.sql",
                "sha256": sha1,
                "findings": [{"line": 1, "rule_id": "MIG002"}],
                "justification": "legacy function"
            },
            {
                "file": "2_pending.sql",
                "sha256": sha2,
                "findings": [{"line": 1, "rule_id": "MIG002"}],
                "justification": "pending function"
            }
        ]);
        let baseline_bytes = serde_json::to_vec(&baseline).unwrap();
        let baseline_path = tmp.path().join("migrate-legacy-lint.json");
        fs::write(&baseline_path, &baseline_bytes).unwrap();

        let tree = SourceTree::from_blobs(
            vec![
                ("1_legacy.sql".into(), s1.into()),
                ("2_pending.sql".into(), s2.into()),
            ],
            Some(&baseline_bytes),
        )
        .unwrap();
        let outcome = VerifyOutcome {
            legacy_exists: true,
            kind: TakeoverKind::Sha256,
            needs_import: true,
            legacy_versions: [1].into_iter().collect(),
        };
        let conn = ConnectionArgs::parse(TLS_URL).unwrap();
        let options = LegacyOptions {
            baseline: Some(&baseline_path),
            sequential: false,
        };
        options
            .execute(&tree, &conn, &binary, outcome, &[], &[])
            .unwrap();

        let log = fs::read_to_string(binary.with_extension("log")).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("import-sha256:"));
        assert!(lines[0].contains("1_legacy.sql"));
        assert!(!lines[0].contains("2_pending.sql"));
        assert!(lines[1].starts_with("apply:"));
        assert!(lines[1].contains("1_legacy.sql"));
        assert!(lines[1].contains("2_pending.sql"));
    }
}
