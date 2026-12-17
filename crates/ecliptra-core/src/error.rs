use thiserror::Error;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, Error)]
pub enum Error {
    /// The desired schema requires a change this tool cannot express safely.
    #[error("unsupported schema change(s):\n  - {}", .0.join("\n  - "))]
    Unsupported(Vec<String>),

    /// The plan contains destructive steps and they were not explicitly allowed.
    #[error(
        "plan contains destructive change(s); re-run with --allow-destructive to apply them:\n  - {}",
        .0.join("\n  - ")
    )]
    DestructiveNotAllowed(Vec<String>),

    /// The live database changed between planning and applying.
    #[error("the database changed since the plan was computed (expected plan {expected}, got {actual}); re-run plan")]
    PlanChanged { expected: String, actual: String },

    /// The desired schema could not be loaded into the dev database.
    #[error("failed to load desired schema from {source_name}: {message}")]
    DesiredSchema { source_name: String, message: String },

    /// Any error raised by the underlying database driver.
    #[error("{0}")]
    Driver(String),
}
