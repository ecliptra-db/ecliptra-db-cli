//! Versioned migrations for Postgres: history table, locking, execution and baseline rebase.
//!
//! A `-- ecliptra:txmode none` migration can't commit together with its history row, so it
//! runs statement by statement with these guarantees instead:
//!
//! * its progress is kept in `migration_progress`, never in `migration_history`, so nothing
//!   (not even an older ecliptra) mistakes a half-applied migration for an applied one;
//! * before each statement the live catalog is checked, so a re-run continues where the last
//!   one stopped and never runs a completed statement twice;
//! * a failed `CREATE INDEX CONCURRENTLY` doesn't leave its invalid index behind;
//! * the history row is written only once the live indexes match the schema that replaying
//!   the migration in the dev database produces.

use crate::connect::{driver_err, format_db_error};
use crate::{ident, introspect, PostgresDialect, PostgresDriver, ADVISORY_LOCK_KEY};
use ecliptra_core::migrate::{
    self, plan_migrations, AppliedMigration, Execution, MigrationKind, MigrationProgress, MigrationStep,
    TxMode,
};
use ecliptra_core::model::QualifiedName;
use ecliptra_core::{
    build_plan, Dialect, Driver, Error, MigrateOptions, MigrateReport, MigrationDir, MigrationFile,
    ResolveReport, Result, SqlSource, StatementKind,
};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tokio_postgres::Client;

const TABLE: &str = "migration_history";
const PROGRESS_TABLE: &str = "migration_progress";

/// An index as the live catalog has it.
struct LiveIndex {
    valid: bool,
    definition: String,
}

fn timeout_ms(t: Option<Duration>) -> String {
    format!("{}ms", t.map_or(0, |t| t.as_millis()))
}

impl PostgresDriver {
    fn history_table(&self) -> String {
        format!("{}.{}", ident(&self.history_schema), TABLE)
    }

    fn progress_table(&self) -> String {
        format!("{}.{}", ident(&self.history_schema), PROGRESS_TABLE)
    }

    pub(crate) async fn read_progress(&self, client: &Client) -> Result<Vec<MigrationProgress>> {
        let exists: bool = client
            .query_one("SELECT to_regclass($1) IS NOT NULL", &[&self.progress_table()])
            .await
            .map_err(driver_err)?
            .get(0);
        if !exists {
            return Ok(Vec::new());
        }
        let rows = client
            .query(
                &format!(
                    "SELECT version, name, checksum, statements, statements_done, last_error FROM {} ORDER BY version",
                    self.progress_table()
                ),
                &[],
            )
            .await
            .map_err(driver_err)?;
        Ok(rows
            .iter()
            .map(|r| MigrationProgress {
                version: r.get::<_, i64>(0) as u64,
                name: r.get(1),
                checksum: r.get(2),
                statements: r.get(3),
                statements_done: r.get::<_, i32>(4) as usize,
                last_error: r.get(5),
            })
            .collect())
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
                 );
                 CREATE TABLE IF NOT EXISTS {progress} (
                     version         bigint PRIMARY KEY,
                     name            text NOT NULL,
                     checksum        text NOT NULL,
                     statements      text[] NOT NULL,
                     statements_done integer NOT NULL DEFAULT 0,
                     last_error      text,
                     applied_by      text NOT NULL,
                     started_at      timestamptz NOT NULL DEFAULT now(),
                     updated_at      timestamptz NOT NULL DEFAULT now()
                 )",
                schema = ident(&self.history_schema),
                table = self.history_table(),
                progress = self.progress_table(),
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
        migrate::validate(dir, &PostgresDialect)?;
        let history = self.read_history(client).await?;
        let progress = self.read_progress(client).await?;
        let plan = plan_migrations(dir, &history, &progress, opts.target)?;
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
                MigrationStep::Execute { file } if file.tx_mode == TxMode::None => {
                    let partial = progress.iter().find(|p| p.version == file.version);
                    tracing::info!("executing {file} without a transaction");
                    self.execute_without_transaction(client, dir, file, partial, opts, step_started).await?;
                    report.executed += 1;
                }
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
        let sources: Vec<SqlSource> = verify_with.iter().map(SqlSource::from).collect();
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

    async fn live_index(&self, client: &Client, index: &QualifiedName) -> Result<Option<LiveIndex>> {
        let row = client
            .query_opt(
                "SELECT ix.indisvalid, pg_get_indexdef(ix.indexrelid)
                 FROM pg_index ix
                 JOIN pg_class i ON i.oid = ix.indexrelid
                 JOIN pg_namespace n ON n.oid = i.relnamespace
                 WHERE n.nspname = $1 AND i.relname = $2",
                &[&index.schema, &index.name],
            )
            .await
            .map_err(driver_err)?;
        Ok(row.map(|r| LiveIndex { valid: r.get(0), definition: r.get(1) }))
    }

    async fn drop_index_concurrently(&self, client: &Client, index: &QualifiedName) -> Result<()> {
        let sql =
            format!("DROP INDEX CONCURRENTLY IF EXISTS {}.{}", ident(&index.schema), ident(&index.name));
        tracing::info!("executing: {sql}");
        client.batch_execute(&sql).await.map_err(driver_err)
    }

    async fn execute_without_transaction(
        &self,
        client: &mut Client,
        dir: &MigrationDir,
        file: &MigrationFile,
        partial: Option<&MigrationProgress>,
        opts: &MigrateOptions,
        started: Instant,
    ) -> Result<()> {
        let statements = PostgresDialect.split_statements(&file.sql);

        // The schema the migration must produce, from replaying it in the dev database. It
        // tells a completed statement from a clash, and verifies the result before recording it.
        let mut replay: Vec<SqlSource> =
            dir.replay_up_to(file.version.saturating_sub(1)).into_iter().map(SqlSource::from).collect();
        replay.push(file.into());
        let expected = self.load_desired(&replay, &opts.schemas).await?;
        let mut definitions: Vec<Option<String>> = Vec::with_capacity(statements.len());
        // Each index the file touches and its final state: Some(definition) or dropped.
        let mut intended: BTreeMap<QualifiedName, Option<String>> = BTreeMap::new();
        for stmt in &statements {
            let mut definition = None;
            match &stmt.kind {
                StatementKind::CreateIndexConcurrently { index, table } => {
                    let def = expected
                        .table(table)
                        .and_then(|t| t.indexes.get(index))
                        .map(|i| i.definition.clone());
                    let Some(def) = def else {
                        return Err(Error::Migration(format!(
                            "{file}: index {index} on {table} isn't in the schema the migration produces; a \
                             `txmode none` migration can only build indexes on tables in the managed schemas, \
                             and must not drop them again"
                        )));
                    };
                    intended
                        .insert(QualifiedName::new(table.schema.clone(), index.clone()), Some(def.clone()));
                    definition = Some(def);
                }
                StatementKind::DropIndexConcurrently { index } => {
                    intended.insert(index.clone(), None);
                }
                _ => {}
            }
            definitions.push(definition);
        }

        let done = match partial {
            Some(p) => {
                tracing::info!("resuming {file} at statement {}/{}", p.statements_done + 1, statements.len());
                p.statements_done
            }
            None => {
                let texts: Vec<String> = statements.iter().map(|s| s.sql.clone()).collect();
                client
                    .execute(
                        &format!(
                            "INSERT INTO {} (version, name, checksum, statements, applied_by) VALUES ($1, $2, $3, $4, $5)",
                            self.progress_table()
                        ),
                        &[&(file.version as i64), &file.name, &file.checksum, &texts, &opts.applied_by],
                    )
                    .await
                    .map_err(driver_err)?;
                0
            }
        };

        client
            .batch_execute(&format!(
                "SET lock_timeout = '{}'; SET statement_timeout = 0",
                timeout_ms(opts.concurrent_lock_timeout)
            ))
            .await
            .map_err(driver_err)?;
        let result = self.run_statements(client, file, &statements, &definitions, done).await;
        // Undo the session settings of the file, and put ecliptra's own back.
        let restored = client
            .batch_execute(&format!("RESET ALL; SET lock_timeout = '{}ms'", opts.lock_timeout.as_millis()))
            .await
            .map_err(driver_err);
        result?;
        restored?;

        let mut problems = Vec::new();
        for (index, want) in &intended {
            let live = self.live_index(client, index).await?;
            match (want, live) {
                (Some(def), Some(l)) if l.valid && &l.definition == def => {}
                (Some(def), Some(l)) => problems.push(format!(
                    "{index}: expected `{def}`, found {}`{}`",
                    if l.valid { "" } else { "an invalid " },
                    l.definition
                )),
                (Some(_), None) => problems.push(format!("{index} is missing")),
                (None, Some(_)) => problems.push(format!("{index} still exists")),
                (None, None) => {}
            }
        }
        if !problems.is_empty() {
            return Err(Error::Migration(format!(
                "{file} ran, but the indexes don't match what it should produce, so it isn't recorded as \
                 applied:\n  - {}",
                problems.join("\n  - ")
            )));
        }

        let tx = client.transaction().await.map_err(driver_err)?;
        self.record(&tx, file, Execution::Executed, opts, started).await?;
        tx.execute(
            &format!("DELETE FROM {} WHERE version = $1", self.progress_table()),
            &[&(file.version as i64)],
        )
        .await
        .map_err(driver_err)?;
        tx.commit().await.map_err(driver_err)
    }

    async fn run_statements(
        &self,
        client: &Client,
        file: &MigrationFile,
        statements: &[ecliptra_core::Statement],
        definitions: &[Option<String>],
        done: usize,
    ) -> Result<()> {
        let total = statements.len();
        for (i, stmt) in statements.iter().enumerate() {
            let is_setting = matches!(stmt.kind, StatementKind::SessionSetting { .. });
            // Settings aren't persisted, so they run again when resuming.
            if i < done && !is_setting {
                continue;
            }
            let run = match &stmt.kind {
                StatementKind::CreateIndexConcurrently { index, table } => {
                    let name = QualifiedName::new(table.schema.clone(), index.clone());
                    match self.live_index(client, &name).await? {
                        None => true,
                        Some(l) if !l.valid => {
                            // Left behind by an earlier, failed or interrupted attempt.
                            self.drop_index_concurrently(client, &name).await?;
                            true
                        }
                        Some(l) if Some(&l.definition) == definitions[i].as_ref() => {
                            tracing::info!("{name} already exists as intended; statement {} is done", i + 1);
                            false
                        }
                        Some(l) => {
                            return Err(Error::Migration(format!(
                            "{file}: statement {}/{total} builds index {name}, but an index with that name \
                                 already exists with another definition (`{}`); it wasn't built by this \
                                 migration and nothing was dropped",
                            i + 1,
                            l.definition
                        )))
                        }
                    }
                }
                StatementKind::DropIndexConcurrently { index } => {
                    self.live_index(client, index).await?.is_some()
                }
                _ => true,
            };
            if run {
                tracing::info!("executing: {}", stmt.sql);
                if let Err(e) = client.batch_execute(&stmt.sql).await {
                    let mut msg = format!(
                        "migration {file} failed at statement {}/{total}: {}\n  statement: {}",
                        i + 1,
                        format_db_error(&e),
                        stmt.sql
                    );
                    if let Some(name) = stmt.kind.index().filter(|_| definitions[i].is_some()) {
                        if self.live_index(client, &name).await.ok().flatten().is_some_and(|l| !l.valid) {
                            match self.drop_index_concurrently(client, &name).await {
                                Ok(()) => msg.push_str(&format!(
                                    "\n  the invalid index {name} the failed build left behind was dropped"
                                )),
                                Err(e) => msg.push_str(&format!(
                                    "\n  the failed build left the invalid index {name} behind and dropping it \
                                     failed ({e}); the next run drops it"
                                )),
                            }
                        }
                    }
                    let _ = client
                        .execute(
                            &format!(
                                "UPDATE {} SET last_error = $2, updated_at = now() WHERE version = $1",
                                self.progress_table()
                            ),
                            &[&(file.version as i64), &msg],
                        )
                        .await;
                    return Err(Error::Migration(msg));
                }
            }
            if i >= done {
                client
                    .execute(
                        &format!(
                            "UPDATE {} SET statements_done = $2, last_error = NULL, updated_at = now() WHERE version = $1",
                            self.progress_table()
                        ),
                        &[&(file.version as i64), &((i + 1) as i32)],
                    )
                    .await
                    .map_err(driver_err)?;
            }
        }
        Ok(())
    }

    /// `migrate resolve <version> --rolled-back`.
    pub(crate) async fn resolve(&self, version: u64, opts: &MigrateOptions) -> Result<ResolveReport> {
        let client = self.target.connect().await?;
        client
            .batch_execute(&format!("SET lock_timeout = '{}'", timeout_ms(opts.concurrent_lock_timeout)))
            .await
            .map_err(driver_err)?;
        client
            .execute("SELECT pg_advisory_lock($1)", &[&ADVISORY_LOCK_KEY])
            .await
            .map_err(|e| Error::Driver(format!("waiting for the ecliptra lock: {}", format_db_error(&e))))?;
        let result = self.resolve_locked(&client, version).await;
        let _ = client.execute("SELECT pg_advisory_unlock($1)", &[&ADVISORY_LOCK_KEY]).await;
        result
    }

    async fn resolve_locked(&self, client: &Client, version: u64) -> Result<ResolveReport> {
        let progress = self.read_progress(client).await?;
        let Some(p) = progress.iter().find(|p| p.version == version) else {
            return Err(Error::Migration(format!(
                "migration {version} isn't partly applied; nothing to resolve"
            )));
        };
        let mut report = ResolveReport::default();
        for (i, sql) in p.statements.iter().enumerate() {
            for stmt in PostgresDialect.split_statements(sql) {
                match &stmt.kind {
                    StatementKind::CreateIndexConcurrently { .. } if i <= p.statements_done => {
                        let name = stmt.kind.index().expect("index statement");
                        let Some(live) = self.live_index(client, &name).await? else { continue };
                        if i < p.statements_done || !live.valid {
                            self.drop_index_concurrently(client, &name).await?;
                            report.dropped.push(name.to_string());
                        } else {
                            report.left_in_place.push(name.to_string());
                        }
                    }
                    StatementKind::DropIndexConcurrently { index } if i < p.statements_done => {
                        report.not_restored.push(index.to_string());
                    }
                    _ => {}
                }
            }
        }
        client
            .execute(
                &format!("DELETE FROM {} WHERE version = $1", self.progress_table()),
                &[&(version as i64)],
            )
            .await
            .map_err(driver_err)?;
        Ok(report)
    }
}
