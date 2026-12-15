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
    SourceTree, TakeoverKind, VerifyOutcome,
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

pub(super) fn phase_args(args: &clap::ArgMatches, apply: bool) -> Result<Vec<OsString>> {
    let env = if apply {
        std::env::var(PHASE_ENV).ok()
    } else {
        None
    };
    resolve_phase(
        args.get_one::<String>("phase").map(String::as_str),
        args.get_flag("allow-contract"),
        env.as_deref(),
    )
}

fn resolve_phase(selected: Option<&str>, allow: bool, env: Option<&str>) -> Result<Vec<OsString>> {
    let env = env.map(str::trim).filter(|v| !v.is_empty());
    if let Some(other) = env.filter(|v| !matches!(*v, "expand" | "contract")) {
        return Err(Failure::Refused(format!(
            "invalid {PHASE_ENV} value '{other}'; expected 'expand' or 'contract'"
        )));
    }
    if selected.zip(env).is_some_and(|(cli, job)| cli != job) {
        return Err(Failure::Usage(format!(
            "--phase conflicts with {PHASE_ENV}"
        )));
    }
    let mut extra = Vec::new();
    if let Some(phase) = selected.or(env) {
        if phase == "expand" && allow {
            return Err(Failure::Usage(
                "--phase expand cannot be combined with --allow-contract".into(),
            ));
        }
        extra.extend([OsString::from("--phase"), phase.into()]);
    }
    if allow || env == Some("contract") {
        extra.push("--allow-contract".into());
    }
    Ok(extra)
}

pub(super) async fn run_sealed_json(
    seal: Option<&str>,
    dir: &Path,
    legacy: LegacyOptions<'_>,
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
        legacy,
        roles,
        receipt_reader,
        explicit_runtime_acl,
        &binary,
    )
    .await?;
    let tree = SourceTree::load(dir, legacy.baseline).map_err(Failure::Usage)?;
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
    run_verified_with(
        seal,
        url,
        dir,
        LegacyOptions {
            baseline,
            sequential: false,
        },
        roles,
        None,
        false,
        binary,
    )
    .await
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
    legacy: LegacyOptions<'_>,
    roles: RuntimeRoles,
    receipt_reader: Option<ReceiptReader>,
    explicit_runtime_acl: bool,
    binary: &Path,
) -> Result<()> {
    let target = ReleaseTarget::parse_for_data_migrate(url).map_err(Failure::Refused)?;
    let connection = ConnectionArgs::parse(url)?;
    let phase = resolve_phase(None, false, std::env::var(PHASE_ENV).ok().as_deref())?;
    let cli_roles = roles.as_slice().to_vec();
    let mut tree = SourceTree::load(dir, legacy.baseline)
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
        let mut apply_extra = phase;
        if explicit_runtime_acl {
            apply_extra.push("--explicit-runtime-acl".into());
        }
        legacy.execute(
            &tree,
            &connection,
            binary,
            outcome,
            &cli_roles,
            &apply_extra,
        )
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
    legacy: LegacyOptions<'_>,
    roles: RuntimeRoles,
    receipt_reader: Option<ReceiptReader>,
    explicit_runtime_acl: bool,
    phase: Vec<OsString>,
) -> Result<serde_json::Value> {
    let tree = SourceTree::load(dir, legacy.baseline).map_err(Failure::Usage)?;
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
    let cli_roles = roles.as_slice().to_vec();
    let mut db = connect(&url).await.map_err(Failure::Refused)?;
    let outcome = tree
        .detect_takeover(&mut db)
        .await
        .map_err(Failure::Refused)?;
    let binary = data_migrate_binary();
    let mut apply_extra = phase;
    if explicit_runtime_acl {
        apply_extra.push("--explicit-runtime-acl".into());
    }
    legacy.execute(
        &tree,
        &connection,
        &binary,
        outcome,
        &cli_roles,
        &apply_extra,
    )?;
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

fn snapshot(tree: &SourceTree) -> Result<tempfile::TempDir> {
    let snapshot =
        tempfile::tempdir().map_err(|_| Failure::Refused("cannot stage migration files".into()))?;
    for (name, sql) in tree.forward_sql() {
        fs::write(snapshot.path().join(name), sql)
            .map_err(|_| Failure::Refused("cannot write migration files".into()))?;
    }
    Ok(snapshot)
}

#[derive(Clone, Copy, Default)]
pub(super) struct LegacyOptions<'a> {
    pub baseline: Option<&'a Path>,
    pub sequential: bool,
}

impl LegacyOptions<'_> {
    fn add_args(self, tree: &SourceTree, action: &str, command: &mut Command) {
        if matches!(
            action,
            "import-sha256" | "import-sqlx" | "apply" | "plan" | "lint"
        ) && (self.sequential || tree.has_sequential_versions())
        {
            command.arg("--allow-legacy-sequential-versions");
        }
        if let Some(path) = self.baseline {
            command.arg("--legacy-lint-baseline").arg(path);
        }
    }

    pub(super) fn preview(
        self,
        tree: &SourceTree,
        action: &str,
        phase: &[OsString],
    ) -> Result<serde_json::Value> {
        let snapshot = snapshot(tree)?;
        let binary = data_migrate_binary();
        let mut command = if action == "lint" {
            let mut command = Command::new(binary);
            command
                .arg("lint")
                .arg("--dir")
                .arg(snapshot.path())
                .args(phase)
                .env_remove(JOB_URL)
                .env_remove("DATABASE_URL")
                .env_remove(PASSWORD_ENV);
            command
        } else {
            let url = std::env::var("DATABASE_URL").map_err(|_| {
                Failure::Usage("set DATABASE_URL for the intended PostgreSQL target".into())
            })?;
            ConnectionArgs::parse_flexible(&url)?.command_with_extra(
                binary,
                "plan",
                snapshot.path(),
                &[],
                phase,
            )
        };
        let output = self.launch(tree, action, &mut command)?;
        if action == "lint" {
            return Ok(serde_json::json!({"diagnostics": []}));
        }
        pending_json(tree, &output)
    }

    fn launch(self, tree: &SourceTree, action: &str, command: &mut Command) -> Result<Vec<u8>> {
        if let Some(path) = self.baseline {
            tree.verify_baseline_path(path).map_err(Failure::Refused)?;
        }
        self.add_args(tree, action, command);
        run_child(command)
    }

    fn execute(
        self,
        tree: &SourceTree,
        connection: &ConnectionArgs,
        binary: &Path,
        outcome: VerifyOutcome,
        roles: &[String],
        apply_extra: &[OsString],
    ) -> Result<()> {
        if !binary.is_file() && binary.components().count() > 1 {
            return Err(Failure::Refused(format!(
                "missing required migration binary {}",
                binary.display()
            )));
        }
        let snapshot = snapshot(tree)?;
        let dir = snapshot.path();
        let launch = |action: &str, extra: &[OsString]| {
            let mut command = connection.command_with_extra(binary, action, dir, roles, extra);
            self.launch(tree, action, &mut command).map(|_| ())
        };
        if outcome.needs_import {
            let source = match outcome.kind {
                TakeoverKind::Sha256 => Some(("import-sha256", "public._sylphx_migrations")),
                TakeoverKind::Atlas(table) => Some(("import-atlas", table)),
                TakeoverKind::Sqlx => Some(("import-sqlx", "public._sqlx_migrations")),
                TakeoverKind::None => None,
            };
            if let Some((action, table)) = source {
                launch(action, &["--source-table".into(), table.into()])?;
            }
        }
        launch("apply", apply_extra)
    }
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

// data-migrate plan reports version IDs, not JSON. Resolve them against the
// exact staged bytes rather than reimplementing its SQL phase classifier.
fn pending_json(tree: &SourceTree, output: &[u8]) -> Result<serde_json::Value> {
    let invalid = || Failure::Refused("unexpected data-migrate plan output".into());
    let versions = std::str::from_utf8(output)
        .map_err(|_| invalid())?
        .lines()
        .find_map(|line| line.strip_prefix("pending_versions: "))
        .ok_or_else(invalid)?;
    let mut pending = Vec::new();
    if versions != "none" {
        let mut files = tree
            .file_digests()
            .into_iter()
            .map(|(id, file, sha256)| {
                (
                    id,
                    super::seal::File {
                        id: id.to_string(),
                        file,
                        sha256,
                        source: None,
                    },
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        for version in versions.split(", ") {
            let id: i64 = version.parse().map_err(|_| invalid())?;
            pending.push(files.remove(&id).ok_or_else(invalid)?);
        }
    }
    Ok(serde_json::json!(pending))
}

fn run_child(command: &mut Command) -> Result<Vec<u8>> {
    let output = command
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| Failure::Refused(format!("cannot execute data-migrate: {e}")))?;
    if !output.status.success() && !output.stdout.is_empty() {
        let _ = std::io::Write::write_all(&mut std::io::stderr(), &output.stdout);
    }
    child_result(output.status)?;
    Ok(output.stdout)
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
