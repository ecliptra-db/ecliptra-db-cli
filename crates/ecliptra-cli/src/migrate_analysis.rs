//! Plan analysis for versioned migrations.
//!
//! There is no SQL parser, so a migration is analyzed by its effect: the migrations before it
//! and the migrations up to it are replayed in the dev database, the two schemas are diffed
//! like a declarative plan, and that plan is analyzed. Renames in the migration are carried
//! over to the "before" schema first (see [`ecliptra_core::Dialect::apply_renames`]), so they
//! don't look like drop + create.

use crate::analysis::{self, AnalysisArgs, Input, Outcome};
use crate::config::{AnalysisMode, Config};
use crate::output;
use ecliptra_core::analyze::Severity;
use ecliptra_core::migrate::{MigrationKind, MigrationPlan, MigrationStep};
use ecliptra_core::model::QualifiedName;
use ecliptra_core::TxMode;
use ecliptra_core::{build_plan, Database, Driver, MigrationDir, MigrationFile, Plan, SqlSource};
use std::collections::{BTreeSet, HashMap};

/// The analysis of one migration file.
pub struct FileAnalysis {
    pub file: String,
    /// The schema changes the file makes, as ecliptra would plan them.
    pub plan: Plan,
    /// Why the file couldn't be analyzed, if it couldn't.
    pub result: Result<Outcome, String>,
}

pub struct MigrationAnalysis {
    pub mode: AnalysisMode,
    pub fail_on: Severity,
    pub files: Vec<FileAnalysis>,
}

impl MigrationAnalysis {
    pub fn blocking(&self) -> usize {
        self.files.iter().filter_map(|f| f.result.as_ref().ok()).map(Outcome::blocking).sum()
    }

    pub fn failed(&self) -> bool {
        self.blocking() > 0
    }

    pub fn to_json(&self) -> serde_json::Value {
        let files: Vec<serde_json::Value> = self
            .files
            .iter()
            .map(|f| match &f.result {
                Ok(o) => {
                    let mut v = o.to_json();
                    // Steps index the derived plan, which isn't printed; name the change instead.
                    if let Some(findings) = v["findings"].as_array_mut() {
                        for finding in findings {
                            let step = finding.as_object_mut().and_then(|o| o.remove("step"));
                            let change = step
                                .and_then(|s| s.as_u64())
                                .and_then(|s| f.plan.steps.get(s as usize))
                                .map(|s| s.description.clone());
                            finding["change"] = change.into();
                        }
                    }
                    let obj = v.as_object_mut().expect("object");
                    obj.remove("mode");
                    obj.remove("fail_on");
                    obj.insert("file".into(), f.file.clone().into());
                    obj.insert("error".into(), serde_json::Value::Null);
                    v
                }
                Err(e) => serde_json::json!({ "file": f.file, "error": e, "failed": false, "findings": [] }),
            })
            .collect();
        serde_json::json!({
            "mode": self.mode.as_str(),
            "fail_on": self.fail_on,
            "failed": self.failed(),
            "files": files,
        })
    }

    pub fn print_text(&self) {
        for f in &self.files {
            match &f.result {
                Ok(o) => output::print_findings_titled(o, &format!("Analysis of {}", f.file), false),
                Err(e) => eprintln!("{} could not analyze {}: {e}", output::warn_label(), f.file),
            }
        }
    }

    pub fn print_comments(&self) {
        for f in &self.files {
            match &f.result {
                Ok(o) => {
                    for line in output::findings_as_comments(o, &format!("Analysis of {}", f.file)) {
                        eprintln!("{line}");
                    }
                }
                Err(e) => eprintln!("-- could not analyze {}: {e}", f.file),
            }
        }
    }

    pub fn print_failure(&self) {
        output::print_analysis_failure_count(self.blocking(), self.fail_on);
    }
}

fn sources(files: &[&MigrationFile]) -> Vec<SqlSource> {
    files.iter().map(|f| SqlSource::from(*f)).collect()
}

/// The indexes a `txmode none` migration builds or drops with CONCURRENTLY.
fn concurrent_indexes(dialect: &dyn ecliptra_core::Dialect, file: &MigrationFile) -> BTreeSet<QualifiedName> {
    if file.tx_mode != TxMode::None {
        return BTreeSet::new();
    }
    dialect.split_statements(&file.sql).iter().filter_map(|s| s.kind.index()).collect()
}

/// Replays migration files in the dev database, remembering results: the schema after one
/// migration is the schema before the next.
struct Replayer<'a> {
    driver: &'a dyn Driver,
    schemas: &'a [String],
    cache: HashMap<Vec<String>, Database>,
}

impl Replayer<'_> {
    async fn load(&mut self, files: &[&MigrationFile]) -> Result<Database, String> {
        let key: Vec<String> = files.iter().map(|f| f.file_name.clone()).collect();
        if let Some(db) = self.cache.get(&key) {
            return Ok(db.clone());
        }
        let db = if files.is_empty() {
            Database::default()
        } else {
            self.driver.load_desired(&sources(files), self.schemas).await.map_err(|e| e.to_string())?
        };
        self.cache.insert(key, db.clone());
        Ok(db)
    }
}

/// `db` without the tables that `keep` doesn't have.
fn restrict_to(db: &Database, keep: &Database) -> Database {
    let mut db = db.clone();
    for schema in db.schemas.values_mut() {
        schema.tables.retain(|_, t| keep.table(&t.name).is_some());
    }
    db
}

/// Analyzes every versioned migration that `plan` executes. Baselines (run only on empty
/// databases) and rebases (not executed) are skipped. Returns `None` when the analysis is off.
pub async fn analyze_pending(
    driver: &dyn Driver,
    cfg: &Config,
    args: &AnalysisArgs,
    allow_destructive: bool,
    dir: &MigrationDir,
    plan: &MigrationPlan,
) -> anyhow::Result<Option<MigrationAnalysis>> {
    let mode = args.mode.unwrap_or(cfg.analysis_mode);
    let pending: Vec<&MigrationFile> = plan
        .steps
        .iter()
        .filter_map(|s| match s {
            MigrationStep::Execute { file } if file.kind == MigrationKind::Versioned => Some(file),
            _ => None,
        })
        .collect();
    if mode == AnalysisMode::Off || pending.is_empty() {
        return Ok(None);
    }
    let live = driver.inspect(&cfg.schemas).await?;
    let dialect = driver.dialect();
    let mut replayer = Replayer { driver, schemas: &cfg.schemas, cache: HashMap::new() };
    let mut files = Vec::new();
    // The tables that already exist (and may hold rows) when the next migration runs: those of
    // the live database, followed through the renames of the pending migrations before it.
    // Tables created by pending migrations are empty and unused, so lock rules skip them.
    let mut existing: Option<Database> = None;
    for file in pending {
        let before_files = dir.replay_up_to(file.version.saturating_sub(1));
        let mut after_files = before_files.clone();
        after_files.push(file);
        let derived = async {
            let before = replayer.load(&before_files).await?;
            let after = replayer.load(&after_files).await?;
            let mut renamed = before.clone();
            dialect.apply_renames(&file.sql, &mut renamed);
            let plan = build_plan(dialect, &renamed, &after).map_err(|e| e.to_string())?;
            Ok::<_, String>((before, plan, after))
        }
        .await;
        let (plan, result) = match derived {
            Ok((before, plan, after)) => {
                let mut current = match existing.take() {
                    Some(e) => restrict_to(&before, &e),
                    None => restrict_to(&before, &live),
                };
                dialect.apply_renames(&file.sql, &mut current);
                let outcome = analysis::run(
                    cfg,
                    args,
                    mode,
                    allow_destructive,
                    Input {
                        dialect,
                        current: &current,
                        desired: &after,
                        plan: &plan,
                        concurrent_indexes: concurrent_indexes(dialect, file),
                    },
                )
                .expect("analysis is on");
                existing = Some(restrict_to(&after, &current));
                (plan, Ok(outcome))
            }
            Err(e) => (Plan::default(), Err(e)),
        };
        files.push(FileAnalysis { file: file.file_name.clone(), plan, result });
    }
    Ok(Some(MigrationAnalysis { mode, fail_on: args.fail_on.unwrap_or(cfg.fail_on), files }))
}
