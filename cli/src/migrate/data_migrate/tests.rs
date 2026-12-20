use std::{cell::Cell, ffi::OsStr, fs, path::Path};

use super::super::seal::{ReleaseTarget, RuntimeRoles, SourceTree};
use super::*;

const TLS_URL: &str = "postgresql://fixture_writer:sample%3B%24word@db.example.invalid:6432/fixture?sslmode=verify-full";

#[test]
fn sealed_statement_timeout_defaults_and_accepts_bounded_overrides() {
    for (env, expected) in [
        (None, "300000"),
        (Some(""), "300000"),
        (Some("1"), "1"),
        (Some("120000"), "120000"),
        (Some("900000"), "900000"),
    ] {
        assert_eq!(
            sealed_statement_timeout_args(env).unwrap(),
            ["--statement-timeout-ms", expected]
        );
    }
}

#[test]
fn sealed_statement_timeout_refuses_invalid_overrides() {
    for value in ["0", "900001", "abc", "-1", "+1", " 1", "1 ", "4294967296"] {
        assert!(
            matches!(
                sealed_statement_timeout_args(Some(value)),
                Err(Failure::Refused(message)) if message.contains(STATEMENT_TIMEOUT_MS_ENV)
            ),
            "{value}"
        );
    }
}

#[test]
fn missing_malformed_or_mismatched_seal_never_reaches_the_launcher() {
    for seal in [None, Some("not-a-seal")] {
        assert!(matches!(required_seal(seal), Err(Failure::Refused(_))));
    }
    let called = Cell::new(false);
    let result = after_seal(
        Err("native migration plan changed before apply; no writes made".into()),
        |_: ()| {
            called.set(true);
            Ok(())
        },
    );
    assert!(matches!(result, Err(Failure::Refused(_))));
    assert!(!called.get());
}

#[test]
fn tls_url_maps_to_argv_and_password_is_in_child_env_only() {
    let conn = ConnectionArgs::parse(TLS_URL).unwrap();
    let cmd = conn.command(BINARY, "apply", Path::new("/release dir"), &[]);
    assert_eq!(cmd.get_program(), OsStr::new(BINARY));
    assert_eq!(
        cmd.get_args().collect::<Vec<_>>(),
        [
            "apply",
            "--dir",
            "/release dir",
            "--addr",
            "db.example.invalid:6432",
            "--user",
            "fixture_writer",
            "--database",
            "fixture",
            "--password-env",
            PASSWORD_ENV,
            "--tls-ca-cert",
            SYSTEM_CA,
            "--tls-server-name",
            "db.example.invalid",
        ]
    );
    assert_eq!(
        cmd.get_envs()
            .find(|(key, _)| *key == PASSWORD_ENV)
            .unwrap()
            .1,
        Some(OsStr::new("sample;$word"))
    );
    for inherited in [JOB_URL, "DATABASE_URL"] {
        assert_eq!(
            cmd.get_envs().find(|(key, _)| *key == inherited).unwrap().1,
            None
        );
    }
}

#[test]
fn explicit_ca_is_forwarded_and_non_verified_urls_are_refused() {
    let fixture = tempfile::tempdir().unwrap();
    let ca = fixture.path().join("ca file.pem");
    fs::write(&ca, "test path only\n").unwrap();
    let mut url = Url::parse(TLS_URL).unwrap();
    url.query_pairs_mut()
        .append_pair("sslrootcert", ca.to_str().unwrap());
    assert!(ReleaseTarget::parse(url.as_str()).is_err());
    assert!(ReleaseTarget::parse_for_data_migrate(url.as_str()).is_ok());
    let conn = ConnectionArgs::parse(url.as_str()).unwrap();
    let cmd = conn.command(BINARY, "import-sha256", Path::new("/migrations"), &[]);
    assert!(cmd.get_args().any(|arg| arg == ca.as_os_str()));
    assert_eq!(
        cmd.get_args().skip(3).take(2).collect::<Vec<_>>(),
        ["--source-table", "public._sylphx_migrations"]
    );
    for url in [
        TLS_URL.replace("verify-full", "require"),
        TLS_URL.replace("verify-full", "disable"),
        format!("{TLS_URL}&sslrootcert=relative.pem"),
        format!("{TLS_URL}&sslrootcert=/missing/file.pem"),
    ] {
        assert!(ConnectionArgs::parse(&url).is_err());
    }
}

#[test]
fn roles_are_repeated_with_no_shell_interpolation() {
    let conn = ConnectionArgs::parse(TLS_URL).unwrap();
    let roles = ["alpha_role".into(), "$(touch /tmp/not-executed);'\"".into()];
    let cmd = conn.command(BINARY, "apply", Path::new("/migrations"), &roles);
    assert_eq!(
        cmd.get_args().skip(3).take(4).collect::<Vec<_>>(),
        [
            "--runtime-role",
            "alpha_role",
            "--runtime-role",
            "$(touch /tmp/not-executed);'\"",
        ]
    );
    // The public CLI additionally refuses hostile role names in runtime_roles().
    assert!(RuntimeRoles::new(&roles).is_err());
}

#[cfg(unix)]
#[test]
fn preserves_nonzero_exit_code() {
    use std::os::unix::process::ExitStatusExt;
    assert!(child_result(ExitStatus::from_raw(0)).is_ok());
    assert!(matches!(
        child_result(ExitStatus::from_raw(23 << 8)),
        Err(Failure::Exit(23))
    ));
    assert!(matches!(
        child_result(ExitStatus::from_raw(15)),
        Err(Failure::Exit(143))
    ));
}

mod postgres_fixture;

fn legacy_args(files: &[&str], action: &str, options: LegacyOptions<'_>) -> Vec<OsString> {
    let dir = tempfile::tempdir().unwrap();
    for name in files {
        fs::write(dir.path().join(name), "SELECT 1;").unwrap();
    }
    let tree = SourceTree::load(dir.path(), None).unwrap();
    let mut command = Command::new(BINARY);
    options.add_args(&tree, action, &mut command);
    command.get_args().map(OsStr::to_owned).collect()
}

#[test]
fn mixed_forward_ids_enable_sequential_versions_only_on_supported_actions() {
    let files = ["1_init.sql", "10_aff.sql", "20261206064300_acl.sql"];
    for action in ["import-sha256", "import-sqlx", "apply", "plan", "lint"] {
        assert_eq!(
            legacy_args(&files, action, LegacyOptions::default()),
            ["--allow-legacy-sequential-versions"],
            "{action}"
        );
    }
    assert!(legacy_args(&files, "import-atlas", LegacyOptions::default()).is_empty());
}

#[test]
fn timestamp_only_stays_strict_unless_explicitly_requested() {
    let files = ["20261206064300_acl.sql"];
    for action in ["import-sha256", "apply", "plan", "lint"] {
        assert!(legacy_args(&files, action, LegacyOptions::default()).is_empty());
        let args = super::super::command()
            .try_get_matches_from(["migrate", "apply", "--allow-legacy-sequential-versions"])
            .unwrap();
        let sequential = args
            .subcommand()
            .unwrap()
            .1
            .get_flag("allow-legacy-sequential-versions");
        assert_eq!(
            legacy_args(
                &files,
                action,
                LegacyOptions {
                    sequential,
                    baseline: None
                }
            ),
            ["--allow-legacy-sequential-versions"]
        );
    }
    assert!(legacy_args(
        &["10000000_edge.sql", "1_old.down.sql"],
        "apply",
        LegacyOptions::default()
    )
    .is_empty());
}

#[test]
fn baseline_path_is_preserved_through_takeover_and_apply() {
    let path = "/migrate-legacy-lint.json";
    for action in ["import-sha256", "apply", "plan", "lint"] {
        let options = LegacyOptions {
            sequential: false,
            baseline: Some(Path::new(path)),
        };
        assert_eq!(
            legacy_args(&["10_aff.sql"], action, options),
            [
                "--allow-legacy-sequential-versions",
                "--legacy-lint-baseline",
                path
            ]
        );
    }
}

#[test]
fn phase_options_round_trip_without_implicit_flags() {
    for action in ["lint", "plan", "apply"] {
        for flags in [
            &[][..],
            &["--phase", "expand"],
            &["--phase", "contract"],
            &["--allow-contract"],
            &["--phase", "contract", "--allow-contract"],
        ] {
            let matches = super::super::command()
                .try_get_matches_from(["migrate", action].iter().chain(flags))
                .unwrap();
            let args = matches.subcommand_matches(action).unwrap();
            let extra = phase_args(args, false).unwrap();
            assert_eq!(extra, flags);
            if action != "lint" {
                let cmd = ConnectionArgs::parse(TLS_URL).unwrap().command_with_extra(
                    BINARY,
                    action,
                    Path::new("/sql"),
                    &[],
                    &extra,
                );
                assert_eq!(
                    cmd.get_args()
                        .skip(3)
                        .take_while(|arg| *arg != "--addr")
                        .collect::<Vec<_>>(),
                    flags
                );
            }
        }
        let error = super::super::command()
            .try_get_matches_from(["migrate", action, "--phase", "drain"])
            .unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
        assert!(error.to_string().contains("expand, contract"));
    }
}

#[test]
fn controller_phase_cannot_be_overridden_or_broadened() {
    assert_eq!(
        resolve_phase(None, false, Some("contract")).unwrap(),
        ["--phase", "contract", "--allow-contract"]
    );
    assert_eq!(
        resolve_phase(None, false, Some("expand")).unwrap(),
        ["--phase", "expand"]
    );
    assert!(resolve_phase(None, false, Some("bad")).is_err());
    assert!(resolve_phase(Some("contract"), true, Some("expand")).is_err());
    assert!(resolve_phase(None, true, Some("expand")).is_err());
    assert!(resolve_phase(Some("expand"), true, None).is_err());
    for prefix in [
        &["migrate", "plan", "--release"][..],
        &["migrate", "apply", "--release-seal", &"a".repeat(64)],
        &["migrate", "apply", "--engine", "data-migrate"],
        &["migrate", "status"],
    ] {
        for flags in [&["--allow-contract"][..], &["--phase", "contract"]] {
            assert!(super::super::command()
                .try_get_matches_from(prefix.iter().chain(flags))
                .is_err());
        }
    }
}

#[test]
fn plan_output_must_reference_unique_staged_versions() {
    let tree = SourceTree::from_blobs(
        vec![("1_test.sql".into(), "CREATE TABLE t(id int);".into())],
        None,
    )
    .unwrap();
    assert_eq!(
        pending_json(&tree, b"pending_versions: none\n").unwrap(),
        serde_json::json!([])
    );
    for malformed in ["", "pending_versions: 1, 1", "pending_versions: 2"] {
        assert!(pending_json(&tree, malformed.as_bytes()).is_err());
    }
}
#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
#[test]
fn incomplete_takeover_inputs_refuse_before_launch() {
    for ids in [&[][..], &[1, 3]] {
        let (result, log) = run_takeover(TakeoverKind::Sha256, ids, 2);
        assert!(matches!(result, Err(Failure::Refused(_))));
        assert!(log.is_empty());
    }
}

#[cfg(unix)]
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
