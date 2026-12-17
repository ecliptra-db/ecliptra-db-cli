//! Human and machine readable rendering of plans.

use crate::PlanFormat;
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

pub fn print_plan(plan: &Plan, format: PlanFormat) {
    match format {
        PlanFormat::Json => {
            let value = serde_json::json!({
                "fingerprint": plan.fingerprint(),
                "changes": plan.steps.len(),
                "destructive": plan.destructive_steps().count(),
                "steps": plan.steps,
            });
            println!("{}", serde_json::to_string_pretty(&value).expect("plan is serializable"));
        }
        PlanFormat::Sql => {
            if !plan.is_empty() {
                println!("-- ecliptra plan {}", plan.fingerprint());
                print!("{}", plan.to_sql());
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
            for step in &plan.steps {
                let (sym, code) = match step.change.action() {
                    Action::Create => ("+", "32"),
                    Action::Alter => ("~", "33"),
                    Action::Drop => ("-", "31"),
                };
                let tag = if step.destructive { out("1;31", "  [destructive]") } else { String::new() };
                println!("  {} {}{tag}", out(code, sym), step.description);
                for stmt in &step.statements {
                    for line in format!("{stmt};").lines() {
                        println!("      {}", out("2", line));
                    }
                }
            }
            println!();
        }
    }
}
