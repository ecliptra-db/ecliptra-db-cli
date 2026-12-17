//! Traits every database engine implements.

use crate::diff::Change;
use crate::error::Result;
use crate::model::Database;
use crate::plan::Plan;
use async_trait::async_trait;
use serde::Serialize;
use std::time::Duration;

/// Renders engine-agnostic changes into engine-specific SQL.
pub trait Dialect: Send + Sync {
    /// SQL statements (without trailing `;`) implementing `change`.
    fn render(&self, change: &Change) -> Vec<String>;

    /// Renders a whole database as a re-appliable SQL script.
    fn render_database(&self, db: &Database) -> String;
}

/// A named piece of desired-state SQL (usually one file).
#[derive(Debug, Clone)]
pub struct SqlSource {
    pub name: String,
    pub sql: String,
}

#[derive(Debug, Clone)]
pub struct ApplyOptions {
    pub allow_destructive: bool,
    /// Maximum time to wait for table locks (and the global ecliptra lock).
    pub lock_timeout: Duration,
    /// Free-form identifier stored in the history table (e.g. "cli", "operator/shard-7").
    pub applied_by: String,
}

impl Default for ApplyOptions {
    fn default() -> Self {
        Self {
            allow_destructive: false,
            lock_timeout: Duration::from_secs(10),
            applied_by: "ecliptra".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ApplyReport {
    pub fingerprint: String,
    pub statements: usize,
    pub duration_ms: u128,
}

/// A database engine backend.
///
/// Implementations are expected to be cheap to construct and to open connections lazily,
/// so that a fleet manager (e.g. a Kubernetes operator) can create one per target.
#[async_trait]
pub trait Driver: Send + Sync {
    /// Engine name, e.g. `postgres`.
    fn name(&self) -> &'static str;

    fn dialect(&self) -> &dyn Dialect;

    /// Reads the current state of the managed `schemas`.
    async fn inspect(&self, schemas: &[String]) -> Result<Database>;

    /// Loads `sources` into a throwaway database and reads back the normalized
    /// desired state of the managed `schemas`.
    async fn load_desired(&self, sources: &[SqlSource], schemas: &[String]) -> Result<Database>;

    /// Applies the changes needed to reach `desired`.
    ///
    /// The driver must serialize concurrent appliers, re-compute the plan under that
    /// lock and refuse to proceed unless its fingerprint equals `expected_fingerprint`
    /// (when given), so that what was reviewed is exactly what runs.
    async fn apply(
        &self,
        desired: &Database,
        schemas: &[String],
        expected_fingerprint: Option<&str>,
        opts: &ApplyOptions,
    ) -> Result<ApplyReport>;

    /// Convenience: plan from the live database to `desired`.
    async fn plan(&self, desired: &Database, schemas: &[String]) -> Result<Plan> {
        let current = self.inspect(schemas).await?;
        crate::plan::build_plan(self.dialect(), &current, desired)
    }
}
