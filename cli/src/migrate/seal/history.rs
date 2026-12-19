//! Deterministic reconciliation: no implicit max-version watermark.
use std::collections::BTreeMap;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::Serialize;
use sha2::{Digest, Sha256, Sha384};

use super::{Files, Migration, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Sylphx,
    Atlas,
    AtlasBaseline,
    AtlasBaselineAndSqlx,
    AtlasAndSqlx,
    Drizzle,
    Sqlx,
}

impl Source {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Sylphx => "sylphx",
            Self::Atlas => "atlas",
            Self::AtlasBaseline => "atlas_baseline",
            Self::AtlasBaselineAndSqlx => "atlas_baseline_and_sqlx",
            Self::AtlasAndSqlx => "atlas_and_sqlx",
            Self::Drizzle => "drizzle",
            Self::Sqlx => "sqlx",
        }
    }

    pub(super) fn parse(source: &str) -> Result<Self> {
        match source {
            "sylphx" => Ok(Self::Sylphx),
            "atlas" => Ok(Self::Atlas),
            "atlas_baseline" => Ok(Self::AtlasBaseline),
            "atlas_baseline_and_sqlx" => Ok(Self::AtlasBaselineAndSqlx),
            "atlas_and_sqlx" => Ok(Self::AtlasAndSqlx),
            "drizzle" => Ok(Self::Drizzle),
            "sqlx" => Ok(Self::Sqlx),
            _ => Err("unknown canonical migration source".into()),
        }
    }

    fn atlas(self) -> bool {
        matches!(self, Self::Atlas | Self::AtlasAndSqlx)
    }
    fn atlas_baseline(self) -> bool {
        matches!(self, Self::AtlasBaseline | Self::AtlasBaselineAndSqlx)
    }
    fn sqlx(self) -> bool {
        matches!(
            self,
            Self::Sqlx | Self::AtlasAndSqlx | Self::AtlasBaselineAndSqlx
        )
    }
}

pub(super) struct Recorded {
    pub sha256: String,
    pub source: Source,
    pub(super) done: bool,
}

pub(super) struct AtlasRevision {
    // Atlas --baseline records no SQL checksum.
    pub hash: Option<String>,
    pub executed_at_us: i64,
}

#[derive(Serialize)]
pub struct File<'a> {
    pub id: String,
    pub file: &'a str,
    pub sha256: &'a str,
    pub source: Option<Source>,
}

impl<'a> File<'a> {
    pub(super) fn new(m: &'a Migration, source: Option<Source>) -> Self {
        Self {
            id: m.id.to_string(),
            file: &m.file,
            sha256: &m.sha256,
            source,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(super) struct IndexIdentity {
    pub table_oid: i64,
    pub index_oid: i64,
}

#[derive(Serialize)]
pub struct Report<'a> {
    pub applied: Vec<File<'a>>,
    pub pending: Vec<File<'a>>,
    // Rows to insert, already verified; not mixed into the status JSON.
    #[serde(skip)]
    pub(super) imports: Vec<(i64, Source)>,
    // Bind an interrupted lane to the Release seal, not the public report.
    #[serde(skip)]
    pub(super) qualified_recovery: Option<(i64, &'static str, Option<IndexIdentity>)>,
}

impl Report<'_> {
    // Mixed histories can include receipts belonging only to the other ledger.
    pub(super) fn takeover_versions(
        &self,
        kind: super::TakeoverKind,
    ) -> std::collections::BTreeSet<i64> {
        self.imports
            .iter()
            .filter_map(|&(id, source)| match kind {
                super::TakeoverKind::Atlas(_) if source.atlas() || source.atlas_baseline() => {
                    Some(id)
                }
                super::TakeoverKind::Sqlx if source.sqlx() => Some(id),
                _ => None,
            })
            .collect()
    }
}

fn verify_atlas(
    files: &Files,
    atlas: &BTreeMap<i64, AtlasRevision>,
    canonical: &BTreeMap<i64, Recorded>,
    sqlx: &BTreeMap<i64, Vec<u8>>,
) -> Result<Option<i64>> {
    let mut applied = atlas
        .iter()
        .map(|(id, revision)| (&files[id], revision))
        .collect::<Vec<_>>();
    applied.sort_by_key(|(m, _)| &m.file);
    // Atlas --baseline skips the source prefix through the named file, not
    // the entire directory. It is the first receipt and carries no hash.
    let mut baseline = None;
    for (idx, (m, revision)) in applied.iter().enumerate() {
        if revision.hash.is_none() {
            if idx != 0
                || applied
                    .iter()
                    .any(|(_, r)| r.executed_at_us < revision.executed_at_us)
            {
                return Err(format!(
                    "Atlas baseline {} must be the first revision",
                    m.id
                ));
            }
            baseline = Some(*m);
        }
    }
    let mut prefix = Sha256::new();
    if let Some(anchor) = baseline {
        if files
            .values()
            .any(|m| (m.file <= anchor.file) != (m.id <= anchor.id))
        {
            return Err("Atlas baseline order differs from native migration ID order".into());
        }
        let covered = files
            .range(..=anchor.id)
            .map(|(_, m)| m)
            .collect::<Vec<_>>();
        if covered.windows(2).any(|pair| pair[0].file >= pair[1].file) {
            return Err("Atlas baseline order differs from native migration ID order".into());
        }
        for m in covered {
            // With no later Atlas row, require an independent checksum for
            // every skipped file. A trusted cutover pin attests reviewed SQL,
            // but does not grant permission to run it or bypass lint.
            if applied.len() == 1
                && !m.atlas_baseline_pin
                && !sqlx.contains_key(&m.id)
                && !canonical
                    .get(&m.id)
                    .is_some_and(|r| r.source.atlas_baseline())
            {
                return Err(format!("Atlas baseline has no checksum for migration {}; supply an exact atlas_baseline pin in the legacy lint baseline", m.id));
            }
            prefix.update(m.file.as_bytes());
            prefix.update(m.sql.as_bytes());
        }
    }
    let applied = &applied[usize::from(baseline.is_some())..];
    let linear = applied
        .windows(2)
        .all(|pair| pair[0].1.executed_at_us <= pair[1].1.executed_at_us);

    // Atlas stores a SHA-256 prefix of filename + SQL bytes from the
    // directory used at apply time. For an additive non-linear history, a
    // lower filename applied later was not in that prefix. Hash the remaining
    // files in filename (not execution) order. If the applied rows cannot
    // reproduce a prefix, refuse the import; never consult atlas.sum.
    let seed = prefix.clone();
    for (idx, (m, revision)) in applied.iter().enumerate() {
        if !linear {
            prefix = seed.clone();
            for (prior, prior_revision) in &applied[..idx] {
                if prior_revision.executed_at_us <= revision.executed_at_us {
                    prefix.update(prior.file.as_bytes());
                    prefix.update(prior.sql.as_bytes());
                }
            }
        }
        prefix.update(m.file.as_bytes());
        prefix.update(m.sql.as_bytes());
        let hash = STANDARD.encode(prefix.clone().finalize());
        if revision.hash.as_deref() != Some(hash.as_str()) {
            return Err(format!(
                "Atlas checksum drift or unsupported revision lineage for migration {}",
                m.id
            ));
        }
    }
    Ok(baseline.map(|m| m.id))
}

fn verify_drizzle(files: &Files, rows: &[(i64, String)]) -> Result<usize> {
    // Drizzle identifies a file by journal timestamp, not the ledger serial
    // ID or filename. The native files must retain journal order and exact
    // SQL bytes; never infer an applied watermark from the timestamp.
    if rows.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
        return Err("Drizzle has duplicate journal timestamps; reconcile before cutover".into());
    }
    let mut local = files.values();
    for (when, hash) in rows {
        let m = local.next().ok_or_else(|| {
            format!("Drizzle revision at journal timestamp {when} is missing locally; supply the complete history")
        })?;
        if m.sha256 != *hash {
            return Err(format!("Drizzle checksum or journal order mismatch for migration {} (journal timestamp {when}); restore original SQL in journal order", m.id));
        }
    }
    Ok(rows.len())
}

#[cfg(test)]
#[path = "history_tests.rs"]
mod tests;

pub(super) fn reconcile<'a>(
    files: &'a Files,
    canonical: &BTreeMap<i64, Recorded>,
    atlas: &BTreeMap<i64, AtlasRevision>,
    sqlx: &BTreeMap<i64, Vec<u8>>,
    drizzle: &[(i64, String)],
) -> Result<Report<'a>> {
    for (&id, record) in canonical {
        if !record.done {
            return Err(format!("migration {id} has an unconfirmed concurrent index operation; inspect the target before any retry"));
        }
        let file = files
            .get(&id)
            .ok_or_else(|| format!("applied migration {id} is missing locally"))?;
        if file.sha256 != record.sha256 {
            return Err(format!(
                "checksum drift for applied migration {id} ({})",
                file.file
            ));
        }
    }
    for id in atlas.keys().chain(sqlx.keys()) {
        if !files.contains_key(id) {
            return Err(format!(
                "legacy migration {id} is missing locally; supply the complete history"
            ));
        }
    }
    let atlas_baseline = verify_atlas(files, atlas, canonical, sqlx)?;
    let drizzle_count = if atlas_baseline.is_some() {
        // Atlas is authoritative for an explicit baseline cutover. The old
        // Drizzle files may have been squashed into a single Atlas file.
        0
    } else {
        if !drizzle.is_empty() && (!atlas.is_empty() || !sqlx.is_empty()) {
            return Err("Drizzle and another legacy ledger coexist without an Atlas baseline; reconcile the authoritative history before cutover".into());
        }
        verify_drizzle(files, drizzle)?
    };
    let mut report = Report {
        applied: Vec::new(),
        pending: Vec::new(),
        imports: Vec::new(),
        qualified_recovery: None,
    };
    for (idx, (&id, m)) in files.iter().enumerate() {
        let in_baseline = atlas_baseline.is_some_and(|end| id <= end);
        let in_atlas = !in_baseline && atlas.contains_key(&id);
        let in_drizzle = idx < drizzle_count;
        let in_sqlx = sqlx.contains_key(&id);
        if let Some(old_hash) = sqlx.get(&id) {
            if &Sha384::digest(m.sql.as_bytes())[..] != old_hash.as_slice() {
                return Err(format!("SQLx checksum drift for migration {id}"));
            }
        }
        if let Some(record) = canonical.get(&id) {
            // Legacy ledgers may be archived after cutover. They may not keep
            // writing new IDs, or claim an ID written by a different engine.
            if (in_atlas && !record.source.atlas())
                || (in_baseline && !record.source.atlas_baseline())
                || (in_sqlx && !record.source.sqlx())
                || (in_drizzle && record.source != Source::Drizzle)
            {
                return Err(format!(
                    "conflicting ledger sources for migration {id}; stop the legacy writer"
                ));
            }
            report.applied.push(File::new(m, Some(record.source)));
        } else {
            let source = match (in_baseline, in_atlas, in_sqlx, in_drizzle) {
                (true, _, true, _) => Some(Source::AtlasBaselineAndSqlx),
                (true, _, false, _) => Some(Source::AtlasBaseline),
                (_, true, true, _) => Some(Source::AtlasAndSqlx),
                (_, true, false, _) => Some(Source::Atlas),
                (_, _, true, _) => Some(Source::Sqlx),
                (_, _, _, true) => Some(Source::Drizzle),
                _ => None,
            };
            if let Some(source) = source {
                // Table creation can commit before the first SQL executes.
                // Only a recorded revision establishes the native lineage.
                if !canonical.is_empty() {
                    return Err(format!(
                        "legacy migration {id} appeared after cutover; stop the legacy writer"
                    ));
                }
                report.imports.push((id, source));
                report.applied.push(File::new(m, Some(source)));
            } else {
                report.pending.push(File::new(m, None));
            }
        }
    }
    Ok(report)
}
