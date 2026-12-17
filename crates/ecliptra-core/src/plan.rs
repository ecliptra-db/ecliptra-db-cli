//! A [`Plan`] is an ordered list of rendered [`Step`]s, ready for review or execution.

use crate::diff::{diff, Change};
use crate::driver::Dialect;
use crate::error::{Error, Result};
use crate::model::Database;
use serde::Serialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize)]
pub struct Step {
    pub description: String,
    pub destructive: bool,
    pub statements: Vec<String>,
    pub change: Change,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Plan {
    pub steps: Vec<Step>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    pub fn destructive_steps(&self) -> impl Iterator<Item = &Step> {
        self.steps.iter().filter(|s| s.destructive)
    }

    pub fn statements(&self) -> impl Iterator<Item = &str> {
        self.steps.iter().flat_map(|s| s.statements.iter().map(String::as_str))
    }

    /// The plan as a single SQL script.
    pub fn to_sql(&self) -> String {
        self.statements().map(|s| format!("{s};\n")).collect()
    }

    /// Stable hash of the SQL statements. Used to make sure the plan that was reviewed
    /// is exactly the plan that gets applied.
    pub fn fingerprint(&self) -> String {
        let mut h = Sha256::new();
        for s in self.statements() {
            h.update(s.as_bytes());
            h.update([0u8]);
        }
        hex::encode(h.finalize())[..16].to_string()
    }

    /// Fails if the plan has destructive steps and they were not allowed.
    pub fn ensure_allowed(&self, allow_destructive: bool) -> Result<()> {
        let destructive: Vec<String> = self.destructive_steps().map(|s| s.description.clone()).collect();
        if destructive.is_empty() || allow_destructive {
            Ok(())
        } else {
            Err(Error::DestructiveNotAllowed(destructive))
        }
    }
}

/// Diffs `current` against `desired` and renders every change with `dialect`.
pub fn build_plan(dialect: &dyn Dialect, current: &Database, desired: &Database) -> Result<Plan> {
    let steps = diff(current, desired)?
        .into_iter()
        .map(|change| Step {
            description: change.describe(),
            destructive: change.is_destructive(),
            statements: dialect.render(&change),
            change,
        })
        .collect();
    Ok(Plan { steps })
}
