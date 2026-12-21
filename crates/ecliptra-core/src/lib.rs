//! Database-agnostic core of ecliptra.
//!
//! The flow is always the same, regardless of the database engine:
//!
//! 1. A [`Driver`] *introspects* the live database into a [`model::Database`].
//! 2. The same driver *normalizes* the desired SQL (by loading it into a throwaway
//!    database and introspecting it), producing a second [`model::Database`].
//! 3. [`diff::diff`] compares the two models and yields an ordered list of
//!    [`diff::Change`]s.
//! 4. The driver's [`Dialect`] renders every change into SQL, producing a [`Plan`].
//! 5. The driver applies the plan (atomically where the engine allows it).
//!
//! Adding a new engine means implementing [`Driver`] + [`Dialect`]; the model, the
//! diff and the plan are shared.

pub mod analyze;
pub mod diff;
pub mod driver;
pub mod error;
pub mod migrate;
pub mod model;
pub mod plan;

pub use analyze::{
    analyze, AnalysisConfig, AnalysisContext, ChangeTraits, Finding, IndexShape, Report, Severity,
};
pub use diff::{diff, Change};
pub use driver::{
    ApplyOptions, ApplyReport, Dialect, Driver, MigrateOptions, MigrateReport, ResolveReport, SqlSource,
    Statement, StatementKind,
};
pub use error::{Error, Result};
pub use migrate::{MigrationDir, MigrationFile, MigrationPlan, MigrationProgress, TxMode};
pub use model::Database;
pub use plan::{build_plan, concurrent_index_steps, use_concurrent_indexes, Plan, Step};
