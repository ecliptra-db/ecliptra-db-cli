//! Traits every database engine implements.

use crate::analyze::{ChangeTraits, IndexShape};
use crate::diff::Change;
use crate::error::Result;
use crate::migrate::{AppliedMigration, MigrationDir};
use crate::model::{Constraint, Database, Index};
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

    /// Engine-specific facts about `change` for the plan analysis: whether a type change
    /// rewrites the table or can lose or reject data, whether a default is volatile.
    fn assess(&self, change: &Change) -> ChangeTraits {
        ChangeTraits::conservative(change)
    }

    /// Reads an index definition. `None` when it can't be read; the index is then left out
    /// of the index rules.
    fn index_shape(&self, _index: &Index) -> Option<IndexShape> {
        None
    }

    /// Key columns of a primary key, unique or foreign key constraint.
    fn constraint_columns(&self, _constraint: &Constraint) -> Option<Vec<String>> {
        None
    }

    /// Carries the renames in hand-written migration SQL over to `db`, the schema before
    /// the migration, so that analyzing the migration sees renames rather than drop + create.
    /// The default recognizes none.
    fn apply_renames(&self, _migration_sql: &str, _db: &mut Database) {}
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

#[derive(Debug, Clone)]
pub struct MigrateOptions {
    /// Managed schemas, used to verify baselines before rebasing onto them.
    pub schemas: Vec<String>,
    /// Stop at this version (default: latest).
    pub target: Option<u64>,
    /// Refuse to run unless the plan computed under the lock has this fingerprint.
    pub expected_fingerprint: Option<String>,
    /// Compare the live schema with a baseline before recording it without executing it.
    pub verify_baselines: bool,
    pub lock_timeout: Duration,
    pub applied_by: String,
}

impl Default for MigrateOptions {
    fn default() -> Self {
        Self {
            schemas: vec!["public".into()],
            target: None,
            expected_fingerprint: None,
            verify_baselines: true,
            lock_timeout: Duration::from_secs(10),
            applied_by: "ecliptra".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MigrateReport {
    pub fingerprint: String,
    pub executed: usize,
    pub rebased: usize,
    pub version: u64,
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

    /// Non-superseded rows of the migration history (empty if it does not exist yet).
    async fn migration_history(&self) -> Result<Vec<AppliedMigration>>;

    /// Applies pending versioned migrations (see [`crate::migrate`]).
    ///
    /// Must hold a lock for the whole run, re-plan under it, run every migration in its
    /// own transaction together with its history row, and verify baselines (when asked)
    /// before rebasing onto them.
    async fn migrate(&self, dir: &MigrationDir, opts: &MigrateOptions) -> Result<MigrateReport>;

    /// Convenience: plan from the live database to `desired`.
    async fn plan(&self, desired: &Database, schemas: &[String]) -> Result<Plan> {
        Ok(self.plan_with_current(desired, schemas).await?.1)
    }

    /// Like [`Driver::plan`], but also returns the live schema the plan starts from,
    /// which [`crate::analyze::analyze`] needs.
    async fn plan_with_current(&self, desired: &Database, schemas: &[String]) -> Result<(Database, Plan)> {
        let current = self.inspect(schemas).await?;
        let plan = crate::plan::build_plan(self.dialect(), &current, desired)?;
        Ok((current, plan))
    }
}
