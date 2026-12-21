//! PostgreSQL driver for ecliptra.
//!
//! * **inspect** – catalog introspection inside a read-only, repeatable-read transaction.
//! * **load_desired** – desired SQL is executed in a temporary database (`CREATE DATABASE …
//!   TEMPLATE template0`) on the dev server, introspected and dropped again.
//! * **apply** – a single transaction guarded by a transaction-level advisory lock; the plan
//!   is re-computed under the lock and must match the reviewed fingerprint.

mod apply;
mod assess;
mod connect;
mod dialect;
mod introspect;
mod migrations;
mod renames;
mod sqlscan;

pub use connect::ConnInfo;
pub use dialect::{ident, PostgresDialect};

use async_trait::async_trait;
use connect::{driver_err, format_db_error};
use ecliptra_core::migrate::{AppliedMigration, MigrationProgress, TxMode};
use ecliptra_core::{
    build_plan, ApplyOptions, ApplyReport, Database, Dialect, Driver, Error, MigrateOptions, MigrateReport,
    MigrationDir, ResolveReport, Result, SqlSource,
};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Advisory lock key shared by every ecliptra process ("ecliptra" in ASCII).
pub const ADVISORY_LOCK_KEY: i64 = 0x6563_6c69_7074_7261;

/// How long the ecliptra lock is held.
#[derive(Clone, Copy)]
pub(crate) enum LockScope {
    Session,
    Transaction,
}

/// Takes the ecliptra advisory lock, waiting up to `timeout` (zero: no limit).
///
/// It polls with `pg_try_advisory_lock` and sleeps on the client side instead of blocking in
/// `pg_advisory_lock`: a statement blocked on the lock holds a snapshot, and a
/// `CREATE INDEX CONCURRENTLY` run by the lock holder waits for every older snapshot. The
/// two would deadlock, and Postgres would cancel the index build.
pub(crate) async fn acquire_lock(
    client: &impl tokio_postgres::GenericClient,
    scope: LockScope,
    timeout: std::time::Duration,
) -> Result<()> {
    let function = match scope {
        LockScope::Session => "pg_try_advisory_lock",
        LockScope::Transaction => "pg_try_advisory_xact_lock",
    };
    let started = Instant::now();
    let mut delay = std::time::Duration::from_millis(20);
    loop {
        let acquired: bool = client
            .query_one(&format!("SELECT {function}($1)"), &[&ADVISORY_LOCK_KEY])
            .await
            .map_err(|e| Error::Driver(format!("waiting for the ecliptra lock: {}", format_db_error(&e))))?
            .get(0);
        if acquired {
            return Ok(());
        }
        let waited = started.elapsed();
        if !timeout.is_zero() && waited >= timeout {
            return Err(Error::Driver(format!(
                "waiting for the ecliptra lock: another ecliptra run held it for more than {} ms (lock_timeout)",
                timeout.as_millis()
            )));
        }
        let remaining = if timeout.is_zero() { delay } else { timeout - waited };
        tokio::time::sleep(delay.min(remaining)).await;
        delay = (delay * 2).min(std::time::Duration::from_millis(500));
    }
}

/// Schema holding the `schema_history` table. Must not be one of the managed schemas.
pub const DEFAULT_HISTORY_SCHEMA: &str = "ecliptra";

pub struct PostgresDriver {
    target: ConnInfo,
    dev: ConnInfo,
    history_schema: String,
}

impl PostgresDriver {
    /// `url` is the target database. `dev_url` points at a server where temporary
    /// databases may be created (defaults to the target server; requires `CREATEDB`).
    pub fn new(url: &str, dev_url: Option<&str>) -> Result<Self> {
        let target = ConnInfo::parse(url)?;
        let dev = match dev_url {
            Some(u) => ConnInfo::parse(u)?,
            None => target.clone(),
        };
        Ok(Self { target, dev, history_schema: DEFAULT_HISTORY_SCHEMA.into() })
    }

    pub fn with_history_schema(mut self, schema: impl Into<String>) -> Self {
        self.history_schema = schema.into();
        self
    }

    pub fn history_schema(&self) -> &str {
        &self.history_schema
    }

    async fn load_into_temp_db(
        &self,
        dbname: &str,
        sources: &[SqlSource],
        schemas: &[String],
    ) -> Result<Database> {
        let mut client = self.dev.with_dbname(dbname).connect().await?;
        for src in sources {
            let err = |e: tokio_postgres::Error| Error::DesiredSchema {
                source_name: src.name.clone(),
                message: format_db_error(&e),
            };
            match src.tx_mode {
                TxMode::File => client.batch_execute(&src.sql).await.map_err(err)?,
                // One statement at a time: CONCURRENTLY can't run in the implicit transaction of
                // a multi-statement batch.
                TxMode::None => {
                    for stmt in PostgresDialect.split_statements(&src.sql) {
                        client.batch_execute(&stmt.sql).await.map_err(err)?;
                    }
                }
            }
        }
        let tx = client.transaction().await.map_err(driver_err)?;
        let db = introspect::introspect(&tx, schemas).await?;
        tx.commit().await.map_err(driver_err)?;
        Ok(db)
    }
}

#[async_trait]
impl Driver for PostgresDriver {
    fn name(&self) -> &'static str {
        "postgres"
    }

    fn dialect(&self) -> &dyn Dialect {
        &PostgresDialect
    }

    async fn inspect(&self, schemas: &[String]) -> Result<Database> {
        let mut client = self.target.connect().await?;
        let tx = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await
            .map_err(driver_err)?;
        let db = introspect::introspect(&tx, schemas).await?;
        tx.commit().await.map_err(driver_err)?;
        Ok(db)
    }

    async fn load_desired(&self, sources: &[SqlSource], schemas: &[String]) -> Result<Database> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let dbname = format!("ecliptra_dev_{}_{:x}", std::process::id(), nanos);
        let admin = self.dev.connect().await?;
        admin
            .batch_execute(&format!("CREATE DATABASE {} TEMPLATE template0", ident(&dbname)))
            .await
            .map_err(|e| {
                Error::Driver(format!(
                    "cannot create temporary dev database (the dev role needs CREATEDB, or set dev_url): {}",
                    format_db_error(&e)
                ))
            })?;
        tracing::debug!(%dbname, "created temporary dev database");

        let result = self.load_into_temp_db(&dbname, sources, schemas).await;

        if let Err(e) =
            admin.batch_execute(&format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", ident(&dbname))).await
        {
            tracing::warn!(%dbname, "failed to drop temporary dev database: {}", format_db_error(&e));
        }
        result
    }

    async fn apply(
        &self,
        desired: &Database,
        schemas: &[String],
        expected_fingerprint: Option<&str>,
        opts: &ApplyOptions,
    ) -> Result<ApplyReport> {
        if opts.concurrent_indexes {
            return self.apply_with_concurrent_steps(desired, schemas, expected_fingerprint, opts).await;
        }
        let started = Instant::now();
        let mut client = self.target.connect().await?;
        let tx = client.transaction().await.map_err(driver_err)?;

        tx.batch_execute(&format!("SET LOCAL lock_timeout = '{}ms'", opts.lock_timeout.as_millis()))
            .await
            .map_err(driver_err)?;
        acquire_lock(&tx, LockScope::Transaction, opts.lock_timeout).await?;

        let current = introspect::introspect(&tx, schemas).await?;
        let plan = build_plan(&PostgresDialect, &current, desired)?;
        let fingerprint = plan.fingerprint();
        if let Some(expected) = expected_fingerprint {
            if expected != fingerprint {
                return Err(Error::PlanChanged { expected: expected.into(), actual: fingerprint });
            }
        }
        plan.ensure_allowed(opts.allow_destructive)?;

        let statements: Vec<&str> = plan.statements().collect();
        for stmt in &statements {
            tracing::info!("executing: {stmt}");
            tx.batch_execute(stmt)
                .await
                .map_err(|e| Error::Driver(format!("{}\n  statement: {stmt}", format_db_error(&e))))?;
        }

        let duration_ms = started.elapsed().as_millis();
        if !plan.is_empty() {
            self.record_apply(&tx, &fingerprint, &statements, duration_ms, opts, "transaction").await?;
        }
        tx.commit().await.map_err(driver_err)?;

        Ok(ApplyReport { fingerprint, statements: statements.len(), duration_ms })
    }

    async fn migration_history(&self) -> Result<Vec<AppliedMigration>> {
        let client = self.target.connect().await?;
        self.read_history(&client).await
    }

    async fn migration_progress(&self) -> Result<Vec<MigrationProgress>> {
        let client = self.target.connect().await?;
        self.read_progress(&client).await
    }

    async fn resolve_rolled_back(&self, version: u64, opts: &MigrateOptions) -> Result<ResolveReport> {
        self.resolve(version, opts).await
    }

    async fn migrate(&self, dir: &MigrationDir, opts: &MigrateOptions) -> Result<MigrateReport> {
        self.run_migrations(dir, opts).await
    }
}
