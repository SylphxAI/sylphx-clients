//! Use the sealed legacy inputs; canonical `data-migrate` owns ledger writes and DDL.
use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
};

use percent_encoding::percent_decode_str;
use url::Url;

use super::seal::{
    connect, grant_data_migrate_receipt_reads, ReceiptReader, ReleaseTarget, RuntimeRoles,
    SourceTree, TakeoverKind,
};
use crate::Failure;

const BINARY: &str = "/usr/local/bin/data-migrate";
const BINARY_ENV: &str = "SYLPHX_DATA_MIGRATE_BIN";
const JOB_URL: &str = "MIGRATOR_DATABASE_URL";
const PHASE_ENV: &str = "SYLPHX_MIGRATION_PHASE";
const PASSWORD_ENV: &str = "SYLPHX_DATA_MIGRATE_PASSWORD";
const SYSTEM_CA: &str = "/etc/ssl/certs/ca-certificates.crt";

type Result<T> = std::result::Result<T, Failure>;

fn data_migrate_binary() -> PathBuf {
    if let Ok(explicit) = std::env::var(BINARY_ENV) {
        if !explicit.trim().is_empty() {
            return PathBuf::from(explicit);
        }
    }
    let default = PathBuf::from(BINARY);
    if default.is_file() {
        return default;
    }
    PathBuf::from("data-migrate")
}

fn phase_args() -> Result<Vec<OsString>> {
    let raw = match std::env::var(PHASE_ENV) {
        Ok(val) if !val.trim().is_empty() => val,
        _ => return Ok(Vec::new()),
    };
    match raw.trim() {
        "expand" => Ok(vec!["--phase".into(), "expand".into()]),
        "contract" => Ok(vec![
            "--phase".into(),
            "contract".into(),
            "--allow-contract".into(),
        ]),
        other => Err(Failure::Refused(format!(
            "invalid {PHASE_ENV} value '{other}'; expected 'expand' or 'contract'"
        ))),
    }
}

pub(super) async fn run_sealed_json(
    seal: Option<&str>,
    dir: &Path,
    baseline: Option<&Path>,
    roles: RuntimeRoles,
    receipt_reader: Option<ReceiptReader>,
    explicit_runtime_acl: bool,
) -> Result<serde_json::Value> {
    let seal = required_seal(seal)?;
    let url = std::env::var(JOB_URL)
        .map_err(|_| Failure::Usage(format!("set {JOB_URL} for the intended PostgreSQL target")))?;
    if ["PGSSLROOTCERT", "PGSSLCERT", "PGSSLKEY"]
        .iter()
        .any(|key| std::env::var_os(key).is_some())
    {
        return Err(Failure::Refused(
            "data-migrate requires TLS settings in MIGRATOR_DATABASE_URL, not PGSSL environment overrides".into(),
        ));
    }
    let binary = data_migrate_binary();
    run_verified_with(
        seal,
        &url,
        dir,
        baseline,
        roles,
        receipt_reader,
        explicit_runtime_acl,
        &binary,
    )
    .await?;
    let tree = SourceTree::load(dir, baseline).map_err(Failure::Usage)?;
    let mut db = connect(&url).await.map_err(Failure::Refused)?;
    let report = tree.inspect_any(&mut db).await.map_err(Failure::Refused)?;
    serde_json::to_value(&report)
        .map_err(|_| Failure::Refused("cannot encode migration report".into()))
}

#[cfg(test)]
async fn run_verified(
    seal: &str,
    url: &str,
    dir: &Path,
    baseline: Option<&Path>,
    roles: RuntimeRoles,
    binary: &Path,
) -> Result<()> {
    run_verified_with(seal, url, dir, baseline, roles, None, false, binary).await
}

// Reason: the test harness supplies a substitute binary without changing the release inputs.
#[allow(
    clippy::too_many_arguments,
    reason = "tests inject the executable independently of the sealed migration inputs"
)]
async fn run_verified_with(
    seal: &str,
    url: &str,
    dir: &Path,
    baseline: Option<&Path>,
    roles: RuntimeRoles,
    receipt_reader: Option<ReceiptReader>,
    explicit_runtime_acl: bool,
    binary: &Path,
) -> Result<()> {
    let target = ReleaseTarget::parse_for_data_migrate(url).map_err(Failure::Refused)?;
    let connection = ConnectionArgs::parse(url)?;
    let phase = phase_args()?;
    let cli_roles = roles.as_slice().to_vec();
    let mut tree = SourceTree::load(dir, baseline)
        .map_err(Failure::Usage)?
        .with_runtime_roles(RuntimeRoles::new(cli_roles.iter()).map_err(Failure::Usage)?);
    if let Some(reader) = receipt_reader {
        tree = tree.with_receipt_reader(reader);
    }
    if explicit_runtime_acl {
        tree = tree.with_explicit_runtime_acl();
    }
    let mut db = connect(url).await.map_err(Failure::Refused)?;
    let verified = tree
        .verify_data_migrate_release_with_takeover(&mut db, &target, seal)
        .await;
    let result = after_seal(verified, |outcome| {
        if !binary.is_file() && binary.components().count() > 1 {
            return Err(Failure::Refused(format!(
                "missing required migration binary {}",
                binary.display()
            )));
        }
        let snapshot = tempfile::tempdir()
            .map_err(|_| Failure::Refused("cannot stage sealed migration files".into()))?;
        for (name, sql) in tree.forward_sql() {
            fs::write(snapshot.path().join(name), sql)
                .map_err(|_| Failure::Refused("cannot write sealed migration files".into()))?;
        }
        if outcome.needs_import {
            match outcome.kind {
                TakeoverKind::Sha256 => run_child(connection.command_with_extra(
                    binary,
                    "import-sha256",
                    snapshot.path(),
                    &[],
                    &["--source-table".into(), "public._sylphx_migrations".into()],
                ))?,
                TakeoverKind::Atlas(table) => run_child(connection.command_with_extra(
                    binary,
                    "import-atlas",
                    snapshot.path(),
                    &[],
                    &["--source-table".into(), table.into()],
                ))?,
                TakeoverKind::Sqlx => run_child(connection.command_with_extra(
                    binary,
                    "import-sqlx",
                    snapshot.path(),
                    &[],
                    &["--source-table".into(), "public._sqlx_migrations".into()],
                ))?,
                TakeoverKind::None => {}
            }
        }
        let mut apply_extra = phase;
        if explicit_runtime_acl {
            apply_extra.push("--explicit-runtime-acl".into());
        }
        run_child(connection.command_with_extra(
            binary,
            "apply",
            snapshot.path(),
            &cli_roles,
            &apply_extra,
        ))?;
        Ok(())
    });
    if result.is_ok() {
        if let Some(reader) = receipt_reader {
            grant_data_migrate_receipt_reads(&mut db, &roles, reader)
                .await
                .map_err(Failure::Refused)?;
        }
    }
    drop(db);
    result
}

pub(super) async fn run_unsealed_json(
    dir: &Path,
    baseline: Option<&Path>,
    roles: RuntimeRoles,
    receipt_reader: Option<ReceiptReader>,
    explicit_runtime_acl: bool,
) -> Result<serde_json::Value> {
    let tree = SourceTree::load(dir, baseline).map_err(Failure::Usage)?;
    let diagnostics = tree.lint();
    if !diagnostics.is_empty() {
        let out = serde_json::json!({"diagnostics": diagnostics});
        println!(
            "{}",
            serde_json::to_string_pretty(&out)
                .map_err(|_| Failure::Refused("cannot encode migration diagnostics".into()))?
        );
        return Err(Failure::Exit(1));
    }
    let url = std::env::var("DATABASE_URL").map_err(|_| {
        Failure::Usage("set DATABASE_URL for the intended PostgreSQL target".into())
    })?;
    let connection = ConnectionArgs::parse_flexible(&url)?;
    let phase = phase_args()?;
    let cli_roles = roles.as_slice().to_vec();
    let mut db = connect(&url).await.map_err(Failure::Refused)?;
    let outcome = tree
        .detect_takeover(&mut db)
        .await
        .map_err(Failure::Refused)?;
    let binary = data_migrate_binary();
    if !binary.is_file() && binary.components().count() > 1 {
        return Err(Failure::Refused(format!(
            "missing required migration binary {}",
            binary.display()
        )));
    }
    let snapshot =
        tempfile::tempdir().map_err(|_| Failure::Refused("cannot stage migration files".into()))?;
    for (name, sql) in tree.forward_sql() {
        fs::write(snapshot.path().join(name), sql)
            .map_err(|_| Failure::Refused("cannot write staged migration files".into()))?;
    }
    if outcome.needs_import {
        match outcome.kind {
            TakeoverKind::Sha256 => run_child(connection.command_with_extra(
                &binary,
                "import-sha256",
                snapshot.path(),
                &[],
                &["--source-table".into(), "public._sylphx_migrations".into()],
            ))?,
            TakeoverKind::Atlas(table) => run_child(connection.command_with_extra(
                &binary,
                "import-atlas",
                snapshot.path(),
                &[],
                &["--source-table".into(), table.into()],
            ))?,
            TakeoverKind::Sqlx => run_child(connection.command_with_extra(
                &binary,
                "import-sqlx",
                snapshot.path(),
                &[],
                &["--source-table".into(), "public._sqlx_migrations".into()],
            ))?,
            TakeoverKind::None => {}
        }
    }
    let mut apply_extra = phase;
    if explicit_runtime_acl {
        apply_extra.push("--explicit-runtime-acl".into());
    }
    run_child(connection.command_with_extra(
        &binary,
        "apply",
        snapshot.path(),
        &cli_roles,
        &apply_extra,
    ))?;
    if let Some(reader) = receipt_reader {
        if !roles.is_empty() {
            grant_data_migrate_receipt_reads(&mut db, &roles, reader)
                .await
                .map_err(Failure::Refused)?;
        }
    }
    let report = tree.inspect_any(&mut db).await.map_err(Failure::Refused)?;
    serde_json::to_value(&report)
        .map_err(|_| Failure::Refused("cannot encode migration report".into()))
}

fn required_seal(seal: Option<&str>) -> Result<&str> {
    seal.filter(|v| v.len() == 64 && v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .ok_or_else(|| {
            Failure::Refused("data-migrate requires a valid --release-seal; no writes made".into())
        })
}

fn after_seal<T>(
    verified: std::result::Result<T, String>,
    execute: impl FnOnce(T) -> Result<()>,
) -> Result<()> {
    execute(verified.map_err(Failure::Refused)?)
}

struct ConnectionArgs {
    host: String,
    addr: String,
    user: String,
    database: String,
    ca: Option<PathBuf>,
    password: String,
}

impl ConnectionArgs {
    fn parse(url: &str) -> Result<Self> {
        Self::parse_inner(url, false)
    }

    fn parse_flexible(url: &str) -> Result<Self> {
        Self::parse_inner(url, true)
    }

    fn parse_inner(url: &str, allow_loopback_disable: bool) -> Result<Self> {
        let invalid = || Failure::Usage("invalid data-migrate PostgreSQL connection URL".into());
        let url = Url::parse(url).map_err(|_| invalid())?;
        let address_host = url.host_str().ok_or_else(invalid)?;
        let host = address_host.trim_start_matches('[').trim_end_matches(']');
        let password = percent_decode_str(url.password().ok_or_else(invalid)?)
            .decode_utf8()
            .map_err(|_| invalid())?;
        if password.is_empty() || password.contains('\0') {
            return Err(invalid());
        }
        let ca = if allow_loopback_disable && is_loopback(host) {
            optional_ca_path(&url)?
        } else {
            Some(ca_path(&url)?)
        };
        let port = url.port().unwrap_or(5432);
        if port == 0 {
            return Err(invalid());
        }
        Ok(Self {
            host: host.into(),
            addr: format!("{address_host}:{port}"),
            user: url.username().into(),
            database: url.path().strip_prefix('/').ok_or_else(invalid)?.into(),
            ca,
            password: password.into_owned(),
        })
    }

    #[cfg(test)]
    fn command(
        &self,
        binary: impl AsRef<Path>,
        action: &str,
        dir: &Path,
        roles: &[String],
    ) -> Command {
        let extra = if action == "import-sha256" {
            vec!["--source-table".into(), "public._sylphx_migrations".into()]
        } else {
            Vec::new()
        };
        self.command_with_extra(binary, action, dir, roles, &extra)
    }

    fn command_with_extra(
        &self,
        binary: impl AsRef<Path>,
        action: &str,
        dir: &Path,
        roles: &[String],
        extra: &[OsString],
    ) -> Command {
        let mut args: Vec<OsString> = vec![action.into(), "--dir".into(), dir.into()];
        if action == "apply" {
            for role in roles {
                args.extend(["--runtime-role".into(), role.into()]);
            }
        }
        args.extend(extra.iter().cloned());
        args.extend([
            "--addr".into(),
            self.addr.as_str().into(),
            "--user".into(),
            self.user.as_str().into(),
            "--database".into(),
            self.database.as_str().into(),
            "--password-env".into(),
            PASSWORD_ENV.into(),
        ]);
        if let Some(ca) = &self.ca {
            args.extend([
                "--tls-ca-cert".into(),
                ca.as_os_str().into(),
                "--tls-server-name".into(),
                self.host.as_str().into(),
            ]);
        }
        let mut command = Command::new(binary.as_ref());
        command
            .args(args)
            .env(PASSWORD_ENV, &self.password)
            .env_remove(JOB_URL)
            .env_remove("DATABASE_URL");
        command
    }
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "::1" | "localhost")
}

fn optional_ca_path(url: &Url) -> Result<Option<PathBuf>> {
    let mut ca = None;
    let mut verify_full = false;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "sslmode" if matches!(value.as_ref(), "disable" | "prefer") => {}
            "sslmode" if value == "verify-full" => {
                verify_full = true;
                ca.get_or_insert_with(|| PathBuf::from(SYSTEM_CA));
            }
            "sslrootcert" => ca = Some(PathBuf::from(value.as_ref())),
            _ => {
                return Err(Failure::Usage(
                    "data-migrate requires sslmode=verify-full or loopback sslmode=disable".into(),
                ))
            }
        }
    }
    if !verify_full && ca.is_none() {
        return Ok(None);
    }
    ca_path(url).map(Some)
}

fn ca_path(url: &Url) -> Result<PathBuf> {
    let mut ca = PathBuf::from(SYSTEM_CA);
    let mut verify_full = false;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "sslmode" if value == "verify-full" => verify_full = true,
            "sslrootcert" => ca = PathBuf::from(value.as_ref()),
            _ => {
                return Err(Failure::Usage(
                    "data-migrate requires sslmode=verify-full and only an optional sslrootcert"
                        .into(),
                ))
            }
        }
    }
    if !verify_full {
        return Err(Failure::Usage(
            "data-migrate requires sslmode=verify-full".into(),
        ));
    }
    if !ca.is_absolute() || !ca.is_file() || fs::File::open(&ca).is_err() {
        return Err(Failure::Refused(
            "data-migrate CA must be an absolute path to a readable regular file".into(),
        ));
    }
    Ok(ca)
}

fn run_child(mut command: Command) -> Result<()> {
    let output = command
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| Failure::Refused(format!("cannot execute data-migrate: {e}")))?;
    if !output.status.success() && !output.stdout.is_empty() {
        let _ = std::io::Write::write_all(&mut std::io::stderr(), &output.stdout);
    }
    child_result(output.status)
}

fn child_result(status: ExitStatus) -> Result<()> {
    if status.success() {
        return Ok(());
    }
    if let Some(code) = status.code().and_then(|code| u8::try_from(code).ok()) {
        return Err(Failure::Exit(code));
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(code) = status.signal().and_then(|sig| u8::try_from(128 + sig).ok()) {
            return Err(Failure::Exit(code));
        }
    }
    Err(Failure::Refused(
        "data-migrate exited without a usable status".into(),
    ))
}

#[cfg(test)]
mod tests;
