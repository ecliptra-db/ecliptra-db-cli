//! `ecliptra migrate …`: the versioned-migrations workflow.

use crate::analysis::{self, AnalysisArgs, Input};
use crate::config::{Config, VersionFormat};
use crate::migrate_analysis::{self, MigrationAnalysis};
use crate::{ask, confirm, output, PlanFormat, EXIT_ANALYSIS};
use anyhow::{bail, Context, Result};
use clap::Subcommand;
use ecliptra_core::migrate::{self, MigrationKind, MigrationStep};
use ecliptra_core::model::QualifiedName;
use ecliptra_core::{
    build_plan, concurrent_index_steps, Change, Dialect, Driver, MigrateOptions, MigrationDir, MigrationFile,
    Plan, SqlSource, Step, TxMode,
};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Subcommand)]
pub enum MigrateCommand {
    /// Create the next migration from the difference between the migrations and the
    /// desired schema (or an empty one with --empty)
    New {
        /// Short description, used in the file name (e.g. add_orders)
        name: String,
        /// Create an empty migration to write by hand
        #[arg(long)]
        empty: bool,
        /// With --empty: `none` starts the file with `-- ecliptra:txmode none`, for
        /// CREATE INDEX CONCURRENTLY
        #[arg(long, value_enum, requires = "empty", value_name = "MODE")]
        txmode: Option<TxModeArg>,
        /// Put index builds on existing tables into a second migration that builds them with
        /// CONCURRENTLY, without blocking writes [default: migrations.concurrent_indexes]
        #[arg(long, conflicts_with = "empty")]
        concurrent_indexes: bool,
        /// Drops don't fail the analysis
        #[arg(long)]
        allow_destructive: bool,
        #[command(flatten)]
        analysis: AnalysisArgs,
    },
    /// Show applied, pending and squashed migrations
    Status {
        #[arg(long, value_enum, default_value_t = StatusFormat::Text)]
        format: StatusFormat,
    },
    /// Apply pending migrations; baselines are executed on empty databases and
    /// rebased onto (verified, recorded, not executed) on existing ones
    Apply {
        /// Print the plan without applying it
        #[arg(long)]
        dry_run: bool,
        /// Do not ask for confirmation
        #[arg(short, long)]
        yes: bool,
        /// Stop at this version
        #[arg(long)]
        to: Option<u64>,
        /// Record baselines without checking that the live schema matches them
        #[arg(long)]
        no_verify_baseline: bool,
        #[arg(long, value_enum, default_value_t = PlanFormat::Text)]
        format: PlanFormat,
        /// Drops don't fail the analysis
        #[arg(long)]
        allow_destructive: bool,
        #[command(flatten)]
        analysis: AnalysisArgs,
    },
    /// Abandon a partly applied `-- ecliptra:txmode none` migration: drop the indexes it
    /// built and forget its progress, so that it (or a corrected file) runs from the start
    Resolve {
        /// Version of the partly applied migration
        version: u64,
        /// Roll it back (currently the only way to resolve one)
        #[arg(long, required = true)]
        rolled_back: bool,
        /// Do not ask for confirmation
        #[arg(short, long)]
        yes: bool,
    },
    /// Combine all migrations up to a version into one baseline (B<version>__<name>.sql)
    Squash {
        /// Last version to include [default: latest]
        #[arg(long)]
        to: Option<u64>,
        /// Name of the baseline file
        #[arg(long, default_value = "baseline")]
        name: String,
        /// Keep the squashed files (lets databases still behind the baseline catch up)
        #[arg(long)]
        keep_files: bool,
        /// Squash even if unmanaged objects or data statements would be lost
        #[arg(long)]
        force: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum TxModeArg {
    File,
    None,
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum StatusFormat {
    Text,
    Json,
}

pub async fn run(cmd: MigrateCommand, driver: &dyn Driver, cfg: &Config) -> Result<ExitCode> {
    match cmd {
        MigrateCommand::New { name, empty, txmode, concurrent_indexes, allow_destructive, analysis } => {
            let opts = NewArgs {
                empty,
                no_transaction: txmode == Some(TxModeArg::None),
                concurrent_indexes: concurrent_indexes || cfg.concurrent_indexes,
                allow_destructive: allow_destructive || cfg.allow_destructive,
            };
            new(driver, cfg, &name, opts, &analysis).await
        }
        MigrateCommand::Status { format } => status(driver, cfg, format).await,
        MigrateCommand::Apply {
            dry_run,
            yes,
            to,
            no_verify_baseline,
            format,
            allow_destructive,
            analysis,
        } => {
            let opts = ApplyArgs {
                dry_run,
                yes,
                to,
                verify_baselines: !no_verify_baseline,
                format,
                allow_destructive: allow_destructive || cfg.allow_destructive,
            };
            apply(driver, cfg, opts, &analysis).await
        }
        MigrateCommand::Resolve { version, rolled_back: _, yes } => resolve(driver, cfg, version, yes).await,
        MigrateCommand::Squash { to, name, keep_files, force } => {
            squash(driver, cfg, to, &name, keep_files, force).await
        }
    }
}

/// Reads `*.sql` files from the migrations directory (missing directory = no migrations) and
/// checks their statements against their txmode, so that nothing runs when a file is invalid.
pub fn load_dir(path: &Path, dialect: &dyn Dialect) -> Result<MigrationDir> {
    let dir = read_dir(path)?;
    migrate::validate(&dir, dialect)?;
    Ok(dir)
}

fn read_dir(path: &Path) -> Result<MigrationDir> {
    let mut files = Vec::new();
    if path.exists() {
        for entry in std::fs::read_dir(path).with_context(|| format!("reading {}", path.display()))? {
            let p = entry?.path();
            if p.extension().is_some_and(|e| e == "sql") {
                let name = p.file_name().unwrap().to_string_lossy().into_owned();
                let sql = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
                files.push(MigrationFile::parse(&name, sql)?);
            }
        }
    }
    Ok(MigrationDir::new(files)?)
}

fn sources(files: &[&MigrationFile]) -> Vec<SqlSource> {
    files.iter().map(|f| SqlSource::from(*f)).collect()
}

fn sanitize(name: &str) -> Result<String> {
    let s: String = name
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
        .collect();
    let s = s.trim_matches('_').to_string();
    if s.is_empty() {
        bail!("migration name {name:?} must contain letters or digits");
    }
    Ok(s)
}

/// Digits used for versions in file names: keeps the existing width, at least 4.
fn width(dir: &MigrationDir) -> usize {
    dir.files.iter().map(|f| f.file_name[1..].find("__").unwrap_or(0)).max().unwrap_or(0).max(4)
}

fn next_version(dir: &MigrationDir, format: VersionFormat) -> Result<u64> {
    let latest = dir.latest_version();
    match format {
        VersionFormat::Sequence => Ok(latest + 1),
        VersionFormat::Timestamp => {
            let v = utc_timestamp_version(SystemTime::now());
            if v <= latest {
                bail!("timestamp version {v} is not newer than the latest migration {latest}");
            }
            Ok(v)
        }
    }
}

/// `YYYYMMDDHHMMSS` in UTC.
fn utc_timestamp_version(t: SystemTime) -> u64 {
    let secs = t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    format!("{year:04}{month:02}{day:02}{h:02}{m:02}{s:02}").parse().unwrap()
}

struct NewArgs {
    empty: bool,
    /// `--txmode none` with `--empty`.
    no_transaction: bool,
    concurrent_indexes: bool,
    allow_destructive: bool,
}

const TXMODE_NONE_HEADER: &str = "-- ecliptra:txmode none\n";

/// Appends the given plan steps, with their findings as comments, rendered by `render`.
fn write_steps(
    content: &mut String,
    plan: &Plan,
    steps: &[usize],
    outcome: Option<&analysis::Outcome>,
    render: impl Fn(&Step) -> Vec<String>,
) {
    for &i in steps {
        let step = &plan.steps[i];
        content.push('\n');
        if step.destructive {
            content.push_str(&format!("-- WARNING destructive: {}\n", step.description));
        } else {
            content.push_str(&format!("-- {}\n", step.description));
        }
        for f in outcome.iter().flat_map(|a| a.report.for_step(i)) {
            content.push_str(&output::finding_comment(f));
            content.push('\n');
            if let Some(hint) = &f.hint {
                content.push_str(&format!("--   hint: {hint}\n"));
            }
        }
        for stmt in render(step) {
            content.push_str(&format!("{stmt};\n"));
        }
    }
}

async fn new(
    driver: &dyn Driver,
    cfg: &Config,
    name: &str,
    opts: NewArgs,
    args: &AnalysisArgs,
) -> Result<ExitCode> {
    let name = sanitize(name)?;
    let dir = load_dir(&cfg.migrations_dir, driver.dialect())?;
    let version = next_version(&dir, cfg.version_format)?;
    let width = width(&dir);
    let file_name = |version: u64, name: &str| {
        MigrationFile::file_name_for(MigrationKind::Versioned, version, name, width)
    };

    let schema_exists = cfg.paths.iter().any(|p| p.exists() || p.to_string_lossy().contains('*'));
    if opts.empty || !schema_exists {
        if !opts.empty {
            eprintln!("{} no desired schema found; creating an empty migration", output::warn_label());
        }
        let content = if opts.no_transaction {
            format!(
                "{TXMODE_NONE_HEADER}-- ecliptra migration {version}: {name}\n\
                 -- Each statement runs on its own, outside a transaction. Allowed:\n\
                 --   CREATE [UNIQUE] INDEX CONCURRENTLY <name> ON <schema>.<table> ...;\n\
                 --   DROP INDEX CONCURRENTLY [IF EXISTS] <schema>.<name>;\n\
                 --   SET maintenance_work_mem | max_parallel_maintenance_workers | statement_timeout | lock_timeout = ...;\n\n"
            )
        } else {
            format!(
                "-- ecliptra migration {version}: {name}\n-- Write the migration below. It runs in a single transaction.\n\n"
            )
        };
        std::fs::create_dir_all(&cfg.migrations_dir)?;
        let path = cfg.migrations_dir.join(file_name(version, &name));
        std::fs::write(&path, content)?;
        println!("created {}", path.display());
        return Ok(ExitCode::SUCCESS);
    }

    let dialect = driver.dialect();
    let desired = driver.load_desired(&crate::read_sources(cfg)?, &cfg.schemas).await?;
    for obj in &desired.unmanaged {
        eprintln!("{} {obj} is not managed by ecliptra yet and will be ignored", output::warn_label());
    }
    let replay = dir.replay_up_to(dir.latest_version());
    let migrated = driver.load_desired(&sources(&replay), &cfg.schemas).await?;
    let plan = build_plan(dialect, &migrated, &desired)?;
    if plan.is_empty() {
        println!("No changes: the migrations already produce the desired schema. Use --empty for a manual migration.");
        return Ok(ExitCode::SUCCESS);
    }

    let candidates = concurrent_index_steps(&plan, &migrated, dialect);
    let moved = if opts.concurrent_indexes { candidates.clone() } else { BTreeSet::new() };
    let concurrent_indexes: BTreeSet<QualifiedName> = moved
        .iter()
        .filter_map(|&i| match &plan.steps[i].change {
            Change::CreateIndex { table, index } => {
                Some(QualifiedName::new(table.schema.clone(), index.name.clone()))
            }
            _ => None,
        })
        .collect();
    let regular: Vec<usize> = (0..plan.steps.len()).filter(|i| !moved.contains(i)).collect();
    let moved: Vec<usize> = moved.into_iter().collect();

    // One file for the regular steps and one for the concurrent builds, which run after it.
    let mut files: Vec<(String, String)> = Vec::new();
    let mut next = version;
    let outcome = analysis::run(
        cfg,
        args,
        cfg.analysis_mode,
        opts.allow_destructive,
        Input { dialect, current: &migrated, desired: &desired, plan: &plan, concurrent_indexes },
    );
    if !regular.is_empty() {
        let mut content = format!(
            "-- ecliptra migration {next}: {name}\n-- Generated from the desired schema. Review before committing.\n"
        );
        write_steps(&mut content, &plan, &regular, outcome.as_ref(), |s| s.statements.clone());
        files.push((file_name(next, &name), content));
        next += 1;
    }
    if !moved.is_empty() {
        let name = if regular.is_empty() { name.clone() } else { format!("{name}_indexes") };
        let mut content = format!(
            "{TXMODE_NONE_HEADER}-- ecliptra migration {next}: {name}\n\
             -- Generated from the desired schema. Review before committing.\n\
             -- Builds indexes with CONCURRENTLY, outside a transaction, so they don't block writes.\n\
             -- ecliptra resumes this file if it is interrupted, and records it only once every index is valid.\n"
        );
        write_steps(&mut content, &plan, &moved, outcome.as_ref(), |s| {
            dialect.render_concurrent(&s.change).expect("only steps with a concurrent form are moved")
        });
        files.push((file_name(next, &name), content));
    }

    if let Some(a) = outcome.as_ref().filter(|a| a.failed()) {
        output::print_findings_titled(a, "Analysis", false);
        output::print_analysis_failure(a);
        let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
        let verb = if names.len() == 1 { "was" } else { "were" };
        eprintln!("{} {} {verb} not written", output::error_label(), names.join(" and "));
        return Ok(ExitCode::from(EXIT_ANALYSIS));
    }
    std::fs::create_dir_all(&cfg.migrations_dir)?;
    for (file_name, content) in &files {
        let path = cfg.migrations_dir.join(file_name);
        std::fs::write(&path, content)?;
        println!("created {}", path.display());
    }
    println!();
    if let Some(a) = &outcome {
        output::print_findings_titled(a, "Analysis", false);
    }
    if !opts.concurrent_indexes && !candidates.is_empty() {
        eprintln!(
            "{} {} index build(s) on existing tables block writes while they run; \
             --concurrent-indexes puts them in a separate migration built with CONCURRENTLY",
            output::tip_label(),
            candidates.len()
        );
    }
    Ok(ExitCode::SUCCESS)
}

async fn status(driver: &dyn Driver, cfg: &Config, format: StatusFormat) -> Result<ExitCode> {
    let dir = load_dir(&cfg.migrations_dir, driver.dialect())?;
    let history = driver.migration_history().await?;
    let progress = driver.migration_progress().await?;
    let entries = migrate::status(&dir, &history, &progress);
    let current = history.iter().map(|h| h.version).max().unwrap_or(0);
    match format {
        StatusFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "database_version": current,
                "latest_version": dir.latest_version(),
                "migrations": entries,
            }))?
        ),
        StatusFormat::Text => {
            println!("Database version: {current} (latest available: {})\n", dir.latest_version());
            if entries.is_empty() {
                println!("No migrations in {}", cfg.migrations_dir.display());
            } else {
                println!("  {:<16} {:<10} {:<28} STATE", "VERSION", "KIND", "NAME");
                for e in entries {
                    println!("  {:<16} {:<10} {:<28} {}", e.version, e.kind.as_str(), e.name, e.state);
                }
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

struct ApplyArgs {
    dry_run: bool,
    yes: bool,
    to: Option<u64>,
    verify_baselines: bool,
    format: PlanFormat,
    allow_destructive: bool,
}

async fn apply(driver: &dyn Driver, cfg: &Config, opts: ApplyArgs, args: &AnalysisArgs) -> Result<ExitCode> {
    let ApplyArgs { dry_run, yes, to, verify_baselines, format, allow_destructive } = opts;
    let dir = load_dir(&cfg.migrations_dir, driver.dialect())?;
    let history = driver.migration_history().await?;
    let progress = driver.migration_progress().await?;
    let plan = migrate::plan_migrations(&dir, &history, &progress, to)?;
    let analysis =
        migrate_analysis::analyze_pending(driver, cfg, args, allow_destructive, &dir, &plan).await?;
    print_plan(&plan, format, analysis.as_ref());
    if let Some(a) = analysis.as_ref().filter(|a| a.failed()) {
        a.print_failure();
        return Ok(ExitCode::from(EXIT_ANALYSIS));
    }
    if plan.is_empty() || dry_run {
        return Ok(ExitCode::SUCCESS);
    }
    if !yes && !confirm(plan.steps.len())? {
        eprintln!("aborted");
        return Ok(ExitCode::FAILURE);
    }
    let opts = MigrateOptions {
        schemas: cfg.schemas.clone(),
        target: to,
        expected_fingerprint: Some(plan.fingerprint()),
        verify_baselines,
        lock_timeout: cfg.lock_timeout,
        concurrent_lock_timeout: cfg.concurrent_lock_timeout,
        applied_by: format!("ecliptra-cli/{}", env!("CARGO_PKG_VERSION")),
    };
    let report = driver.migrate(&dir, &opts).await?;
    eprintln!(
        "{} database at version {}: {} executed, {} rebased in {} ms",
        output::ok_label(),
        report.version,
        report.executed,
        report.rebased,
        report.duration_ms
    );
    Ok(ExitCode::SUCCESS)
}

fn print_plan(plan: &migrate::MigrationPlan, format: PlanFormat, analysis: Option<&MigrationAnalysis>) {
    match format {
        PlanFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "fingerprint": plan.fingerprint(),
                "current_version": plan.current_version,
                "target_version": plan.target_version,
                "resume": plan.resume,
                "steps": plan.steps,
                "analysis": analysis.map(MigrationAnalysis::to_json),
            }))
            .expect("serializable")
        ),
        PlanFormat::Sql => {
            for step in &plan.steps {
                match step {
                    MigrationStep::Execute { file } => print!("-- {file}\n{}\n", file.sql.trim_end()),
                    MigrationStep::Rebase { file, .. } => println!("-- {file}: rebase (not executed)"),
                }
            }
            if let Some(a) = analysis {
                a.print_comments();
            }
        }
        PlanFormat::Text => {
            if plan.is_empty() {
                println!("No pending migrations. Database is at version {}.", plan.current_version);
                return;
            }
            println!(
                "Migration plan {}: version {} -> {}\n",
                plan.fingerprint(),
                plan.current_version,
                plan.target_version
            );
            for step in &plan.steps {
                match step {
                    MigrationStep::Execute { file } => {
                        let resume = plan.resume.filter(|r| r.version == file.version);
                        let note = match (file.tx_mode, resume) {
                            (TxMode::None, Some(r)) => format!(
                                "  (no transaction, resumes at statement {}/{})",
                                r.statements_done + 1,
                                r.statements_total
                            ),
                            (TxMode::None, None) => "  (no transaction, statement by statement)".into(),
                            (TxMode::File, _) => String::new(),
                        };
                        println!("  + execute {file}{note}")
                    }
                    MigrationStep::Rebase { file, .. } => {
                        println!("  ~ rebase onto {file} (verify schema, record without executing)")
                    }
                }
            }
            println!();
            if let Some(a) = analysis {
                a.print_text();
            }
        }
    }
}

async fn resolve(driver: &dyn Driver, cfg: &Config, version: u64, yes: bool) -> Result<ExitCode> {
    let progress = driver.migration_progress().await?;
    let Some(p) = progress.iter().find(|p| p.version == version) else {
        bail!("migration {version} isn't partly applied; nothing to resolve");
    };
    println!(
        "Migration {version} ({}) is partly applied: {}/{} statement(s) done.",
        p.name,
        p.statements_done,
        p.statements.len()
    );
    if let Some(e) = &p.last_error {
        println!("Last error: {}", e.lines().next().unwrap_or_default());
    }
    println!();
    for (i, sql) in p.statements.iter().enumerate() {
        let state = match i.cmp(&p.statements_done) {
            std::cmp::Ordering::Less => "done",
            std::cmp::Ordering::Equal => "interrupted",
            std::cmp::Ordering::Greater => "not run",
        };
        println!("  {:>2}. [{state}] {sql}", i + 1);
    }
    println!(
        "\nRolling it back drops the indexes the done statements built (and an invalid index the \
         interrupted one left), then forgets its progress so the file runs from the start next time. \
         Indexes it dropped are not restored.\n"
    );
    if !yes && !ask("Roll it back?")? {
        eprintln!("aborted");
        return Ok(ExitCode::FAILURE);
    }
    let opts = MigrateOptions {
        schemas: cfg.schemas.clone(),
        lock_timeout: cfg.lock_timeout,
        concurrent_lock_timeout: cfg.concurrent_lock_timeout,
        applied_by: format!("ecliptra-cli/{}", env!("CARGO_PKG_VERSION")),
        ..Default::default()
    };
    let report = driver.resolve_rolled_back(version, &opts).await?;
    for i in &report.dropped {
        println!("dropped index {i}");
    }
    for i in &report.left_in_place {
        println!(
            "{} left index {i} in place: it is valid and may have been built by the interrupted statement; drop it by hand if it was",
            output::warn_label()
        );
    }
    for i in &report.not_restored {
        println!("{} index {i} was dropped by the migration and is not restored", output::warn_label());
    }
    eprintln!("{} migration {version} rolled back; it will run from the start", output::ok_label());
    Ok(ExitCode::SUCCESS)
}

async fn squash(
    driver: &dyn Driver,
    cfg: &Config,
    to: Option<u64>,
    name: &str,
    keep_files: bool,
    force: bool,
) -> Result<ExitCode> {
    let name = sanitize(name)?;
    let dir = load_dir(&cfg.migrations_dir, driver.dialect())?;
    let to = match to {
        Some(v) => v,
        None => dir.versioned().map(|f| f.version).max().context("no versioned migrations to squash")?,
    };
    let Some(last) = dir.versioned().find(|f| f.version == to) else {
        bail!("there is no versioned migration with version {to}");
    };
    if dir.baselines().any(|b| b.version == to) {
        bail!("a baseline for version {to} already exists");
    }
    let replay = dir.replay_up_to(to);
    let squashed: Vec<&MigrationFile> = dir.files.iter().filter(|f| f.version <= to).collect();

    let db = driver.load_desired(&sources(&replay), &cfg.schemas).await?;
    let mut lost: Vec<String> =
        db.unmanaged.iter().map(|o| format!("{o} (not managed, not in the snapshot)")).collect();
    for f in replay.iter().filter(|f| f.kind == MigrationKind::Versioned) {
        if let Some(stmt) = data_statement(&f.sql) {
            lost.push(format!("{f}: data statement `{stmt}` (only the schema is snapshotted)"));
        }
    }
    if !lost.is_empty() {
        let list = lost.join("\n  - ");
        if force {
            eprintln!(
                "{} squashing anyway (--force), these are not carried over:\n  - {list}",
                output::warn_label()
            );
        } else {
            bail!("squashing would lose:\n  - {list}\nmove them to a new migration, or re-run with --force");
        }
    }

    let first = replay.first().map(|f| f.to_string()).unwrap_or_default();
    let header = format!(
        "-- ecliptra baseline as of version {to} ({first} .. {last}).\n\
         -- Empty databases execute it instead of the migrations it replaces. Databases already at\n\
         -- version {to} or later only record it, after checking that their schema matches.\n"
    );
    let snapshot = driver.dialect().render_database(&db);
    let body = snapshot.split_once('\n').map_or(snapshot.as_str(), |(first, rest)| {
        if first.starts_with("-- Generated by ecliptra") {
            rest
        } else {
            snapshot.as_str()
        }
    });
    let width = last.file_name[1..].find("__").unwrap_or(4);
    let file_name = MigrationFile::file_name_for(MigrationKind::Baseline, to, &name, width);
    let path: PathBuf = cfg.migrations_dir.join(&file_name);
    std::fs::write(&path, format!("{header}{body}"))?;
    println!("created {}", path.display());

    if keep_files {
        println!("kept {} squashed file(s)", squashed.len());
    } else {
        for f in &squashed {
            std::fs::remove_file(cfg.migrations_dir.join(&f.file_name))?;
            println!("removed {}", f.file_name);
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// First data-modifying statement in `sql`, if any (best effort, line based).
fn data_statement(sql: &str) -> Option<String> {
    sql.lines().map(str::trim_start).find_map(|line| {
        let word = line.split(|c: char| !c.is_ascii_alphabetic()).next()?.to_ascii_uppercase();
        matches!(word.as_str(), "INSERT" | "UPDATE" | "DELETE" | "COPY" | "MERGE" | "TRUNCATE")
            .then(|| line.chars().take(60).collect())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn timestamp_versions() {
        let t = UNIX_EPOCH + Duration::from_secs(1_766_000_000); // 2025-12-17T19:33:20Z
        assert_eq!(utc_timestamp_version(t), 20251217193320);
        assert_eq!(utc_timestamp_version(UNIX_EPOCH + Duration::from_secs(951_782_400)), 20000229000000);
    }

    #[test]
    fn names_are_sanitized() {
        assert_eq!(sanitize("Add Orders-table").unwrap(), "add_orders_table");
        assert!(sanitize("--").is_err());
    }

    #[test]
    fn detects_data_statements() {
        assert!(data_statement("CREATE TABLE t (id int);\n  insert into t values (1);").is_some());
        assert!(data_statement("CREATE TABLE inserts (id int);").is_none());
    }
}
