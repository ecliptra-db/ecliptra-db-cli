//! Human and machine readable rendering of plans.

use crate::analysis::Outcome;
use crate::config::{AnalysisMode, AnalysisSettings};
use crate::{PlanFormat, ReportFormat};
use ecliptra_core::analyze::{self, Finding, RuleSetting, Severity};
use ecliptra_core::diff::Action;
use ecliptra_core::Plan;
use std::io::IsTerminal;

fn color(code: &str, text: &str, stream_is_tty: bool) -> String {
    if stream_is_tty && std::env::var_os("NO_COLOR").is_none() {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

fn out(code: &str, text: &str) -> String {
    color(code, text, std::io::stdout().is_terminal())
}

fn err(code: &str, text: &str) -> String {
    color(code, text, std::io::stderr().is_terminal())
}

pub fn error_label() -> String {
    err("1;31", "error:")
}

pub fn warn_label() -> String {
    err("1;33", "warning:")
}

pub fn tip_label() -> String {
    err("1;36", "tip:")
}

pub fn ok_label() -> String {
    err("1;32", "ok:")
}

fn severity_color(s: Severity) -> &'static str {
    match s {
        Severity::Critical => "1;31",
        Severity::High => "31",
        Severity::Medium => "33",
        Severity::Low => "2",
    }
}

/// `analysis` is `None` when the analysis is off.
pub fn print_plan(plan: &Plan, format: PlanFormat, analysis: Option<&Outcome>) {
    match format {
        PlanFormat::Json => {
            let value = serde_json::json!({
                "fingerprint": plan.fingerprint(),
                "changes": plan.steps.len(),
                "destructive": plan.destructive_steps().count(),
                "steps": plan.steps,
                "analysis": analysis.map(Outcome::to_json),
            });
            println!("{}", serde_json::to_string_pretty(&value).expect("plan is serializable"));
        }
        PlanFormat::Sql => {
            if !plan.is_empty() {
                println!("-- ecliptra plan {}", plan.fingerprint());
                print!("{}", plan.to_sql());
            }
            // stderr, so that stdout stays an executable script.
            if let Some(a) = analysis.filter(|a| !a.report.is_empty()) {
                for line in findings_as_comments(a, "Analysis") {
                    eprintln!("{line}");
                }
            }
        }
        PlanFormat::Text => {
            if plan.is_empty() {
                println!("No changes. The database matches the desired schema.");
                return;
            }
            let destructive = plan.destructive_steps().count();
            println!(
                "Plan {}: {} change(s){}\n",
                plan.fingerprint(),
                plan.steps.len(),
                if destructive > 0 {
                    out("1;31", &format!(", {destructive} destructive"))
                } else {
                    String::new()
                }
            );
            for (i, step) in plan.steps.iter().enumerate() {
                if step.concurrent && (i == 0 || !plan.steps[i - 1].concurrent) {
                    println!(
                        "\n  {}",
                        out(
                            "1",
                            "after the transaction commits, without a transaction (does not block writes):"
                        )
                    );
                }
                let (sym, code) = match step.change.action() {
                    Action::Create => ("+", "32"),
                    Action::Alter => ("~", "33"),
                    Action::Drop => ("-", "31"),
                };
                let mut tag = if step.destructive { out("1;31", "  [destructive]") } else { String::new() };
                for f in analysis.iter().flat_map(|a| a.report.for_step(i)) {
                    let label = format!("[{} {}]", f.severity, f.rule);
                    tag.push_str(&format!("  {}", out(severity_color(f.severity), &label)));
                }
                println!("  {} {}{tag}", out(code, sym), step.description);
                for stmt in &step.statements {
                    for line in format!("{stmt};").lines() {
                        println!("      {}", out("2", line));
                    }
                }
            }
            println!();
            if let Some(a) = analysis {
                print_findings(a);
            }
        }
    }
}

fn analysis_header_titled(a: &Outcome, title: &str) -> String {
    let mode = match a.mode {
        AnalysisMode::Fail => format!("mode: fail, fail-on: {}", a.fail_on),
        m => format!("mode: {}", m.as_str()),
    };
    if a.report.is_empty() {
        return format!("{title}: no issues found  ({mode})");
    }
    let counts: Vec<String> = Severity::ALL
        .iter()
        .map(|s| (s, a.report.count(*s)))
        .filter(|(_, n)| *n > 0)
        .map(|(s, n)| format!("{n} {s}"))
        .collect();
    format!("{title}: {} issue(s): {}  ({mode})", a.report.findings.len(), counts.join(", "))
}

fn print_findings(a: &Outcome) {
    print_findings_titled(a, "Analysis", true);
}

/// Prints a findings block. `show_steps` adds the plan step of each finding.
pub fn print_findings_titled(a: &Outcome, title: &str, show_steps: bool) {
    println!("{}", analysis_header_titled(a, title));
    if a.report.is_empty() {
        println!();
        return;
    }
    println!();
    for f in &a.report.findings {
        print_finding(f, show_steps);
    }
    println!();
}

/// The findings of one analysis as `--` comment lines (for SQL output and migration files).
pub fn findings_as_comments(a: &Outcome, title: &str) -> Vec<String> {
    let mut lines = vec![format!("-- {}", analysis_header_titled(a, title))];
    lines.extend(a.report.findings.iter().map(finding_comment));
    lines
}

/// `-- [high L003] set-not-null-scan public.t.c: message`
pub fn finding_comment(f: &Finding) -> String {
    let allowed = if f.allowed { " (allowed)" } else { "" };
    format!("-- [{} {}] {} {}{allowed}: {}", f.severity, f.rule, f.name, f.object, f.message)
}

fn print_finding(f: &Finding, show_steps: bool) {
    let label = format!("{:<8}", f.severity.as_str().to_uppercase());
    let step = f.step.filter(|_| show_steps).map(|s| format!("  (step {})", s + 1)).unwrap_or_default();
    let allowed = if f.allowed { "  (allowed)" } else { "" };
    println!(
        "  {}  {} {}  {}{step}{allowed}",
        out(severity_color(f.severity), &label),
        f.rule,
        f.name,
        f.object
    );
    println!("            {}", f.message);
    if let Some(hint) = &f.hint {
        println!("            {}", out("2", &format!("hint: {hint}")));
    }
}

/// Explains why an analysis failed (to stderr).
pub fn print_analysis_failure(a: &Outcome) {
    print_analysis_failure_count(a.blocking(), a.fail_on);
}

pub fn print_analysis_failure_count(blocking: usize, fail_on: Severity) {
    eprintln!(
        "{} analysis failed: {blocking} issue(s) at or above '{fail_on}'; fix them, adjust [analysis] rules or ignores, or re-run with --analysis warn (see docs/analysis.md)",
        error_label(),
    );
}

/// `ecliptra analyze`: the findings without the plan's SQL.
pub fn print_analysis(plan: &Plan, analysis: Option<&Outcome>, format: ReportFormat) {
    match format {
        ReportFormat::Json => {
            let value = serde_json::json!({
                "fingerprint": plan.fingerprint(),
                "changes": plan.steps.len(),
                "analysis": analysis.map(Outcome::to_json),
            });
            println!("{}", serde_json::to_string_pretty(&value).expect("analysis is serializable"));
        }
        ReportFormat::Text => {
            if plan.is_empty() {
                println!("No changes. The database matches the desired schema.");
                return;
            }
            println!("Plan {}: {} change(s)\n", plan.fingerprint(), plan.steps.len());
            match analysis {
                Some(a) => print_findings(a),
                None => println!("Analysis is off."),
            }
        }
    }
}

/// `ecliptra rules`.
pub fn print_rules(settings: &AnalysisSettings, format: ReportFormat) {
    let effective = |id: &str, default: Severity| -> Option<Severity> {
        match settings.rules.rules.iter().find(|(k, _)| k.eq_ignore_ascii_case(id)).map(|(_, v)| *v) {
            Some(RuleSetting::Off) => None,
            Some(RuleSetting::Severity(s)) => Some(s),
            None => Some(default),
        }
    };
    match format {
        ReportFormat::Json => {
            let rules: Vec<serde_json::Value> = analyze::RULES
                .iter()
                .map(|r| {
                    serde_json::json!({
                        "id": r.id,
                        "name": r.name,
                        "category": r.category,
                        "default_severity": r.default_severity,
                        "severity": effective(r.id, r.default_severity),
                        "enabled": effective(r.id, r.default_severity).is_some(),
                        "covered_by_allow_destructive": r.covered_by_allow_destructive,
                        "summary": r.summary,
                    })
                })
                .collect();
            let value = serde_json::json!({
                "mode": settings.mode.as_str(),
                "fail_on": settings.fail_on,
                "rules": rules,
            });
            println!("{}", serde_json::to_string_pretty(&value).expect("rules are serializable"));
        }
        ReportFormat::Text => {
            let mode = match settings.mode {
                AnalysisMode::Fail => format!("fail, fail-on: {}", settings.fail_on),
                m => m.as_str().to_string(),
            };
            println!("Analysis mode: {mode}. Details: docs/analysis.md\n");
            println!(
                "{:<5} {:<26} {:<14} {:<9} {:<9} SUMMARY",
                "ID", "NAME", "CATEGORY", "DEFAULT", "SEVERITY"
            );
            for r in analyze::RULES {
                let sev = effective(r.id, r.default_severity);
                let sev_text = format!("{:<9}", sev.map_or("off", Severity::as_str));
                let sev_text = match sev {
                    Some(s) if s != r.default_severity => out(severity_color(s), &sev_text),
                    None => out("2", &sev_text),
                    _ => sev_text,
                };
                println!(
                    "{:<5} {:<26} {:<14} {:<9} {} {}",
                    r.id,
                    r.name,
                    r.category.as_str(),
                    r.default_severity.as_str(),
                    sev_text,
                    r.summary
                );
            }
        }
    }
}
