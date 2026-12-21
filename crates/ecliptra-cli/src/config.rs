//! `ecliptra.toml` loading, environment interpolation and CLI overrides.

use anyhow::{bail, Context, Result};
use ecliptra_core::analyze::{AnalysisConfig, Ignore, RuleSetting, Severity};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DEFAULT_CONFIG: &str = "ecliptra.toml";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    #[serde(default)]
    pub database: DatabaseSection,
    #[serde(default)]
    pub schema: SchemaSection,
    #[serde(default)]
    pub apply: ApplySection,
    #[serde(default)]
    pub migrations: MigrationsSection,
    #[serde(default)]
    pub analysis: AnalysisSection,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnalysisSection {
    pub mode: Option<AnalysisMode>,
    pub fail_on: Option<String>,
    /// Rule ID -> "off" or a severity.
    #[serde(default)]
    pub rules: BTreeMap<String, String>,
    #[serde(default)]
    pub ignore: Vec<IgnoreEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IgnoreEntry {
    pub rule: String,
    pub object: String,
    pub reason: String,
}

/// What to do with the findings of the plan analysis.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum AnalysisMode {
    /// Don't analyze.
    Off,
    /// Print the findings.
    #[default]
    Warn,
    /// Print the findings and fail on those at or above the threshold.
    Fail,
}

impl AnalysisMode {
    pub fn as_str(self) -> &'static str {
        match self {
            AnalysisMode::Off => "off",
            AnalysisMode::Warn => "warn",
            AnalysisMode::Fail => "fail",
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MigrationsSection {
    pub dir: Option<String>,
    pub version_format: Option<VersionFormat>,
    pub concurrent_indexes: Option<bool>,
    pub concurrent_lock_timeout: Option<String>,
}

/// How `migrate new` numbers new files.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionFormat {
    /// 0001, 0002, ...
    #[default]
    Sequence,
    /// UTC timestamp, YYYYMMDDHHMMSS (fewer merge conflicts across branches).
    Timestamp,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseSection {
    /// Engine; inferred from the URL scheme when omitted.
    pub driver: Option<String>,
    pub url: Option<String>,
    pub dev_url: Option<String>,
    pub schemas: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchemaSection {
    pub paths: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplySection {
    pub allow_destructive: Option<bool>,
    pub lock_timeout: Option<String>,
    pub history_schema: Option<String>,
    pub concurrent_indexes: Option<bool>,
    pub concurrent_lock_timeout: Option<String>,
}

/// Values given on the command line / via environment variables. They win over the file.
#[derive(Debug, Default)]
pub struct Overrides {
    pub url: Option<String>,
    pub dev_url: Option<String>,
    pub schemas: Vec<String>,
    pub paths: Vec<String>,
}

/// Fully resolved configuration.
#[derive(Debug)]
pub struct Config {
    pub driver: String,
    pub url: String,
    pub dev_url: Option<String>,
    pub schemas: Vec<String>,
    pub paths: Vec<PathBuf>,
    pub allow_destructive: bool,
    pub lock_timeout: Duration,
    /// `apply` builds indexes on existing tables concurrently, after its transaction.
    pub apply_concurrent_indexes: bool,
    /// Lock wait limit for those builds; `None` waits as long as it takes.
    pub apply_concurrent_lock_timeout: Option<Duration>,
    pub history_schema: String,
    pub migrations_dir: PathBuf,
    pub version_format: VersionFormat,
    /// `migrate new` writes index builds on existing tables into a separate `txmode none`
    /// migration, with CONCURRENTLY.
    pub concurrent_indexes: bool,
    /// Lock wait limit for `txmode none` migrations; `None` waits as long as it takes.
    pub concurrent_lock_timeout: Option<Duration>,
    pub analysis_mode: AnalysisMode,
    pub fail_on: Severity,
    /// Rule overrides and ignores. `allow_destructive` is set per command.
    pub analysis: AnalysisConfig,
}

impl Config {
    /// Loads `path` (or `./ecliptra.toml` when it exists) and applies `overrides`.
    pub fn load(path: Option<&Path>, overrides: Overrides) -> Result<Self> {
        let (file, base_dir) = load_file(path)?;
        Self::resolve(file, &base_dir, overrides)
    }

    /// Only the `[analysis]` settings, for commands that need no database.
    pub fn load_analysis(path: Option<&Path>) -> Result<AnalysisSettings> {
        AnalysisSettings::resolve(&load_file(path)?.0.analysis)
    }

    fn resolve(file: FileConfig, base_dir: &Path, o: Overrides) -> Result<Self> {
        let url = match o.url.or(file.database.url) {
            Some(u) => interpolate(&u).context("database.url")?,
            None => bail!(
                "no database URL configured: set database.url in {DEFAULT_CONFIG}, pass --url or set ECLIPTRA_DATABASE_URL"
            ),
        };
        let dev_url = o
            .dev_url
            .or(file.database.dev_url)
            .map(|u| interpolate(&u).context("database.dev_url"))
            .transpose()?;

        let driver = match file.database.driver {
            Some(d) => d,
            None if url.starts_with("postgres://")
                || url.starts_with("postgresql://")
                || url.contains("host=") =>
            {
                "postgres".into()
            }
            None => bail!("cannot infer the database driver from the URL; set database.driver"),
        };

        let schemas = if !o.schemas.is_empty() {
            o.schemas
        } else {
            file.database.schemas.unwrap_or_else(|| vec!["public".into()])
        };

        // Paths from the file are relative to the file; paths from the CLI to the cwd.
        let paths = if !o.paths.is_empty() {
            o.paths.into_iter().map(PathBuf::from).collect()
        } else {
            file.schema
                .paths
                .unwrap_or_else(|| vec!["schema".into()])
                .into_iter()
                .map(|p| base_dir.join(p))
                .collect()
        };

        let history_schema = file.apply.history_schema.unwrap_or_else(|| "ecliptra".into());
        if schemas.contains(&history_schema) {
            bail!("apply.history_schema ({history_schema}) must not be one of the managed schemas");
        }

        let AnalysisSettings { mode: analysis_mode, fail_on, rules: analysis } =
            AnalysisSettings::resolve(&file.analysis)?;

        Ok(Self {
            driver,
            url,
            dev_url,
            schemas,
            paths,
            allow_destructive: file.apply.allow_destructive.unwrap_or(false),
            lock_timeout: parse_duration(file.apply.lock_timeout.as_deref().unwrap_or("10s"))
                .context("apply.lock_timeout")?,
            apply_concurrent_indexes: file.apply.concurrent_indexes.unwrap_or(false),
            apply_concurrent_lock_timeout: optional_timeout(
                file.apply.concurrent_lock_timeout.as_deref(),
                "apply.concurrent_lock_timeout",
            )?,
            history_schema,
            migrations_dir: base_dir.join(file.migrations.dir.unwrap_or_else(|| "migrations".into())),
            version_format: file.migrations.version_format.unwrap_or_default(),
            concurrent_indexes: file.migrations.concurrent_indexes.unwrap_or(false),
            concurrent_lock_timeout: optional_timeout(
                file.migrations.concurrent_lock_timeout.as_deref(),
                "migrations.concurrent_lock_timeout",
            )?,
            analysis_mode,
            fail_on,
            analysis,
        })
    }
}

/// Resolved `[analysis]` section.
pub struct AnalysisSettings {
    pub mode: AnalysisMode,
    pub fail_on: Severity,
    pub rules: AnalysisConfig,
}

impl AnalysisSettings {
    fn resolve(section: &AnalysisSection) -> Result<Self> {
        let fail_on = match &section.fail_on {
            Some(s) => s.parse().map_err(anyhow::Error::msg).context("analysis.fail_on")?,
            None => Severity::High,
        };
        Ok(Self { mode: section.mode.unwrap_or_default(), fail_on, rules: resolve_analysis(section)? })
    }
}

fn load_file(path: Option<&Path>) -> Result<(FileConfig, PathBuf)> {
    Ok(match path {
        Some(p) => (read_file(p)?, p.parent().map(Path::to_path_buf).unwrap_or_default()),
        None if Path::new(DEFAULT_CONFIG).exists() => (read_file(Path::new(DEFAULT_CONFIG))?, PathBuf::new()),
        None => (FileConfig::default(), PathBuf::new()),
    })
}

fn resolve_analysis(section: &AnalysisSection) -> Result<AnalysisConfig> {
    let mut rules = BTreeMap::new();
    for (id, setting) in &section.rules {
        let setting: RuleSetting =
            setting.parse().map_err(anyhow::Error::msg).with_context(|| format!("analysis.rules.{id}"))?;
        rules.insert(id.to_ascii_uppercase(), setting);
    }
    let mut ignore = Vec::new();
    for entry in &section.ignore {
        if entry.reason.trim().is_empty() {
            bail!("analysis.ignore: the entry for rule {} on {:?} needs a reason", entry.rule, entry.object);
        }
        ignore.push(Ignore {
            rule: entry.rule.to_ascii_uppercase(),
            object: entry.object.clone(),
            reason: entry.reason.clone(),
        });
    }
    let cfg = AnalysisConfig { rules, ignore, allow_destructive: false };
    cfg.validate()?;
    Ok(cfg)
}

fn read_file(path: &Path) -> Result<FileConfig> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Expands `${VAR}` and `${VAR:-default}`.
pub fn interpolate(s: &str) -> Result<String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            bail!("unterminated ${{ in {s:?}");
        };
        let expr = &after[..end];
        let (name, default) = match expr.split_once(":-") {
            Some((n, d)) => (n, Some(d)),
            None => (expr, None),
        };
        match (std::env::var(name), default) {
            (Ok(v), _) if !v.is_empty() => out.push_str(&v),
            (_, Some(d)) => out.push_str(d),
            _ => bail!("environment variable {name} is not set"),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// An optional lock wait limit: unset or zero means no limit.
fn optional_timeout(value: Option<&str>, key: &str) -> Result<Option<Duration>> {
    match value {
        None => Ok(None),
        Some(s) => Ok(Some(parse_duration(s).with_context(|| key.to_string())?).filter(|d| !d.is_zero())),
    }
}

/// Parses `250ms`, `10s`, `2m`, `1h`.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: u64 = num.parse().with_context(|| format!("invalid duration {s:?}"))?;
    Ok(match unit {
        "ms" => Duration::from_millis(n),
        "s" | "" => Duration::from_secs(n),
        "m" => Duration::from_secs(n * 60),
        "h" => Duration::from_secs(n * 3600),
        _ => bail!("invalid duration unit in {s:?} (use ms, s, m or h)"),
    })
}

/// Collects `.sql` files: directories are walked recursively, globs are expanded,
/// and every entry's files are sorted lexically.
pub fn collect_sql_files(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for p in paths {
        let mut found = Vec::new();
        let s = p.to_string_lossy();
        if s.contains(['*', '?', '[']) {
            for entry in glob::glob(&s).with_context(|| format!("invalid glob {s}"))? {
                found.push(entry?);
            }
        } else if p.is_dir() {
            walk(p, &mut found)?;
        } else if p.is_file() {
            found.push(p.clone());
        } else {
            bail!("schema path {} does not exist", p.display());
        }
        found.sort();
        out.extend(found);
    }
    if out.is_empty() {
        bail!("no .sql files found in schema paths {paths:?}");
    }
    Ok(out)
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            walk(&path, out)?;
        } else if path.extension().is_some_and(|e| e == "sql") {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolation() {
        std::env::set_var("ECLIPTRA_TEST_HOST", "db.internal");
        assert_eq!(
            interpolate("postgres://u@${ECLIPTRA_TEST_HOST}:${ECLIPTRA_TEST_PORT:-5432}/app").unwrap(),
            "postgres://u@db.internal:5432/app"
        );
        assert!(interpolate("${ECLIPTRA_TEST_MISSING}").is_err());
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("250ms").unwrap(), Duration::from_millis(250));
        assert_eq!(parse_duration("10s").unwrap(), Duration::from_secs(10));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3600));
        assert!(parse_duration("2d").is_err());
    }

    #[test]
    fn resolve_with_overrides() {
        let file: FileConfig = toml::from_str(
            r#"
            [database]
            url = "postgres://file/db"
            schemas = ["app"]
            [schema]
            paths = ["sql"]
            [apply]
            lock_timeout = "3s"
            concurrent_indexes = true
            concurrent_lock_timeout = "0"
            [migrations]
            dir = "db/migrations"
            version_format = "timestamp"
            concurrent_lock_timeout = "1h"
            concurrent_indexes = true
            "#,
        )
        .unwrap();
        let cfg = Config::resolve(
            file,
            Path::new("conf"),
            Overrides { url: Some("postgres://cli/db".into()), ..Default::default() },
        )
        .unwrap();
        assert_eq!(cfg.url, "postgres://cli/db");
        assert_eq!(cfg.driver, "postgres");
        assert_eq!(cfg.schemas, vec!["app"]);
        assert_eq!(cfg.paths, vec![PathBuf::from("conf/sql")]);
        assert_eq!(cfg.lock_timeout, Duration::from_secs(3));
        assert!(cfg.apply_concurrent_indexes);
        assert_eq!(cfg.apply_concurrent_lock_timeout, None);
        assert_eq!(cfg.migrations_dir, PathBuf::from("conf/db/migrations"));
        assert_eq!(cfg.version_format, VersionFormat::Timestamp);
        assert_eq!(cfg.concurrent_lock_timeout, Some(Duration::from_secs(3600)));
        assert!(cfg.concurrent_indexes);
    }

    fn analysis_config(toml_text: &str) -> Result<Config> {
        let file: FileConfig =
            toml::from_str(&format!("[database]\nurl = \"postgres://x/db\"\n{toml_text}"))?;
        Config::resolve(file, Path::new(""), Overrides::default())
    }

    #[test]
    fn analysis_defaults() {
        let cfg = analysis_config("").unwrap();
        assert_eq!(cfg.analysis_mode, AnalysisMode::Warn);
        assert_eq!(cfg.fail_on, Severity::High);
        assert!(cfg.analysis.rules.is_empty() && cfg.analysis.ignore.is_empty());
    }

    #[test]
    fn analysis_section() {
        let cfg = analysis_config(
            r#"
            [analysis]
            mode = "fail"
            fail_on = "medium"
            [analysis.rules]
            l002 = "low"
            P005 = "off"
            [[analysis.ignore]]
            rule = "D003"
            object = "public.users.legacy_*"
            reason = "retired"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.analysis_mode, AnalysisMode::Fail);
        assert_eq!(cfg.fail_on, Severity::Medium);
        assert_eq!(cfg.analysis.rules["L002"], RuleSetting::Severity(Severity::Low));
        assert_eq!(cfg.analysis.rules["P005"], RuleSetting::Off);
        assert_eq!(cfg.analysis.ignore[0].object, "public.users.legacy_*");
    }

    #[test]
    fn invalid_analysis_settings_are_rejected() {
        for bad in [
            "[analysis]\nmode = \"strict\"",
            "[analysis]\nfail_on = \"urgent\"",
            "[analysis.rules]\nX123 = \"off\"",
            "[analysis.rules]\nL002 = \"sometimes\"",
            "[[analysis.ignore]]\nrule = \"D003\"\nobject = \"*\"",
            "[[analysis.ignore]]\nrule = \"D003\"\nobject = \"*\"\nreason = \" \"",
            "[[analysis.ignore]]\nrule = \"Q1\"\nobject = \"*\"\nreason = \"x\"",
        ] {
            assert!(analysis_config(bad).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(toml::from_str::<FileConfig>("[database]\nurll = \"x\"").is_err());
    }
}
