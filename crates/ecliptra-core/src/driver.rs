//! Traits every database engine implements.

use crate::analyze::{ChangeTraits, IndexShape};
use crate::diff::Change;
use crate::error::Error;
use crate::error::Result;
use crate::migrate::{AppliedMigration, MigrationDir, MigrationFile, MigrationProgress, TxMode};
use crate::model::{Constraint, Database, Index, QualifiedName};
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

    /// The statements implementing `change` without blocking writes and outside a
    /// transaction (`CREATE INDEX CONCURRENTLY` in Postgres), when the engine has such a form.
    fn render_concurrent(&self, _change: &Change) -> Option<Vec<String>> {
        None
    }

    /// Splits hand-written SQL into statements and says what each one is, as far as running
    /// it outside a transaction is concerned (see [`crate::migrate::validate`]). The default
    /// treats the whole text as one ordinary statement.
    fn split_statements(&self, sql: &str) -> Vec<Statement> {
        vec![Statement { sql: sql.to_string(), kind: StatementKind::Other { transactional: true } }]
    }
}

/// One statement of hand-written SQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    /// The statement text, without the trailing `;`.
    pub sql: String,
    pub kind: StatementKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatementKind {
    /// `CREATE [UNIQUE] INDEX CONCURRENTLY <name> ON <schema>.<table> …`. The index lives in
    /// the table's schema.
    CreateIndexConcurrently { index: String, table: QualifiedName },
    /// `DROP INDEX CONCURRENTLY [IF EXISTS] <schema>.<name>`.
    DropIndexConcurrently { index: QualifiedName },
    /// A session setting that a `txmode none` migration may change for its index builds.
    SessionSetting { name: String },
    /// A concurrent index statement in a form that can't be resumed and verified safely,
    /// such as an unnamed index or an unqualified table.
    Unsupported { reason: String },
    /// Anything else. `transactional` is false for statements that can't run in a
    /// transaction block.
    Other { transactional: bool },
}

impl StatementKind {
    /// The index statement's target as `schema.index`, if it is one.
    pub fn index(&self) -> Option<QualifiedName> {
        match self {
            StatementKind::CreateIndexConcurrently { index, table } => {
                Some(QualifiedName::new(table.schema.clone(), index.clone()))
            }
            StatementKind::DropIndexConcurrently { index } => Some(index.clone()),
            _ => None,
        }
    }
}

/// A named piece of desired-state SQL (usually one file).
#[derive(Debug, Clone)]
pub struct SqlSource {
    pub name: String,
    pub sql: String,
    /// [`TxMode::None`] runs the statements one by one, which `CONCURRENTLY` needs.
    pub tx_mode: TxMode,
}

impl SqlSource {
    pub fn new(name: impl Into<String>, sql: impl Into<String>) -> Self {
        Self { name: name.into(), sql: sql.into(), tx_mode: TxMode::File }
    }
}

impl From<&MigrationFile> for SqlSource {
    fn from(f: &MigrationFile) -> Self {
        Self { name: f.file_name.clone(), sql: f.sql.clone(), tx_mode: f.tx_mode }
    }
}

#[derive(Debug, Clone)]
pub struct ApplyOptions {
    pub allow_destructive: bool,
    /// Maximum time to wait for table locks (and the global ecliptra lock).
    pub lock_timeout: Duration,
    /// Free-form identifier stored in the history table (e.g. "cli", "operator/shard-7").
    pub applied_by: String,
    /// Build indexes on existing tables concurrently, after the transaction has committed
    /// (see [`crate::plan::use_concurrent_indexes`]). The reviewed plan must have been
    /// prepared the same way, or its fingerprint won't match.
    pub concurrent_indexes: bool,
    /// How long a concurrent step may wait for locks; `None` waits as long as it takes.
    pub concurrent_lock_timeout: Option<Duration>,
}

impl Default for ApplyOptions {
    fn default() -> Self {
        Self {
            allow_destructive: false,
            lock_timeout: Duration::from_secs(10),
            applied_by: "ecliptra".into(),
            concurrent_indexes: false,
            concurrent_lock_timeout: None,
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
    /// How long a statement of a `txmode none` migration may wait for locks. `None` waits as
    /// long as it takes: a concurrent build waits for older transactions but doesn't block
    /// reads or writes meanwhile.
    pub concurrent_lock_timeout: Option<Duration>,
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
            concurrent_lock_timeout: None,
            applied_by: "ecliptra".into(),
        }
    }
}

/// What `migrate resolve --rolled-back` did.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ResolveReport {
    /// Indexes built by the migration and dropped again.
    pub dropped: Vec<String>,
    /// Indexes that may have been built by the interrupted statement but weren't dropped,
    /// because they are valid and nothing proves the migration built them.
    pub left_in_place: Vec<String>,
    /// Indexes the migration dropped. They aren't restored.
    pub not_restored: Vec<String>,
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
    /// With [`ApplyOptions::concurrent_indexes`], the transactional steps commit first and the
    /// concurrent steps run afterwards, still under the lock. If a concurrent step fails, the
    /// transactional part stays applied; a new plan then contains only what is left.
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

    /// Partly applied `txmode none` migrations (empty if there are none, or if the driver
    /// doesn't support them).
    async fn migration_progress(&self) -> Result<Vec<MigrationProgress>> {
        Ok(Vec::new())
    }

    /// Abandons the partly applied migration `version`: drops the indexes it built and
    /// forgets its progress, so that a corrected file can run from the start.
    async fn resolve_rolled_back(&self, version: u64, _opts: &MigrateOptions) -> Result<ResolveReport> {
        Err(Error::Migration(format!(
            "{} has no partly applied migrations to resolve (version {version})",
            self.name()
        )))
    }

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
