//! Declarative apply with concurrent index builds (`apply.concurrent_indexes`).
//!
//! The plan's transactional steps run and commit as usual. Its concurrent steps
//! (`CREATE INDEX CONCURRENTLY`, and `DROP INDEX CONCURRENTLY` of invalid indexes) then run
//! one by one, still under the ecliptra lock, which is held at session level for the whole
//! run. Each build is checked against the catalog first and cleaned up when it fails, and the
//! result is verified before the history row is written. A failure leaves the committed part
//! in place: the next plan contains only what is left, so `apply` converges when run again.

use crate::connect::{driver_err, format_db_error};
use crate::migrations::timeout_ms;
use crate::{acquire_lock, ident, introspect, LockScope, PostgresDialect, PostgresDriver, ADVISORY_LOCK_KEY};
use ecliptra_core::model::QualifiedName;
use ecliptra_core::{
    build_plan, use_concurrent_indexes, ApplyOptions, ApplyReport, Change, Database, Error, Plan, Result,
};
use std::time::Instant;
use tokio_postgres::{Client, GenericClient};

impl PostgresDriver {
    /// Creates `schema_history` if needed and records one applied phase of a plan.
    pub(crate) async fn record_apply(
        &self,
        client: &impl GenericClient,
        fingerprint: &str,
        statements: &[&str],
        duration_ms: u128,
        opts: &ApplyOptions,
        phase: &str,
    ) -> Result<()> {
        let hs = ident(&self.history_schema);
        client
            .batch_execute(&format!(
                "CREATE SCHEMA IF NOT EXISTS {hs};
                 CREATE TABLE IF NOT EXISTS {hs}.schema_history (
                     id           bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                     applied_at   timestamptz NOT NULL DEFAULT now(),
                     applied_by   text NOT NULL,
                     db_user      text NOT NULL DEFAULT current_user,
                     tool_version text NOT NULL,
                     fingerprint  text NOT NULL,
                     statements   text[] NOT NULL,
                     duration_ms  bigint NOT NULL
                 );
                 ALTER TABLE {hs}.schema_history ADD COLUMN IF NOT EXISTS phase text NOT NULL DEFAULT 'transaction'"
            ))
            .await
            .map_err(driver_err)?;
        let stmts: Vec<String> = statements.iter().map(|s| s.to_string()).collect();
        client
            .execute(
                &format!(
                    "INSERT INTO {hs}.schema_history (applied_by, tool_version, fingerprint, statements, duration_ms, phase)
                     VALUES ($1, $2, $3, $4, $5, $6)"
                ),
                &[
                    &opts.applied_by,
                    &env!("CARGO_PKG_VERSION"),
                    &fingerprint,
                    &stmts,
                    &(duration_ms as i64),
                    &phase,
                ],
            )
            .await
            .map_err(driver_err)?;
        Ok(())
    }

    pub(crate) async fn apply_with_concurrent_steps(
        &self,
        desired: &Database,
        schemas: &[String],
        expected_fingerprint: Option<&str>,
        opts: &ApplyOptions,
    ) -> Result<ApplyReport> {
        let mut client = self.target.connect().await?;
        client
            .batch_execute(&format!("SET lock_timeout = '{}ms'", opts.lock_timeout.as_millis()))
            .await
            .map_err(driver_err)?;
        // Session-level lock: it must outlive the transaction. Same key as every other
        // ecliptra run, so they still exclude each other.
        acquire_lock(&client, LockScope::Session, opts.lock_timeout).await?;
        let result = self.apply_locked(&mut client, desired, schemas, expected_fingerprint, opts).await;
        let _ = client.execute("SELECT pg_advisory_unlock($1)", &[&ADVISORY_LOCK_KEY]).await;
        result
    }

    async fn apply_locked(
        &self,
        client: &mut Client,
        desired: &Database,
        schemas: &[String],
        expected_fingerprint: Option<&str>,
        opts: &ApplyOptions,
    ) -> Result<ApplyReport> {
        let started = Instant::now();
        let tx = client.transaction().await.map_err(driver_err)?;
        tx.batch_execute(&format!("SET LOCAL lock_timeout = '{}ms'", opts.lock_timeout.as_millis()))
            .await
            .map_err(driver_err)?;
        let current = introspect::introspect(&tx, schemas).await?;
        let plan = use_concurrent_indexes(
            build_plan(&PostgresDialect, &current, desired)?,
            &current,
            &PostgresDialect,
        );
        let fingerprint = plan.fingerprint();
        if let Some(expected) = expected_fingerprint {
            if expected != fingerprint {
                return Err(Error::PlanChanged { expected: expected.into(), actual: fingerprint });
            }
        }
        plan.ensure_allowed(opts.allow_destructive)?;

        let transactional: Vec<&str> =
            plan.transactional_steps().flat_map(|s| s.statements.iter().map(String::as_str)).collect();
        for stmt in &transactional {
            tracing::info!("executing: {stmt}");
            tx.batch_execute(stmt)
                .await
                .map_err(|e| Error::Driver(format!("{}\n  statement: {stmt}", format_db_error(&e))))?;
        }
        if !transactional.is_empty() {
            let ms = started.elapsed().as_millis();
            self.record_apply(&tx, &fingerprint, &transactional, ms, opts, "transaction").await?;
        }
        tx.commit().await.map_err(driver_err)?;

        let concurrent_started = Instant::now();
        let concurrent: Vec<&str> =
            plan.concurrent_steps().flat_map(|s| s.statements.iter().map(String::as_str)).collect();
        if !concurrent.is_empty() {
            client
                .batch_execute(&format!(
                    "SET lock_timeout = '{}'; SET statement_timeout = 0",
                    timeout_ms(opts.concurrent_lock_timeout)
                ))
                .await
                .map_err(driver_err)?;
            let result = self.run_concurrent_steps(client, &plan, !transactional.is_empty()).await;
            let restored = client
                .batch_execute(&format!(
                    "SET lock_timeout = '{}ms'; RESET statement_timeout",
                    opts.lock_timeout.as_millis()
                ))
                .await
                .map_err(driver_err);
            result?;
            restored?;
            let ms = concurrent_started.elapsed().as_millis();
            self.record_apply(&*client, &fingerprint, &concurrent, ms, opts, "concurrent").await?;
        }

        Ok(ApplyReport {
            fingerprint,
            statements: transactional.len() + concurrent.len(),
            duration_ms: started.elapsed().as_millis(),
        })
    }

    async fn run_concurrent_steps(&self, client: &Client, plan: &Plan, committed: bool) -> Result<()> {
        let after_commit = if committed {
            "\n  the transactional part of the plan is committed; fix the cause and run apply again to finish"
        } else {
            ""
        };
        let fail = |msg: String| Error::Driver(format!("{msg}{after_commit}"));
        for step in plan.concurrent_steps() {
            let stmt = step.statements.join(";\n");
            match &step.change {
                Change::CreateIndex { table, index } => {
                    let name = QualifiedName::new(table.schema.clone(), index.name.clone());
                    match self.live_index(client, &name).await? {
                        None => {}
                        Some(l) if !l.valid => self.drop_index_concurrently(client, &name).await?,
                        Some(l) if l.definition == index.definition => continue,
                        Some(l) => {
                            return Err(fail(format!(
                                "index {name} appeared with another definition (`{}`) while the plan ran; nothing was dropped",
                                l.definition
                            )))
                        }
                    }
                    tracing::info!("executing: {stmt}");
                    if let Err(e) = client.batch_execute(&stmt).await {
                        let mut msg = format!("{}\n  statement: {stmt}", format_db_error(&e));
                        if self.live_index(client, &name).await.ok().flatten().is_some_and(|l| !l.valid) {
                            match self.drop_index_concurrently(client, &name).await {
                                Ok(()) => msg.push_str(&format!(
                                    "\n  the invalid index {name} the failed build left behind was dropped"
                                )),
                                Err(e) => msg.push_str(&format!(
                                    "\n  the failed build left the invalid index {name} behind and dropping it failed ({e}); the next apply drops it"
                                )),
                            }
                        }
                        return Err(fail(msg));
                    }
                    match self.live_index(client, &name).await? {
                        Some(l) if l.valid && l.definition == index.definition => {}
                        other => {
                            return Err(fail(format!(
                            "index {name} was built but isn't valid with the planned definition (found {:?})",
                            other.map(|l| (l.valid, l.definition))
                        )))
                        }
                    }
                }
                _ => {
                    tracing::info!("executing: {stmt}");
                    client
                        .batch_execute(&stmt)
                        .await
                        .map_err(|e| fail(format!("{}\n  statement: {stmt}", format_db_error(&e))))?;
                }
            }
        }
        Ok(())
    }
}
