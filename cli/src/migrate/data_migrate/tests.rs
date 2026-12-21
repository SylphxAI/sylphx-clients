use std::{cell::Cell, ffi::OsStr, fs, path::Path};

use super::*;
use sylphx_migration_seal::{ReleaseTarget, RuntimeRoles, SourceTree};

pub(super) const TLS_URL: &str = "postgresql://fixture_writer:sample%3B%24word@db.example.invalid:6432/fixture?sslmode=verify-full";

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
pub(super) fn write_mock_script(path: &Path, body: &str) {
    use std::io::Write;
    // Write in a short-lived child so no sibling cargo-test fork() ever inherits
    // a writable fd on the script and triggers Linux ETXTBSY on execve.
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 700 \"$1\"", "_"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

#[cfg(unix)]
mod apply_retry {
    use super::*;
    use staging::ApplyRetryPolicy;
    use std::time::Duration;

    fn fast_policy() -> ApplyRetryPolicy {
        ApplyRetryPolicy {
            max_attempts: 3,
            base_backoff: Duration::ZERO,
            ..Default::default()
        }
    }

    fn run(script: &str, policy: ApplyRetryPolicy, expected: usize) -> Result<()> {
        let tmp = tempfile::tempdir().unwrap();
        let binary = tmp.path().join("data-migrate");
        write_mock_script(
            &binary,
            &format!(
                r#"#!/bin/sh
set -eu
echo "$1" >> "$0.log"
attempt=$(wc -l < "$0.log")
{script}
"#
            ),
        );
        let tree =
            SourceTree::from_blobs(vec![("1_step.sql".into(), "SELECT 1;".into())], None).unwrap();
        let outcome = VerifyOutcome {
            legacy_exists: false,
            kind: TakeoverKind::None,
            needs_import: false,
            legacy_versions: Default::default(),
        };
        let conn = ConnectionArgs::parse(TLS_URL).unwrap();
        let result = LegacyOptions::default().execute_with_retry_policy(
            &tree,
            &conn,
            &binary,
            outcome,
            &[],
            &[],
            policy,
        );
        assert_eq!(
            fs::read_to_string(binary.with_extension("log")).unwrap(),
            "apply\n".repeat(expected)
        );
        result
    }

    #[test]
    fn apply_retries_transient_55p03_and_succeeds() {
        run(
            r#"if [ "$attempt" -lt 3 ]; then
    echo 'data-migrate: database rejected migration command (55P03)' >&2
    exit 1
fi"#,
            fast_policy(),
            3,
        )
        .unwrap();
    }

    #[test]
    fn apply_retries_transient_40p01_deadlock_and_succeeds() {
        run(
            r#"if [ "$attempt" -eq 1 ]; then
    echo 'ERROR: deadlock detected (40P01)'
    exit 1
fi"#,
            fast_policy(),
            2,
        )
        .unwrap();
    }

    #[test]
    fn apply_does_not_retry_non_lock_or_incomplete_concurrent_errors() {
        for script in [
            "echo 42501 >&2; exit 1",
            "echo 'incomplete concurrent'; echo 55P03 >&2; exit 1",
            "echo 40P01; echo reconcile-concurrent-index >&2; exit 1",
        ] {
            assert!(matches!(
                run(script, fast_policy(), 1),
                Err(Failure::Exit(1))
            ));
        }
    }

    #[test]
    fn apply_stops_after_max_attempts_and_returns_exit_code() {
        assert!(matches!(
            run("echo 55P03 >&2; exit 2", fast_policy(), 3),
            Err(Failure::Exit(2))
        ));
    }

    #[test]
    fn apply_stops_when_time_budget_is_exhausted() {
        let policy = ApplyRetryPolicy {
            max_budget: Duration::ZERO,
            ..fast_policy()
        };
        assert!(matches!(
            run("echo 55P03 >&2; exit 2", policy, 1),
            Err(Failure::Exit(2))
        ));
    }
}
