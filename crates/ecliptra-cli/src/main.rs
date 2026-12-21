mod analysis;
mod config;
mod migrate_analysis;
mod migrate_cmd;
mod output;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use config::{Config, Overrides};
use ecliptra_core::{ApplyOptions, Driver, SqlSource};
use ecliptra_postgres::PostgresDriver;
use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

/// Exit code used by `check` (and `plan --exit-code`) when the database differs from the desired schema.
const EXIT_DRIFT: u8 = 2;
/// Exit code used when the plan analysis fails (mode `fail`). Takes precedence over [`EXIT_DRIFT`].
pub(crate) const EXIT_ANALYSIS: u8 = 3;

#[derive(Parser)]
#[command(name = "ecliptra", version, about = "Declarative database schema management", long_about = None)]
struct Cli {
    /// Config file [default: ./ecliptra.toml if present]
    #[arg(short, long, global = true, env = "ECLIPTRA_CONFIG")]
    config: Option<PathBuf>,

    /// Target database URL (overrides database.url)
    #[arg(long, global = true, env = "ECLIPTRA_DATABASE_URL", hide_env_values = true)]
    url: Option<String>,

    /// Server for temporary dev databases (overrides database.dev_url)
    #[arg(long, global = true, env = "ECLIPTRA_DEV_URL", hide_env_values = true)]
    dev_url: Option<String>,

    /// Managed schema; repeatable (overrides database.schemas)
    #[arg(long = "schema", global = true)]
    schemas: Vec<String>,

    /// Desired schema file, directory or glob; repeatable (overrides schema.paths)
    #[arg(long = "src", global = true)]
    paths: Vec<String>,

    /// Increase log verbosity (-v, -vv)
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create an ecliptra.toml and a schema/ directory
    Init {
        /// Overwrite existing files
        #[arg(long)]
        force: bool,
    },
    /// Print the current database schema
    Inspect {
        #[arg(long, value_enum, default_value_t = InspectFormat::Sql)]
        format: InspectFormat,
    },
    /// Show the changes needed to reach the desired schema (dry run)
    #[command(visible_alias = "diff")]
    Plan {
        #[arg(long, value_enum, default_value_t = PlanFormat::Text)]
        format: PlanFormat,
        /// Exit with code 2 when there are changes
        #[arg(long)]
        exit_code: bool,
        /// Build indexes on existing tables with CONCURRENTLY, after the transaction
        /// commits [default: apply.concurrent_indexes]
        #[arg(long)]
        concurrent_indexes: bool,
        /// Analyze as `apply --allow-destructive` would: drops don't fail the analysis
        #[arg(long)]
        allow_destructive: bool,
        #[command(flatten)]
        analysis: analysis::AnalysisArgs,
    },
    /// Apply the desired schema to the database
    Apply {
        /// Print the plan without applying it
        #[arg(long)]
        dry_run: bool,
        /// Do not ask for confirmation
        #[arg(short, long)]
        yes: bool,
        /// Allow dropping schemas, tables, columns and types
        #[arg(long)]
        allow_destructive: bool,
        /// Build indexes on existing tables with CONCURRENTLY, after the transaction
        /// commits [default: apply.concurrent_indexes]
        #[arg(long)]
        concurrent_indexes: bool,
        #[arg(long, value_enum, default_value_t = PlanFormat::Text)]
        format: PlanFormat,
        #[command(flatten)]
        analysis: analysis::AnalysisArgs,
    },
    /// Exit 0 when the database matches the desired schema, 2 otherwise (3 if the analysis fails)
    Check {
        /// Build indexes on existing tables with CONCURRENTLY, after the transaction
        /// commits [default: apply.concurrent_indexes]
        #[arg(long)]
        concurrent_indexes: bool,
        #[command(flatten)]
        analysis: analysis::AnalysisArgs,
    },
    /// Analyze the plan and print only the findings (exit 3 when they fail)
    Analyze {
        #[arg(long, value_enum, default_value_t = ReportFormat::Text)]
        format: ReportFormat,
        /// Build indexes on existing tables with CONCURRENTLY, after the transaction
        /// commits [default: apply.concurrent_indexes]
        #[arg(long)]
        concurrent_indexes: bool,
        /// Analyze as `apply --allow-destructive` would: drops don't fail the analysis
        #[arg(long)]
        allow_destructive: bool,
        /// Mode defaults to `fail` here, whatever analysis.mode says
        #[command(flatten)]
        analysis: analysis::AnalysisArgs,
    },
    /// List the analysis rules with their default and configured severity (no database needed)
    Rules {
        #[arg(long, value_enum, default_value_t = ReportFormat::Text)]
        format: ReportFormat,
    },
    /// Versioned migrations: generate, apply, squash into baselines
    Migrate {
        #[command(subcommand)]
        command: migrate_cmd::MigrateCommand,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum InspectFormat {
    Sql,
    Json,
}

#[derive(Clone, Copy, ValueEnum, PartialEq)]
pub enum ReportFormat {
    Text,
    Json,
}

#[derive(Clone, Copy, ValueEnum, PartialEq)]
pub enum PlanFormat {
    Text,
    Sql,
    Json,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(cli.verbose);
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    match runtime.block_on(run(cli)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{} {e:#}", output::error_label());
            ExitCode::FAILURE
        }
    }
}

fn init_logging(verbose: u8) {
    let default = match verbose {
        0 => "warn",
        1 => "info",
        _ => "debug",
    };
    let filter = tracing_subscriber::EnvFilter::try_from_env("ECLIPTRA_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default));
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).without_time().init();
}

async fn run(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Command::Init { force } => return init(force),
        Command::Rules { format } => {
            output::print_rules(&Config::load_analysis(cli.config.as_deref())?, format);
            return Ok(ExitCode::SUCCESS);
        }
        _ => {}
    }
    let cfg = Config::load(
        cli.config.as_deref(),
        Overrides { url: cli.url, dev_url: cli.dev_url, schemas: cli.schemas, paths: cli.paths },
    )?;
    let driver = make_driver(&cfg)?;

    match cli.command {
        Command::Init { .. } | Command::Rules { .. } => unreachable!(),
        Command::Analyze { format, allow_destructive, concurrent_indexes, analysis } => {
            let computed = compute_plan(driver.as_ref(), &cfg, concurrent_indexes).await?;
            let outcome = analysis::run(
                &cfg,
                &analysis,
                config::AnalysisMode::Fail,
                allow_destructive || cfg.allow_destructive,
                computed.input(driver.dialect()),
            );
            output::print_analysis(&computed.plan, outcome.as_ref(), format);
            if let Some(a) = outcome.as_ref().filter(|a| a.failed()) {
                output::print_analysis_failure(a);
                return Ok(ExitCode::from(EXIT_ANALYSIS));
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Migrate { command } => migrate_cmd::run(command, driver.as_ref(), &cfg).await,
        Command::Inspect { format } => {
            let db = driver.inspect(&cfg.schemas).await?;
            match format {
                InspectFormat::Sql => print!("{}", driver.dialect().render_database(&db)),
                InspectFormat::Json => println!("{}", serde_json::to_string_pretty(&db)?),
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Plan { format, exit_code, concurrent_indexes, allow_destructive, analysis } => {
            let computed = compute_plan(driver.as_ref(), &cfg, concurrent_indexes).await?;
            let outcome = computed.analyze(
                driver.dialect(),
                &cfg,
                &analysis,
                allow_destructive || cfg.allow_destructive,
            );
            output::print_plan(&computed.plan, format, outcome.as_ref());
            if let Some(a) = outcome.as_ref().filter(|a| a.failed()) {
                output::print_analysis_failure(a);
                return Ok(ExitCode::from(EXIT_ANALYSIS));
            }
            Ok(if exit_code && !computed.plan.is_empty() {
                ExitCode::from(EXIT_DRIFT)
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Check { concurrent_indexes, analysis } => {
            let computed = compute_plan(driver.as_ref(), &cfg, concurrent_indexes).await?;
            if computed.plan.is_empty() {
                println!("in sync: the database matches the desired schema");
                return Ok(ExitCode::SUCCESS);
            }
            let outcome = computed.analyze(driver.dialect(), &cfg, &analysis, cfg.allow_destructive);
            output::print_plan(&computed.plan, PlanFormat::Text, outcome.as_ref());
            if let Some(a) = outcome.as_ref().filter(|a| a.failed()) {
                output::print_analysis_failure(a);
                return Ok(ExitCode::from(EXIT_ANALYSIS));
            }
            Ok(ExitCode::from(EXIT_DRIFT))
        }
        Command::Apply { dry_run, yes, allow_destructive, concurrent_indexes, format, analysis } => {
            let computed = compute_plan(driver.as_ref(), &cfg, concurrent_indexes).await?;
            let allow_destructive = allow_destructive || cfg.allow_destructive;
            let outcome = computed.analyze(driver.dialect(), &cfg, &analysis, allow_destructive);
            let plan = &computed.plan;
            output::print_plan(plan, format, outcome.as_ref());
            if let Some(a) = outcome.as_ref().filter(|a| a.failed()) {
                output::print_analysis_failure(a);
                return Ok(ExitCode::from(EXIT_ANALYSIS));
            }
            if plan.is_empty() || dry_run {
                return Ok(ExitCode::SUCCESS);
            }
            plan.ensure_allowed(allow_destructive)?;
            if !yes && !confirm(plan.steps.len())? {
                eprintln!("aborted");
                return Ok(ExitCode::FAILURE);
            }
            let opts = ApplyOptions {
                allow_destructive,
                lock_timeout: cfg.lock_timeout,
                applied_by: format!("ecliptra-cli/{}", env!("CARGO_PKG_VERSION")),
                concurrent_indexes: computed.concurrent,
                concurrent_lock_timeout: cfg.apply_concurrent_lock_timeout,
            };
            let report =
                driver.apply(&computed.desired, &cfg.schemas, Some(&plan.fingerprint()), &opts).await?;
            eprintln!(
                "{} applied {} statement(s) in {} ms (plan {})",
                output::ok_label(),
                report.statements,
                report.duration_ms,
                report.fingerprint
            );
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn make_driver(cfg: &Config) -> Result<Box<dyn Driver>> {
    match cfg.driver.as_str() {
        "postgres" | "postgresql" => Ok(Box::new(
            PostgresDriver::new(&cfg.url, cfg.dev_url.as_deref())?.with_history_schema(&cfg.history_schema),
        )),
        other => bail!("unsupported driver {other:?} (supported: postgres)"),
    }
}

/// A plan together with the schemas it goes between.
struct Computed {
    current: ecliptra_core::Database,
    desired: ecliptra_core::Database,
    plan: ecliptra_core::Plan,
    /// The plan builds indexes concurrently (`--concurrent-indexes`).
    concurrent: bool,
}

impl Computed {
    fn input<'a>(&'a self, dialect: &'a dyn ecliptra_core::Dialect) -> analysis::Input<'a> {
        analysis::Input {
            dialect,
            current: &self.current,
            desired: &self.desired,
            plan: &self.plan,
            concurrent_indexes: self
                .plan
                .concurrent_steps()
                .filter_map(|s| match &s.change {
                    ecliptra_core::Change::CreateIndex { table, index } => Some(
                        ecliptra_core::model::QualifiedName::new(table.schema.clone(), index.name.clone()),
                    ),
                    _ => None,
                })
                .collect(),
        }
    }

    /// Analyzes with the configured mode (`--analysis`, else `analysis.mode`).
    fn analyze(
        &self,
        dialect: &dyn ecliptra_core::Dialect,
        cfg: &Config,
        args: &analysis::AnalysisArgs,
        allow_destructive: bool,
    ) -> Option<analysis::Outcome> {
        analysis::run(cfg, args, cfg.analysis_mode, allow_destructive, self.input(dialect))
    }
}

/// `concurrent_indexes` is the command-line flag; `apply.concurrent_indexes` turns it on too.
async fn compute_plan(driver: &dyn Driver, cfg: &Config, concurrent_indexes: bool) -> Result<Computed> {
    let desired = driver.load_desired(&read_sources(cfg)?, &cfg.schemas).await?;
    for obj in &desired.unmanaged {
        eprintln!("{} {obj} is not managed by ecliptra yet and will be ignored", output::warn_label());
    }
    let (current, mut plan) = driver.plan_with_current(&desired, &cfg.schemas).await?;
    let concurrent = concurrent_indexes || cfg.apply_concurrent_indexes;
    if concurrent {
        plan = ecliptra_core::use_concurrent_indexes(plan, &current, driver.dialect());
    }
    Ok(Computed { current, desired, plan, concurrent })
}

/// Reads the desired-schema SQL files.
pub(crate) fn read_sources(cfg: &Config) -> Result<Vec<SqlSource>> {
    let mut sources = Vec::new();
    for path in config::collect_sql_files(&cfg.paths)? {
        let sql = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        sources.push(SqlSource::new(path.display().to_string(), sql));
    }
    Ok(sources)
}

pub(crate) fn confirm(n: usize) -> Result<bool> {
    ask(&format!("Apply {n} change(s)?"))
}

/// Asks a yes/no question on the terminal; refuses in non-interactive sessions.
pub(crate) fn ask(question: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!("refusing to continue without confirmation in a non-interactive session; pass --yes");
    }
    eprint!("{question} [y/N] ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes"))
}

const CONFIG_TEMPLATE: &str = r#"# ecliptra configuration. Docs: https://github.com/ecliptra-db/ecliptra-db-cli/tree/main/docs

[database]
# Target database. ${VAR} and ${VAR:-default} are expanded from the environment.
url = "${DATABASE_URL}"
# Server used to create short-lived databases for normalizing the desired schema.
# Defaults to the target server (the role then needs CREATEDB).
# dev_url = "postgres://postgres:postgres@localhost:5432/postgres"
schemas = ["public"]

[schema]
# Files, directories (walked recursively) or globs. Files are loaded in lexical order.
paths = ["schema"]

[apply]
allow_destructive = false
lock_timeout = "10s"
# Build indexes on existing tables with CREATE INDEX CONCURRENTLY after the transaction
# commits, so they don't block writes (like --concurrent-indexes).
# concurrent_indexes = true
# concurrent_lock_timeout = "1h"   # unset or "0": wait as long as it takes

# Checks every plan for destructive, locking and unoptimized changes. See docs/analysis.md.
[analysis]
mode = "warn"      # off | warn | fail
fail_on = "high"   # in fail mode: low | medium | high | critical

# Only used by `ecliptra migrate …` (versioned workflow).
[migrations]
dir = "migrations"
version_format = "sequence"   # or "timestamp" (YYYYMMDDHHMMSS)
# `migrate new` puts index builds on existing tables into a separate migration that builds
# them with CREATE INDEX CONCURRENTLY, so they don't block writes (like --concurrent-indexes).
# concurrent_indexes = true
# How long `-- ecliptra:txmode none` migrations (CREATE INDEX CONCURRENTLY) may wait for
# locks. Unset or "0": as long as it takes; such builds don't block reads or writes.
# concurrent_lock_timeout = "1h"
"#;

const SCHEMA_TEMPLATE: &str = r#"-- Desired state of the database. Edit, then run `ecliptra plan`.
CREATE TABLE users (
    id         bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    email      text NOT NULL UNIQUE,
    created_at timestamptz NOT NULL DEFAULT now()
);
"#;

fn init(force: bool) -> Result<ExitCode> {
    let files = [
        (PathBuf::from(config::DEFAULT_CONFIG), CONFIG_TEMPLATE),
        (PathBuf::from("schema/001_init.sql"), SCHEMA_TEMPLATE),
    ];
    for (path, content) in files {
        if path.exists() && !force {
            eprintln!(
                "{} {} exists, skipping (use --force to overwrite)",
                output::warn_label(),
                path.display()
            );
            continue;
        }
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, content)?;
        eprintln!("created {}", path.display());
    }
    Ok(ExitCode::SUCCESS)
}
