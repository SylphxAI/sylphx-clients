//! Standalone pure-Rust Sylphx PostgreSQL schema migrator binary.
//!
//! Fast, zero-SDK-dependency entrypoint for both canonical `public._sylphx_migrations`
//! operations (`lint`, `plan`, `status`, `apply`) and the root platform migrator
//! (`platform status|apply|validate`).
use std::{
    env,
    path::{Path, PathBuf},
    process::ExitCode,
};

use sylphx_migrate::{
    platform::{self, ApplyOptions, ExecOrder, TxMode},
    Apply, SourceTree,
};

fn usage() -> &'static str {
    "Usage:
  sylphx-migrate lint --dir <DIR> [--legacy-lint-baseline <FILE>]
  sylphx-migrate plan --dir <DIR> [--legacy-lint-baseline <FILE>] [--url <URL>]
  sylphx-migrate status --dir <DIR> [--legacy-lint-baseline <FILE>] [--url <URL>]
  sylphx-migrate apply --dir <DIR> [--legacy-lint-baseline <FILE>] [--url <URL>] [--allow-superuser] [--before <ID>] [--through <ID>]
  sylphx-migrate platform status --dir <DIR> [--revisions-schema <SCHEMA>] [--url <URL>] [--format <FMT>]
  sylphx-migrate platform apply --dir <DIR> [--revisions-schema <SCHEMA>] [--tx-mode auto|file|none] [--exec-order non-linear|linear] [--lock-timeout <DUR>] [--count <N>] [--before <ID>] [--through <ID>] [--dry-run] [--allow-dirty] [--url <URL>]
  sylphx-migrate platform validate --dir <DIR> [--dev-url <URL>]
  sylphx-migrate version"
}

fn next_arg(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn strip_file_scheme(raw: &str) -> PathBuf {
    PathBuf::from(raw.strip_prefix("file://").unwrap_or(raw))
}

fn require_url(explicit: Option<String>) -> Result<String, String> {
    if let Some(url) = explicit {
        return Ok(url);
    }
    env::var("DATABASE_URL")
        .map_err(|_| "set --url or DATABASE_URL for the target PostgreSQL database".to_string())
}

fn write_json<T: serde::Serialize>(value: &T) -> Result<(), String> {
    let text =
        serde_json::to_string_pretty(value).map_err(|e| format!("cannot serialize report: {e}"))?;
    println!("{text}");
    Ok(())
}

async fn run_native(action: &str, args: &[String]) -> Result<i32, String> {
    let mut dir: Option<PathBuf> = None;
    let mut baseline: Option<PathBuf> = None;
    let mut url: Option<String> = None;
    let mut allow_superuser = false;
    let mut before: Option<i64> = None;
    let mut through: Option<i64> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => dir = Some(strip_file_scheme(&next_arg(args, &mut i, "--dir")?)),
            "--legacy-lint-baseline" => {
                baseline = Some(PathBuf::from(next_arg(
                    args,
                    &mut i,
                    "--legacy-lint-baseline",
                )?))
            }
            "--url" => url = Some(next_arg(args, &mut i, "--url")?),
            "--allow-superuser" => allow_superuser = true,
            "--before" => {
                let raw = next_arg(args, &mut i, "--before")?;
                before = Some(
                    raw.parse::<i64>()
                        .map_err(|_| format!("invalid --before ID: {raw}"))?,
                );
            }
            "--through" => {
                let raw = next_arg(args, &mut i, "--through")?;
                through = Some(
                    raw.parse::<i64>()
                        .map_err(|_| format!("invalid --through ID: {raw}"))?,
                );
            }
            other => return Err(format!("unknown argument for {action}: {other}")),
        }
        i += 1;
    }

    let dir = dir.ok_or_else(|| format!("{action} requires --dir <DIR>"))?;
    let mut tree = SourceTree::load(&dir, baseline.as_deref())?;
    if let Some(id) = before {
        tree = tree.retain_up_to(id, false);
    }
    if let Some(id) = through {
        tree = tree.retain_up_to(id, true);
    }

    if action == "lint" {
        let diagnostics = tree.lint();
        write_json(&serde_json::json!({ "diagnostics": diagnostics }))?;
        return Ok(if diagnostics.is_empty() { 0 } else { 1 });
    }

    let url = require_url(url)?;
    let mut db = platform::connect_platform(&url).await?;
    // Match canonical native session defaults for non-platform runs.
    sqlx::Executor::execute(
        &mut db,
        "SET search_path = public; SET standard_conforming_strings = on",
    )
    .await
    .map_err(|e| format!("cannot initialize migration session: {e}"))?;

    match action {
        "apply" => match tree.apply_ci(&mut db, allow_superuser).await? {
            Apply::Applied(report) => {
                write_json(&report)?;
                Ok(0)
            }
            Apply::LintFailed(diagnostics) => {
                write_json(&serde_json::json!({ "diagnostics": diagnostics }))?;
                Ok(1)
            }
        },
        "plan" => {
            let report = tree.inspect(&mut db).await?;
            write_json(&report.pending)?;
            Ok(0)
        }
        "status" => {
            let report = tree.inspect(&mut db).await?;
            write_json(&report)?;
            Ok(0)
        }
        other => Err(format!("unknown subcommand: {other}")),
    }
}

async fn run_platform(args: &[String]) -> Result<i32, String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(usage().into());
    };
    let rest = &args[1..];
    match sub {
        "status" => {
            let mut dir = PathBuf::from("atlas/migrations");
            let mut revisions_schema = "public".to_owned();
            let mut url: Option<String> = None;
            let mut next_only = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--dir" => dir = strip_file_scheme(&next_arg(rest, &mut i, "--dir")?),
                    "--revisions-schema" => {
                        revisions_schema = next_arg(rest, &mut i, "--revisions-schema")?
                    }
                    "--url" => url = Some(next_arg(rest, &mut i, "--url")?),
                    "--format" => {
                        let fmt = next_arg(rest, &mut i, "--format")?;
                        if fmt.contains(".Next") {
                            next_only = true;
                        } else {
                            return Err(format!("unsupported --format template: {fmt}"));
                        }
                    }
                    other => return Err(format!("unknown argument for platform status: {other}")),
                }
                i += 1;
            }
            let url = require_url(url)?;
            let mut db = platform::connect_platform(&url).await?;
            let output = platform::status(&mut db, &dir, &revisions_schema, next_only).await?;
            println!("{output}");
            Ok(0)
        }
        "apply" => {
            let mut dir = PathBuf::from("atlas/migrations");
            let mut url: Option<String> = None;
            let mut opts = ApplyOptions::default();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--dir" => dir = strip_file_scheme(&next_arg(rest, &mut i, "--dir")?),
                    "--url" => url = Some(next_arg(rest, &mut i, "--url")?),
                    "--revisions-schema" => {
                        opts.revisions_schema = next_arg(rest, &mut i, "--revisions-schema")?
                    }
                    "--tx-mode" => {
                        let mode = next_arg(rest, &mut i, "--tx-mode")?;
                        opts.tx_mode = match mode.as_str() {
                            "auto" => TxMode::Auto,
                            "file" => TxMode::File,
                            "none" => TxMode::None,
                            _ => return Err(format!("invalid --tx-mode: {mode}")),
                        };
                    }
                    "--exec-order" => {
                        let order = next_arg(rest, &mut i, "--exec-order")?;
                        opts.exec_order = match order.as_str() {
                            "non-linear" => ExecOrder::NonLinear,
                            "linear" => ExecOrder::Linear,
                            _ => return Err(format!("invalid --exec-order: {order}")),
                        };
                    }
                    "--lock-timeout" => {
                        let raw = next_arg(rest, &mut i, "--lock-timeout")?;
                        opts.lock_timeout = platform::parse_duration(&raw)?;
                    }
                    "--count" => {
                        let raw = next_arg(rest, &mut i, "--count")?;
                        opts.count = Some(
                            raw.parse::<usize>()
                                .map_err(|_| format!("invalid --count: {raw}"))?,
                        );
                    }
                    "--before" => {
                        let raw = next_arg(rest, &mut i, "--before")?;
                        opts.before = Some(
                            raw.parse::<i64>()
                                .map_err(|_| format!("invalid --before: {raw}"))?,
                        );
                    }
                    "--through" => {
                        let raw = next_arg(rest, &mut i, "--through")?;
                        opts.through = Some(
                            raw.parse::<i64>()
                                .map_err(|_| format!("invalid --through: {raw}"))?,
                        );
                    }
                    "--dry-run" => opts.dry_run = true,
                    "--allow-dirty" => {}
                    arg if arg.chars().all(|c| c.is_ascii_digit()) => {
                        opts.count = Some(
                            arg.parse::<usize>()
                                .map_err(|_| format!("invalid positional count: {arg}"))?,
                        );
                    }
                    other => return Err(format!("unknown argument for platform apply: {other}")),
                }
                i += 1;
            }
            let url = require_url(url)?;
            let mut db = platform::connect_platform(&url).await?;
            let applied = platform::apply(&mut db, &dir, &opts).await?;
            if applied.is_empty() {
                println!("No migration files to execute");
            } else {
                println!(
                    "Applied {} migration(s): {}",
                    applied.len(),
                    applied.join(", ")
                );
            }
            Ok(0)
        }
        "validate" => {
            let mut dir: Option<PathBuf> = None;
            let mut dev_url: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--dir" => dir = Some(strip_file_scheme(&next_arg(rest, &mut i, "--dir")?)),
                    "--dev-url" => dev_url = Some(next_arg(rest, &mut i, "--dev-url")?),
                    other => {
                        return Err(format!("unknown argument for platform validate: {other}"))
                    }
                }
                i += 1;
            }
            let dir = dir.ok_or_else(|| "platform validate requires --dir <DIR>".to_string())?;
            let count = platform::validate_dir(&dir)?;
            if let Some(url) = dev_url {
                let mut db = platform::connect_platform(&url).await?;
                let opts = ApplyOptions {
                    revisions_schema: "public".into(),
                    tx_mode: TxMode::Auto,
                    exec_order: ExecOrder::NonLinear,
                    ..ApplyOptions::default()
                };
                platform::apply(&mut db, &dir, &opts).await?;
            }
            println!(
                "Validated {count} migration file(s) in {}",
                Path::new(&dir).display()
            );
            Ok(0)
        }
        other => Err(format!("unknown platform subcommand: {other}\n{}", usage())),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        eprintln!("{}", usage());
        return ExitCode::from(2);
    };
    if matches!(cmd, "-h" | "--help" | "help") {
        println!("{}", usage());
        return ExitCode::SUCCESS;
    }
    if cmd == "version" || cmd == "--version" {
        println!("sylphx-migrate {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("cannot start async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    let result = match cmd {
        "lint" | "plan" | "status" | "apply" => rt.block_on(run_native(cmd, &args[1..])),
        "platform" => rt.block_on(run_platform(&args[1..])),
        other => Err(format!("unknown subcommand: {other}\n{}", usage())),
    };

    match result {
        Ok(code) => ExitCode::from(code as u8),
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}
