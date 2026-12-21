//! Local PostgreSQL migration porcelain.
mod data_migrate;

use crate::Failure;
use clap::{value_parser, Arg, ArgMatches, Command};
use serde::Deserialize;
use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};
use sylphx_migration_seal::{ReceiptReader, ReleaseTarget, RuntimeRoles, SourceTree};
type Result<T> = std::result::Result<T, String>;

pub(crate) fn command() -> Command {
    Command::new("migrate")
        .about("Plan, lint, apply or inspect PostgreSQL schema migrations (JSON output)")
        .subcommand_required(true)
        .arg(
            Arg::new("config")
                .long("config")
                .global(true)
                .value_parser(value_parser!(PathBuf))
                .value_name("PATH")
                .help("Path to sylphx.toml (default: ./sylphx.toml)"),
        )
        .arg(
            Arg::new("dir")
                .long("dir")
                .global(true)
                .value_parser(value_parser!(PathBuf))
                .conflicts_with("config")
                .value_name("PATH")
                .help("Use this SQL directory instead of a manifest"),
        )
        .arg(
            Arg::new("legacy-lint-baseline")
                .long("legacy-lint-baseline")
                .global(true)
                .value_parser(value_parser!(PathBuf))
                .value_name("PATH")
                .help("Validate reviewed legacy findings and replay options pinned to whole-file SHA-256"),
        )
        .arg(
            Arg::new("allow-legacy-sequential-versions")
                .long("allow-legacy-sequential-versions")
                .global(true)
                .action(clap::ArgAction::SetTrue)
                .help("Allow legacy sequential migration IDs (automatic for forward IDs below 10000000)"),
        )
        .subcommands([
            phase_command("plan")
                .about("Read target history and list local SQL pending execution")
                .arg(
                    Arg::new("release")
                        .long("release")
                        .conflicts_with_all(["phase", "allow-contract"])
                        .action(clap::ArgAction::SetTrue)
                        .hide(true),
                )
                .arg(runtime_role_arg().requires("release"))
                .arg(explicit_runtime_acl_arg().requires("release"))
                .arg(receipt_reader_arg().requires("release")),
            phase_command("lint").about("Lint SQL without contacting PostgreSQL"),
            phase_command("apply")
                .about("Lint and execute pending SQL against DATABASE_URL via data-migrate")
                .arg(
                    Arg::new("release-seal")
                        .long("release-seal")
                        .conflicts_with_all(["phase", "allow-contract"])
                        .hide(true),
                )
                .arg(
                    Arg::new("engine")
                        .long("engine")
                        .conflicts_with_all(["phase", "allow-contract"])
                        .value_parser(["data-migrate"])
                        .help("Canonical migration engine (data-migrate)"),
                )
                .arg(runtime_role_arg())
                .arg(explicit_runtime_acl_arg())
                .arg(receipt_reader_arg().requires("release-seal")),
            Command::new("status").about("Read target history and reconcile it with local SQL"),
        ])
}

// Release plans seal the full tree. Only the controller selects a sealed job's phase.
fn phase_command(action: &'static str) -> Command {
    Command::new(action)
        .arg(
            Arg::new("phase")
                .long("phase")
                .value_parser(["expand", "contract"])
                .help("Select a data-migrate phase for an unsealed migration"),
        )
        .arg(
            Arg::new("allow-contract")
                .long("allow-contract")
                .action(clap::ArgAction::SetTrue)
                .help("Permit contract migrations without requiring a phase filter"),
        )
}

fn receipt_reader_arg() -> Arg {
    Arg::new("receipt-reader")
        .long("receipt-reader")
        .value_parser(["basic", "with-source"])
        .help("Grant verified release runtime roles column-only migration receipt reads")
}

fn explicit_runtime_acl_arg() -> Arg {
    Arg::new("explicit-runtime-acl")
        .long("explicit-runtime-acl")
        .action(clap::ArgAction::SetTrue)
        .help("Use migration SQL for object privileges; runtime roles authorize recipients, not automatic grants")
}

fn runtime_role_arg() -> Arg {
    Arg::new("grant-runtime-role")
        .long("grant-runtime-role")
        .action(clap::ArgAction::Append)
        .value_name("ROLE")
        .help("Name a verified runtime login (repeatable; falls back to SYLPHX_MIGRATE_RUNTIME_ROLES). With --explicit-runtime-acl this authorizes recipients without granting object access")
}

fn runtime_roles(args: &ArgMatches, fallback: Option<OsString>) -> Result<RuntimeRoles> {
    if let Some(explicit) = args.get_many::<String>("grant-runtime-role") {
        return RuntimeRoles::new(explicit);
    }
    match fallback {
        None => Ok(RuntimeRoles::default()),
        Some(roles) => RuntimeRoles::new(
            roles
                .to_str()
                .ok_or("SYLPHX_MIGRATE_RUNTIME_ROLES must be UTF-8")?
                .split(','),
        ),
    }
}

fn receipt_reader_opt(args: &ArgMatches) -> std::result::Result<Option<ReceiptReader>, Failure> {
    match args.get_one::<String>("receipt-reader").map(String::as_str) {
        Some("basic") => Ok(Some(ReceiptReader::Basic)),
        Some("with-source") => Ok(Some(ReceiptReader::WithSource)),
        Some(_) => Err(Failure::Usage("invalid receipt-reader projection".into())),
        None => Ok(None),
    }
}

#[derive(Deserialize)]
struct Manifest {
    database: Database,
}
#[derive(Deserialize)]
struct Database {
    migrations: MigrationConfig,
}
#[derive(Deserialize)]
struct MigrationConfig {
    engine: String,
    dir: PathBuf,
}

fn config_dir(path: &Path) -> Result<PathBuf> {
    let source =
        fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    // Do not echo TOML deserialization errors: a manifest can contain secrets.
    let config: Manifest = toml::from_str(&source).map_err(|_| {
        "manifest must declare [database.migrations] with engine and dir".to_string()
    })?;
    if config.database.migrations.engine != "sylphx" {
        return Err("manifest must opt in with [database.migrations] engine = \"sylphx\"".into());
    }
    let dir = config.database.migrations.dir;
    if dir.as_os_str().is_empty()
        || dir.is_absolute()
        || dir
            .components()
            .any(|p| p == std::path::Component::ParentDir)
    {
        return Err(
            "database.migrations.dir must be a non-empty project-relative directory".into(),
        );
    }
    Ok(path.parent().unwrap_or_else(|| Path::new(".")).join(dir))
}

fn write_json<T: serde::Serialize>(value: &T) -> std::result::Result<(), Failure> {
    println!(
        "{}",
        serde_json::to_string_pretty(value)
            .map_err(|_| Failure::Refused("cannot encode migration report".into()))?
    );
    Ok(())
}

pub(crate) async fn run(args: &ArgMatches) -> std::result::Result<(), Failure> {
    let (action, args) = args.subcommand().expect("requires a migration subcommand");
    let dir = match args.get_one::<PathBuf>("dir") {
        Some(dir) => dir.clone(),
        None => config_dir(
            args.get_one::<PathBuf>("config")
                .map(PathBuf::as_path)
                .unwrap_or(Path::new("sylphx.toml")),
        )
        .map_err(Failure::Usage)?,
    };
    let baseline = args
        .get_one::<PathBuf>("legacy-lint-baseline")
        .map(PathBuf::as_path);

    let legacy = data_migrate::LegacyOptions {
        baseline,
        sequential: args.get_flag("allow-legacy-sequential-versions"),
    };
    if action == "apply" {
        let seal_arg = args.get_one::<String>("release-seal").map(String::as_str);
        let roles = runtime_roles(args, std::env::var_os("SYLPHX_MIGRATE_RUNTIME_ROLES"))
            .map_err(Failure::Usage)?;
        let reader = receipt_reader_opt(args)?;
        let explicit_acl = args.get_flag("explicit-runtime-acl");
        if seal_arg.is_some() || args.get_one::<String>("engine").is_some() {
            let report =
                data_migrate::run_sealed_json(seal_arg, &dir, legacy, roles, reader, explicit_acl)
                    .await?;
            return write_json(&report);
        }
        let phase = data_migrate::phase_args(args, true)?;
        let report =
            data_migrate::run_unsealed_json(&dir, legacy, roles, reader, explicit_acl, phase)
                .await?;
        return write_json(&report);
    }

    let files = SourceTree::load(&dir, baseline).map_err(Failure::Usage)?;
    if matches!(action, "lint" | "plan") {
        let phase = data_migrate::phase_args(args, false)?;
        if !phase.is_empty() {
            return write_json(&legacy.preview(&files, action, &phase)?);
        }
    }
    if action == "lint" {
        let diagnostics = files.lint();
        write_json(&serde_json::json!({"diagnostics": diagnostics}))?;
        return if diagnostics.is_empty() {
            Ok(())
        } else {
            Err(Failure::Exit(1))
        };
    }

    let release_plan = action == "plan" && args.get_flag("release");
    let files = if release_plan {
        files.with_runtime_roles(
            runtime_roles(args, std::env::var_os("SYLPHX_MIGRATE_RUNTIME_ROLES"))
                .map_err(Failure::Usage)?,
        )
    } else {
        files
    };
    let files = if release_plan {
        match receipt_reader_opt(args)? {
            Some(reader) => files.with_receipt_reader(reader),
            None => files,
        }
    } else {
        files
    };
    let files = if release_plan && args.get_flag("explicit-runtime-acl") {
        files.with_explicit_runtime_acl()
    } else {
        files
    };
    let key = if release_plan {
        "MIGRATOR_DATABASE_URL"
    } else {
        "DATABASE_URL"
    };
    let url = std::env::var(key)
        .map_err(|_| Failure::Usage(format!("set {key} for the intended PostgreSQL target")))?;
    let target = release_plan
        .then(|| {
            if url.contains("sslmode=verify-full") {
                ReleaseTarget::parse_for_data_migrate(&url)
            } else {
                ReleaseTarget::parse(&url)
            }
        })
        .transpose()
        .map_err(Failure::Refused)?;
    let mut db = sylphx_migration_seal::connect(&url)
        .await
        .map_err(Failure::Refused)?;
    if release_plan {
        let target = target.as_ref().expect("release target");
        let plan = files
            .release_plan_for_data_migrate_configured(&mut db, target)
            .await
            .map_err(|e| Failure::Refused(String::from(e)))?;
        let pending: Vec<_> = plan.pending.iter().map(|(file, _)| file).collect();
        return write_json(&serde_json::json!({"seal": plan.seal, "pending": pending}));
    }
    let report = files.inspect_any(&mut db).await.map_err(Failure::Refused)?;
    if action == "plan" {
        write_json(&report.pending)
    } else {
        write_json(&report)
    }
}

#[cfg(test)]
mod tests;
