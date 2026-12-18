//! Versioned migrations for Postgres: history table, locking, execution and baseline rebase.

use crate::connect::{driver_err, format_db_error};
use crate::{ident, introspect, PostgresDialect, PostgresDriver, ADVISORY_LOCK_KEY};
use ecliptra_core::migrate::{plan_migrations, AppliedMigration, Execution, MigrationKind, MigrationStep};
use ecliptra_core::{
    build_plan, Driver, Error, MigrateOptions, MigrateReport, MigrationDir, MigrationFile, Result, SqlSource,
};
use std::time::Instant;
use tokio_postgres::Client;

const TABLE: &str = "migration_history";

impl PostgresDriver {
    fn history_table(&self) -> String {
        format!("{}.{}", ident(&self.history_schema), TABLE)
    }

    pub(crate) async fn read_history(&self, client: &Client) -> Result<Vec<AppliedMigration>> {
        let exists: bool = client
            .query_one("SELECT to_regclass($1) IS NOT NULL", &[&self.history_table()])
            .await
            .map_err(driver_err)?
            .get(0);
        if !exists {
            return Ok(Vec::new());
        }
        let rows = client
            .query(
                &format!(
                    "SELECT version, name, kind, checksum, execution FROM {} WHERE NOT superseded ORDER BY version, id",
                    self.history_table()
                ),
                &[],
            )
            .await
            .map_err(driver_err)?;
        rows.iter()
            .map(|r| {
                let kind: String = r.get(2);
                let execution: String = r.get(4);
                Ok(AppliedMigration {
                    version: r.get::<_, i64>(0) as u64,
                    name: r.get(1),
                    kind: MigrationKind::parse(&kind).ok_or_else(|| {
                        Error::Migration(format!("unknown migration kind {kind:?} in history"))
                    })?,
                    checksum: r.get(3),
                    execution: if execution == "rebased" { Execution::Rebased } else { Execution::Executed },
                })
            })
            .collect()
    }

    async fn ensure_history_table(&self, client: &Client) -> Result<()> {
        client
            .batch_execute(&format!(
                "CREATE SCHEMA IF NOT EXISTS {schema};
                 CREATE TABLE IF NOT EXISTS {table} (
                     id           bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                     version      bigint NOT NULL,
                     name         text NOT NULL,
                     kind         text NOT NULL,
                     checksum     text NOT NULL,
                     execution    text NOT NULL,
                     superseded   boolean NOT NULL DEFAULT false,
                     applied_at   timestamptz NOT NULL DEFAULT now(),
                     applied_by   text NOT NULL,
                     db_user      text NOT NULL DEFAULT current_user,
                     tool_version text NOT NULL,
                     duration_ms  bigint NOT NULL
                 )",
                schema = ident(&self.history_schema),
                table = self.history_table(),
            ))
            .await
            .map_err(driver_err)
    }

    pub(crate) async fn run_migrations(
        &self,
        dir: &MigrationDir,
        opts: &MigrateOptions,
    ) -> Result<MigrateReport> {
        let mut client = self.target.connect().await?;
        client
            .batch_execute(&format!("SET lock_timeout = '{}ms'", opts.lock_timeout.as_millis()))
            .await
            .map_err(driver_err)?;
        // Session-level lock: held across the per-migration transactions. Same key as the
        // declarative apply, so the two workflows never run concurrently.
        client
            .execute("SELECT pg_advisory_lock($1)", &[&ADVISORY_LOCK_KEY])
            .await
            .map_err(|e| Error::Driver(format!("waiting for the ecliptra lock: {}", format_db_error(&e))))?;
        let result = self.run_locked(&mut client, dir, opts).await;
        let _ = client.execute("SELECT pg_advisory_unlock($1)", &[&ADVISORY_LOCK_KEY]).await;
        result
    }

    async fn run_locked(
        &self,
        client: &mut Client,
        dir: &MigrationDir,
        opts: &MigrateOptions,
    ) -> Result<MigrateReport> {
        let started = Instant::now();
        let history = self.read_history(client).await?;
        let plan = plan_migrations(dir, &history, opts.target)?;
        let fingerprint = plan.fingerprint();
        if let Some(expected) = &opts.expected_fingerprint {
            if *expected != fingerprint {
                return Err(Error::PlanChanged { expected: expected.clone(), actual: fingerprint });
            }
        }
        let mut report = MigrateReport {
            fingerprint,
            executed: 0,
            rebased: 0,
            version: plan.current_version,
            duration_ms: 0,
        };
        if !plan.is_empty() {
            self.ensure_history_table(client).await?;
        }

        for step in &plan.steps {
            let step_started = Instant::now();
            match step {
                MigrationStep::Execute { file } => {
                    tracing::info!("executing {file}");
                    let tx = client.transaction().await.map_err(driver_err)?;
                    tx.batch_execute(&file.sql).await.map_err(|e| {
                        Error::Migration(format!(
                            "migration {} failed: {}",
                            file.file_name,
                            format_db_error(&e)
                        ))
                    })?;
                    self.record(&tx, file, Execution::Executed, opts, step_started).await?;
                    tx.commit().await.map_err(driver_err)?;
                    report.executed += 1;
                }
                MigrationStep::Rebase { file, verify_with } => {
                    tracing::info!("rebasing onto {file}");
                    if opts.verify_baselines {
                        self.verify_baseline(client, file, verify_with, &opts.schemas).await?;
                    }
                    let tx = client.transaction().await.map_err(driver_err)?;
                    tx.execute(
                        &format!(
                            "UPDATE {} SET superseded = true WHERE version <= $1 AND NOT superseded",
                            self.history_table()
                        ),
                        &[&(file.version as i64)],
                    )
                    .await
                    .map_err(driver_err)?;
                    self.record(&tx, file, Execution::Rebased, opts, step_started).await?;
                    tx.commit().await.map_err(driver_err)?;
                    report.rebased += 1;
                }
            }
            report.version = report.version.max(step.file().version);
        }
        report.duration_ms = started.elapsed().as_millis();
        Ok(report)
    }

    async fn record(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        file: &MigrationFile,
        execution: Execution,
        opts: &MigrateOptions,
        started: Instant,
    ) -> Result<()> {
        tx.execute(
            &format!(
                "INSERT INTO {} (version, name, kind, checksum, execution, applied_by, tool_version, duration_ms)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                self.history_table()
            ),
            &[
                &(file.version as i64),
                &file.name,
                &file.kind.as_str(),
                &file.checksum,
                &execution.as_str(),
                &opts.applied_by,
                &env!("CARGO_PKG_VERSION"),
                &(started.elapsed().as_millis() as i64),
            ],
        )
        .await
        .map_err(driver_err)?;
        Ok(())
    }

    /// The live schema must equal the schema produced by replaying `verify_with` on an
    /// empty database; otherwise recording the baseline would hide drift.
    async fn verify_baseline(
        &self,
        client: &Client,
        baseline: &MigrationFile,
        verify_with: &[MigrationFile],
        schemas: &[String],
    ) -> Result<()> {
        let sources: Vec<SqlSource> =
            verify_with.iter().map(|f| SqlSource { name: f.file_name.clone(), sql: f.sql.clone() }).collect();
        let expected = self.load_desired(&sources, schemas).await?;
        client.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await.map_err(driver_err)?;
        let live = introspect::introspect(client, schemas).await;
        let _ = client.batch_execute("COMMIT").await;
        let live = live?;
        let diff = build_plan(&PostgresDialect, &live, &expected)?;
        if diff.is_empty() {
            Ok(())
        } else {
            Err(Error::BaselineMismatch {
                baseline: baseline.to_string(),
                differences: diff.steps.iter().map(|s| s.description.clone()).collect(),
            })
        }
    }
}
