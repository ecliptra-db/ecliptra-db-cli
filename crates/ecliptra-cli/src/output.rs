//! Human and machine readable rendering of plans.

use crate::analysis::Outcome;
use crate::config::AnalysisMode;
use crate::PlanFormat;
use ecliptra_core::analyze::{Finding, Severity};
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
                eprintln!("-- {}", analysis_header(a));
                for f in &a.report.findings {
                    eprintln!("-- [{} {}] {} {}: {}", f.severity, f.rule, f.name, f.object, f.message);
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

fn analysis_header(a: &Outcome) -> String {
    let mode = match a.mode {
        AnalysisMode::Fail => format!("mode: fail, fail-on: {}", a.fail_on),
        m => format!("mode: {}", m.as_str()),
    };
    if a.report.is_empty() {
        return format!("Analysis: no issues found  ({mode})");
    }
    let counts: Vec<String> = Severity::ALL
        .iter()
        .map(|s| (s, a.report.count(*s)))
        .filter(|(_, n)| *n > 0)
        .map(|(s, n)| format!("{n} {s}"))
        .collect();
    format!("Analysis: {} issue(s): {}  ({mode})", a.report.findings.len(), counts.join(", "))
}

fn print_findings(a: &Outcome) {
    println!("{}", analysis_header(a));
    if a.report.is_empty() {
        println!();
        return;
    }
    println!();
    for f in &a.report.findings {
        print_finding(f);
    }
    println!();
}

fn print_finding(f: &Finding) {
    let label = format!("{:<8}", f.severity.as_str().to_uppercase());
    let step = f.step.map(|s| format!("  (step {})", s + 1)).unwrap_or_default();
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
    eprintln!(
        "{} analysis failed: {} issue(s) at or above '{}'; fix them, adjust [analysis] rules or ignores, or re-run with --analysis warn (see docs/analysis.md)",
        error_label(),
        a.blocking(),
        a.fail_on
    );
}
