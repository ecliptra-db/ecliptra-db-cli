//! Versioned migrations: file naming, checksums and planning.
//!
//! A migration directory contains two kinds of files:
//!
//! * `V<version>__<name>.sql` – a **versioned** migration, executed once, in version order.
//! * `B<version>__<name>.sql` – a **baseline**: a snapshot of the whole schema as of
//!   `<version>`, produced by `migrate squash`. It replaces every migration up to and
//!   including `<version>`:
//!     * on an **empty** database the latest baseline is executed instead of the
//!       migrations it covers;
//!     * on a database **already past** the baseline it is *not* executed: the history is
//!       rebased onto it (the baseline is recorded and older rows are marked superseded),
//!       after verifying that the live schema matches the baseline.
//!
//! Planning is pure (no I/O) so it can be unit tested and reused by any driver.

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationKind {
    Versioned,
    Baseline,
}

impl MigrationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MigrationKind::Versioned => "versioned",
            MigrationKind::Baseline => "baseline",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "versioned" => Some(Self::Versioned),
            "baseline" => Some(Self::Baseline),
            _ => None,
        }
    }

    fn prefix(self) -> char {
        match self {
            MigrationKind::Versioned => 'V',
            MigrationKind::Baseline => 'B',
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MigrationFile {
    pub version: u64,
    pub name: String,
    pub kind: MigrationKind,
    /// File name, e.g. `V0003__add_orders.sql`.
    pub file_name: String,
    #[serde(skip)]
    pub sql: String,
    pub checksum: String,
}

impl MigrationFile {
    /// Parses a migration from its file name and content.
    pub fn parse(file_name: &str, sql: String) -> Result<Self> {
        let invalid = || {
            Error::Migration(format!(
                "invalid migration file name {file_name:?}; expected V<version>__<name>.sql or B<version>__<name>.sql"
            ))
        };
        let stem = file_name.strip_suffix(".sql").ok_or_else(invalid)?;
        let kind = match stem.chars().next() {
            Some('V') => MigrationKind::Versioned,
            Some('B') => MigrationKind::Baseline,
            _ => return Err(invalid()),
        };
        let (version, name) = stem[1..].split_once("__").ok_or_else(invalid)?;
        if version.is_empty() || !version.chars().all(|c| c.is_ascii_digit()) || name.is_empty() {
            return Err(invalid());
        }
        let version: u64 = version.parse().map_err(|_| invalid())?;
        if version == 0 {
            return Err(Error::Migration(format!(
                "{file_name}: version 0 is reserved for an empty database"
            )));
        }
        Ok(Self {
            version,
            name: name.to_string(),
            kind,
            file_name: file_name.to_string(),
            checksum: checksum(&sql),
            sql,
        })
    }

    /// Builds the conventional file name.
    pub fn file_name_for(kind: MigrationKind, version: u64, name: &str, width: usize) -> String {
        format!("{}{:0width$}__{}.sql", kind.prefix(), version, name)
    }
}

impl fmt::Display for MigrationFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.file_name.trim_end_matches(".sql"))
    }
}

/// SHA-256 of the content with line endings normalized, so a checkout on Windows does not
/// change checksums.
pub fn checksum(sql: &str) -> String {
    hex::encode(Sha256::digest(sql.replace("\r\n", "\n").as_bytes()))
}

/// All migrations of a directory, validated and sorted by (version, kind).
#[derive(Debug, Clone, Default)]
pub struct MigrationDir {
    pub files: Vec<MigrationFile>,
}

impl MigrationDir {
    pub fn new(mut files: Vec<MigrationFile>) -> Result<Self> {
        files.sort_by_key(|f| (f.version, f.kind));
        for pair in files.windows(2) {
            if pair[0].version == pair[1].version && pair[0].kind == pair[1].kind {
                return Err(Error::Migration(format!(
                    "duplicate migration version {}: {} and {}",
                    pair[0].version, pair[0].file_name, pair[1].file_name
                )));
            }
        }
        Ok(Self { files })
    }

    pub fn versioned(&self) -> impl Iterator<Item = &MigrationFile> {
        self.files.iter().filter(|f| f.kind == MigrationKind::Versioned)
    }

    pub fn baselines(&self) -> impl Iterator<Item = &MigrationFile> {
        self.files.iter().filter(|f| f.kind == MigrationKind::Baseline)
    }

    pub fn latest_version(&self) -> u64 {
        self.files.iter().map(|f| f.version).max().unwrap_or(0)
    }

    fn find(&self, version: u64, kind: MigrationKind) -> Option<&MigrationFile> {
        self.files.iter().find(|f| f.version == version && f.kind == kind)
    }

    /// The SQL that rebuilds the schema as of `version` on an empty database
    /// (latest baseline up to `version`, then the versioned migrations after it).
    pub fn replay_up_to(&self, version: u64) -> Vec<&MigrationFile> {
        let baseline = self.baselines().filter(|b| b.version <= version).last();
        let from = baseline.map_or(0, |b| b.version);
        baseline
            .into_iter()
            .chain(self.versioned().filter(|v| v.version > from && v.version <= version))
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Execution {
    /// The SQL was run.
    Executed,
    /// A baseline recorded on a database that already had its schema.
    Rebased,
}

impl Execution {
    pub fn as_str(self) -> &'static str {
        match self {
            Execution::Executed => "executed",
            Execution::Rebased => "rebased",
        }
    }
}

/// A row of the migration history (non-superseded rows only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppliedMigration {
    pub version: u64,
    pub name: String,
    pub kind: MigrationKind,
    pub checksum: String,
    pub execution: Execution,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum MigrationStep {
    /// Run the file's SQL and record it.
    Execute { file: MigrationFile },
    /// Verify the live schema equals the replay of `verify_with`, then record the baseline
    /// without executing it and mark history rows up to its version as superseded.
    Rebase {
        file: MigrationFile,
        /// Files whose replay on an empty database must equal the live schema.
        verify_with: Vec<MigrationFile>,
    },
}

impl MigrationStep {
    pub fn file(&self) -> &MigrationFile {
        match self {
            MigrationStep::Execute { file } | MigrationStep::Rebase { file, .. } => file,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MigrationPlan {
    pub current_version: u64,
    pub target_version: u64,
    pub steps: Vec<MigrationStep>,
}

impl MigrationPlan {
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    /// Stable identifier of the plan, used to make sure the reviewed plan is the one applied.
    pub fn fingerprint(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.current_version.to_le_bytes());
        for s in &self.steps {
            let (tag, f) = match s {
                MigrationStep::Execute { file } => ("x", file),
                MigrationStep::Rebase { file, .. } => ("r", file),
            };
            h.update(format!("{tag}:{}:{}:{}\n", f.kind.as_str(), f.version, f.checksum));
        }
        hex::encode(h.finalize())[..16].to_string()
    }
}

/// Computes what `migrate apply` must do to bring a database with `history` to `target`
/// (default: the latest version in `dir`).
pub fn plan_migrations(
    dir: &MigrationDir,
    history: &[AppliedMigration],
    target: Option<u64>,
) -> Result<MigrationPlan> {
    let current = history.iter().map(|h| h.version).max().unwrap_or(0);
    let target = target.unwrap_or_else(|| dir.latest_version().max(current));
    let baseline_floor =
        history.iter().filter(|h| h.kind == MigrationKind::Baseline).map(|h| h.version).max().unwrap_or(0);
    // A versioned migration at or below `covered` has been folded into a baseline file.
    let covered =
        dir.baselines().map(|b| b.version).filter(|&v| v <= current).max().unwrap_or(0).max(baseline_floor);

    // 1. Applied migrations must still match their files.
    for applied in history {
        match dir.find(applied.version, applied.kind) {
            Some(f) if f.checksum != applied.checksum => {
                return Err(Error::Migration(format!(
                    "checksum mismatch for applied migration {f}: the file was modified after it was applied"
                )))
            }
            Some(_) => {}
            None if applied.kind == MigrationKind::Versioned && applied.version <= dir_max_baseline(dir) => {}
            None if applied.kind == MigrationKind::Baseline
                && dir.baselines().any(|b| b.version > applied.version) => {}
            None => {
                return Err(Error::Migration(format!(
                    "applied {} migration {} ({}) is missing from the migrations directory",
                    applied.kind.as_str(),
                    applied.version,
                    applied.name
                )))
            }
        }
    }

    let applied_versions: BTreeSet<u64> =
        history.iter().filter(|h| h.kind == MigrationKind::Versioned).map(|h| h.version).collect();

    let mut steps = Vec::new();

    if current == 0 {
        // Empty database: start from the latest baseline within the target, if any.
        let baseline = dir.baselines().filter(|b| b.version <= target).last();
        let from = baseline.map_or(0, |b| b.version);
        if let Some(b) = baseline {
            steps.push(MigrationStep::Execute { file: b.clone() });
        }
        for v in dir.versioned().filter(|v| v.version > from && v.version <= target) {
            steps.push(MigrationStep::Execute { file: v.clone() });
        }
    } else {
        // 2. No pending migration may be older than the current version.
        for v in dir.versioned().filter(|v| v.version <= current) {
            if !applied_versions.contains(&v.version) && v.version > covered {
                return Err(Error::Migration(format!(
                    "migration {v} is older than the database version {current} but was never applied (out of order)"
                )));
            }
        }

        // 3. The newest baseline not yet recorded is rebased onto, once the database
        //    reaches its version.
        let rebase = dir.baselines().filter(|b| b.version > baseline_floor && b.version <= target).last();
        if let Some(b) = rebase {
            if b.version > current && dir.find(b.version, MigrationKind::Versioned).is_none() {
                return Err(Error::Migration(format!(
                    "database is at version {current}, behind baseline {b}, and the migrations it squashed are \
                     no longer in the directory; restore them (e.g. `migrate squash --keep-files`) or apply an \
                     older revision first"
                )));
            }
        }

        let mut pos = current;
        let mut pending_rebase = rebase;
        let push_rebase = |steps: &mut Vec<MigrationStep>, pos: u64, b: &MigrationFile| {
            let verify_with = std::iter::once(b)
                .chain(dir.versioned().filter(|v| v.version > b.version && v.version <= pos));
            steps
                .push(MigrationStep::Rebase { file: b.clone(), verify_with: verify_with.cloned().collect() });
        };
        if let Some(b) = pending_rebase.filter(|b| b.version <= pos) {
            push_rebase(&mut steps, pos, b);
            pending_rebase = None;
        }
        for v in dir.versioned().filter(|v| v.version > current && v.version <= target) {
            steps.push(MigrationStep::Execute { file: v.clone() });
            pos = v.version;
            if let Some(b) = pending_rebase.filter(|b| b.version <= pos) {
                push_rebase(&mut steps, pos, b);
                pending_rebase = None;
            }
        }
    }

    Ok(MigrationPlan { current_version: current, target_version: target, steps })
}

fn dir_max_baseline(dir: &MigrationDir) -> u64 {
    dir.baselines().map(|b| b.version).max().unwrap_or(0)
}

/// One line of `migrate status`.
#[derive(Debug, Clone, Serialize)]
pub struct StatusEntry {
    pub version: u64,
    pub kind: MigrationKind,
    pub name: String,
    pub state: String,
}

/// Merges the directory with the history for display.
pub fn status(dir: &MigrationDir, history: &[AppliedMigration]) -> Vec<StatusEntry> {
    let current = history.iter().map(|h| h.version).max().unwrap_or(0);
    let covered = dir.baselines().map(|b| b.version).filter(|&v| v <= current).max().unwrap_or(0);
    let mut out: Vec<StatusEntry> = dir
        .files
        .iter()
        .map(|f| {
            let applied = history.iter().find(|h| h.version == f.version && h.kind == f.kind);
            let state = match applied {
                Some(h) if h.checksum != f.checksum => "checksum mismatch".to_string(),
                Some(h) => h.execution.as_str().to_string(),
                None if current == 0 => "pending".into(),
                None if f.kind == MigrationKind::Baseline && f.version <= current => "pending rebase".into(),
                None if f.kind == MigrationKind::Baseline => "pending".into(),
                None if f.version <= covered => "squashed".into(),
                None if f.version <= current => "out of order".into(),
                None => "pending".into(),
            };
            StatusEntry { version: f.version, kind: f.kind, name: f.name.clone(), state }
        })
        .collect();
    for h in history {
        if dir.find(h.version, h.kind).is_none() {
            out.push(StatusEntry {
                version: h.version,
                kind: h.kind,
                name: h.name.clone(),
                state: format!("{} (file squashed or missing)", h.execution.as_str()),
            });
        }
    }
    out.sort_by_key(|e| (e.version, e.kind));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str) -> MigrationFile {
        MigrationFile::parse(name, format!("-- {name}")).unwrap()
    }

    fn dir(names: &[&str]) -> MigrationDir {
        MigrationDir::new(names.iter().map(|n| file(n)).collect()).unwrap()
    }

    fn applied(name: &str, execution: Execution) -> AppliedMigration {
        let f = file(name);
        AppliedMigration { version: f.version, name: f.name, kind: f.kind, checksum: f.checksum, execution }
    }

    fn summary(plan: &MigrationPlan) -> Vec<String> {
        plan.steps
            .iter()
            .map(|s| match s {
                MigrationStep::Execute { file } => format!("execute {file}"),
                MigrationStep::Rebase { file, verify_with } => format!(
                    "rebase {file} [{}]",
                    verify_with.iter().map(|f| f.to_string()).collect::<Vec<_>>().join(", ")
                ),
            })
            .collect()
    }

    #[test]
    fn parses_file_names() {
        let f = file("V0012__add_orders.sql");
        assert_eq!((f.version, f.kind, f.name.as_str()), (12, MigrationKind::Versioned, "add_orders"));
        assert_eq!(file("B20240101120000__baseline.sql").version, 20240101120000);
        for bad in ["V1_x.sql", "X1__x.sql", "V__x.sql", "V1__.sql", "V1__x.txt", "V0__x.sql"] {
            assert!(MigrationFile::parse(bad, String::new()).is_err(), "{bad}");
        }
        assert_eq!(
            MigrationFile::file_name_for(MigrationKind::Baseline, 7, "baseline", 4),
            "B0007__baseline.sql"
        );
        assert_eq!(checksum("a\r\nb"), checksum("a\nb"));
    }

    #[test]
    fn rejects_duplicates() {
        assert!(MigrationDir::new(vec![file("V1__a.sql"), file("V01__b.sql")]).is_err());
        assert!(MigrationDir::new(vec![file("V1__a.sql"), file("B1__a.sql")]).is_ok());
    }

    #[test]
    fn fresh_database_without_baseline_runs_everything() {
        let plan = plan_migrations(&dir(&["V1__a.sql", "V2__b.sql"]), &[], None).unwrap();
        assert_eq!(summary(&plan), ["execute V1__a", "execute V2__b"]);
        assert_eq!((plan.current_version, plan.target_version), (0, 2));
    }

    #[test]
    fn fresh_database_starts_from_the_latest_baseline() {
        let d = dir(&["V1__a.sql", "B2__base.sql", "V2__b.sql", "B3__base.sql", "V3__c.sql", "V4__d.sql"]);
        let plan = plan_migrations(&d, &[], None).unwrap();
        assert_eq!(summary(&plan), ["execute B3__base", "execute V4__d"]);
        let plan = plan_migrations(&d, &[], Some(2)).unwrap();
        assert_eq!(summary(&plan), ["execute B2__base"]);
    }

    #[test]
    fn existing_database_is_rebased_and_verified() {
        let d = dir(&["B3__base.sql", "V4__d.sql", "V5__e.sql"]);
        let history = [
            applied("V1__a.sql", Execution::Executed),
            applied("V3__c.sql", Execution::Executed),
            applied("V4__d.sql", Execution::Executed),
        ];
        let plan = plan_migrations(&d, &history, None).unwrap();
        assert_eq!(summary(&plan), ["rebase B3__base [B3__base, V4__d]", "execute V5__e"]);
    }

    #[test]
    fn database_behind_baseline_with_kept_files_catches_up_then_rebases() {
        let d = dir(&["V1__a.sql", "V2__b.sql", "B2__base.sql", "V3__c.sql"]);
        let plan = plan_migrations(&d, &[applied("V1__a.sql", Execution::Executed)], None).unwrap();
        assert_eq!(summary(&plan), ["execute V2__b", "rebase B2__base [B2__base]", "execute V3__c"]);
    }

    #[test]
    fn database_behind_baseline_without_files_is_an_error() {
        let d = dir(&["B2__base.sql", "V3__c.sql"]);
        let err = plan_migrations(&d, &[applied("V1__a.sql", Execution::Executed)], None).unwrap_err();
        assert!(err.to_string().contains("behind baseline"), "{err}");
    }

    #[test]
    fn rebased_database_only_runs_new_migrations() {
        let d = dir(&["B3__base.sql", "V4__d.sql"]);
        let history = [applied("B3__base.sql", Execution::Rebased)];
        assert_eq!(summary(&plan_migrations(&d, &history, None).unwrap()), ["execute V4__d"]);
        let history =
            [applied("B3__base.sql", Execution::Rebased), applied("V4__d.sql", Execution::Executed)];
        assert!(plan_migrations(&d, &history, None).unwrap().is_empty());
    }

    #[test]
    fn modified_applied_migration_is_detected() {
        let d = dir(&["V1__a.sql"]);
        let mut h = applied("V1__a.sql", Execution::Executed);
        h.checksum = "0".repeat(64);
        assert!(plan_migrations(&d, &[h], None).unwrap_err().to_string().contains("checksum mismatch"));
    }

    #[test]
    fn missing_or_out_of_order_migrations_are_errors() {
        let err = plan_migrations(&dir(&["V2__b.sql"]), &[applied("V1__a.sql", Execution::Executed)], None)
            .unwrap_err();
        assert!(err.to_string().contains("missing"), "{err}");
        let err = plan_migrations(
            &dir(&["V1__a.sql", "V2__b.sql", "V3__c.sql"]),
            &[applied("V1__a.sql", Execution::Executed), applied("V3__c.sql", Execution::Executed)],
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("out of order"), "{err}");
    }

    #[test]
    fn status_merges_files_and_history() {
        let d = dir(&["B2__base.sql", "V3__c.sql"]);
        let history = [applied("V1__a.sql", Execution::Executed), applied("V2__b.sql", Execution::Executed)];
        let states: Vec<String> =
            status(&d, &history).iter().map(|e| format!("{} {}", e.version, e.state)).collect();
        assert_eq!(
            states,
            [
                "1 executed (file squashed or missing)",
                "2 executed (file squashed or missing)",
                "2 pending rebase",
                "3 pending"
            ]
        );
    }

    #[test]
    fn replay_uses_the_latest_baseline() {
        let d = dir(&["V1__a.sql", "B2__base.sql", "V2__b.sql", "V3__c.sql"]);
        let names: Vec<String> = d.replay_up_to(3).iter().map(|f| f.to_string()).collect();
        assert_eq!(names, ["B2__base", "V3__c"]);
        let names: Vec<String> = d.replay_up_to(1).iter().map(|f| f.to_string()).collect();
        assert_eq!(names, ["V1__a"]);
    }
}
