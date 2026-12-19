use super::*;
use std::collections::BTreeSet;

pub(super) fn snapshot(tree: &SourceTree) -> Result<tempfile::TempDir> {
    stage(tree.forward_sql())
}

fn takeover_snapshot(tree: &SourceTree, versions: &BTreeSet<i64>) -> Result<tempfile::TempDir> {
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
    stage(files)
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
            let takeover = takeover_snapshot(tree, &outcome.legacy_versions)?;
            launch(
                action,
                takeover.path(),
                &["--source-table".into(), table.into()],
            )?;
        }
        launch("apply", snapshot.path(), apply_extra)
    }
}
