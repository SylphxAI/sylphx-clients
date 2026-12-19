use super::*;
use std::collections::BTreeSet;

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
        if !binary.is_file() && binary.components().count() > 1 {
            return Err(Failure::Refused(format!(
                "missing required migration binary {}",
                binary.display()
            )));
        }
        let snapshot = snapshot(tree)?;
        let launch = |action: &str, dir: &Path, extra: &[OsString]| {
            let mut command = connection.command_with_extra(binary, action, dir, roles, extra);
            self.launch(tree, action, &mut command).map(|_| ())
        };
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
        launch("apply", snapshot.path(), apply_extra)
    }
}
