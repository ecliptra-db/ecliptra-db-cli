//! Runs the plan analysis for a command and decides whether it fails.

use crate::config::{AnalysisMode, Config};
use ecliptra_core::analyze::{self, AnalysisContext, Report, Severity};
use ecliptra_core::model::QualifiedName;
use ecliptra_core::{Database, Dialect, Plan};
use std::collections::BTreeSet;

/// `--analysis` and `--fail-on`, shared by `plan`, `apply` and `check`.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct AnalysisArgs {
    /// Plan analysis: off, warn or fail [default: analysis.mode, else warn]
    #[arg(long = "analysis", value_enum, env = "ECLIPTRA_ANALYSIS", value_name = "MODE")]
    pub mode: Option<AnalysisMode>,
    /// In fail mode, the lowest severity that fails [default: analysis.fail_on, else high]
    #[arg(long, env = "ECLIPTRA_FAIL_ON", value_name = "SEVERITY", value_parser = parse_severity)]
    pub fail_on: Option<Severity>,
}

fn parse_severity(s: &str) -> Result<Severity, String> {
    s.parse()
}

/// The result of analyzing one plan.
#[derive(Debug)]
pub struct Outcome {
    pub mode: AnalysisMode,
    pub fail_on: Severity,
    pub report: Report,
}

impl Outcome {
    /// Findings that fail the analysis (none unless the mode is `fail`).
    pub fn blocking(&self) -> usize {
        if self.mode == AnalysisMode::Fail {
            self.report.blocking(self.fail_on).count()
        } else {
            0
        }
    }

    pub fn failed(&self) -> bool {
        self.blocking() > 0
    }

    pub fn to_json(&self) -> serde_json::Value {
        let counts: serde_json::Map<String, serde_json::Value> =
            Severity::ALL.iter().map(|s| (s.as_str().to_string(), self.report.count(*s).into())).collect();
        serde_json::json!({
            "mode": self.mode.as_str(),
            "fail_on": self.fail_on,
            "failed": self.failed(),
            "max_severity": self.report.max_severity(),
            "counts": counts,
            "findings": self.report.findings,
        })
    }
}

/// The inputs of one analysis.
pub struct Input<'a> {
    pub dialect: &'a dyn Dialect,
    pub current: &'a Database,
    pub desired: &'a Database,
    pub plan: &'a Plan,
    /// Indexes built or dropped with CONCURRENTLY (by a `txmode none` migration).
    pub concurrent_indexes: BTreeSet<QualifiedName>,
}

/// Analyzes `plan`, or returns `None` when the analysis is off. `default_mode` applies when
/// neither `--analysis` nor `ECLIPTRA_ANALYSIS` is given.
pub fn run(
    cfg: &Config,
    args: &AnalysisArgs,
    default_mode: AnalysisMode,
    allow_destructive: bool,
    input: Input,
) -> Option<Outcome> {
    let mode = args.mode.unwrap_or(default_mode);
    if mode == AnalysisMode::Off {
        return None;
    }
    let mut analysis_cfg = cfg.analysis.clone();
    analysis_cfg.allow_destructive = allow_destructive;
    let ctx = AnalysisContext {
        current: input.current,
        desired: input.desired,
        plan: input.plan,
        dialect: input.dialect,
        concurrent_indexes: input.concurrent_indexes,
    };
    let report = analyze::analyze(&ctx, &analysis_cfg);
    Some(Outcome { mode, fail_on: args.fail_on.unwrap_or(cfg.fail_on), report })
}
