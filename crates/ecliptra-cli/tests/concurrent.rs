//! End-to-end tests of `-- ecliptra:txmode none` migrations (CREATE INDEX CONCURRENTLY)
//! against real PostgreSQL: execution, resume, cleanup, verification and `migrate resolve`.

mod support;

use libtest_mimic::{Arguments, Failed, Trial};
use predicates::prelude::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use support::{stderr, stdout, Project, Server};

const USERS: &str = "CREATE TABLE users (id bigint PRIMARY KEY, email text NOT NULL, name text);\n";

fn main() {
    let args = Arguments::from_args();
    if args.list {
        libtest_mimic::run(&args, tests(None)).exit();
    }
    let server = Arc::new(Server::start());
    let conclusion = libtest_mimic::run(&args, tests(Some(server.clone())));
    drop(server);
    conclusion.exit();
}

type Case = fn(&Server) -> Result<(), Failed>;

fn tests(server: Option<Arc<Server>>) -> Vec<Trial> {
    let cases: &[(&str, Case)] = &[
        ("builds_indexes_without_a_transaction", builds_indexes_without_a_transaction),
        ("concurrent_writes_keep_the_index_consistent", concurrent_writes_keep_the_index_consistent),
        ("failed_unique_build_cleans_up_and_resumes", failed_unique_build_cleans_up_and_resumes),
        ("completed_statement_is_not_run_twice", completed_statement_is_not_run_twice),
        (
            "existing_index_with_another_definition_is_not_touched",
            existing_index_with_another_definition_is_not_touched,
        ),
        (
            "edited_partial_migration_is_refused_until_resolved",
            edited_partial_migration_is_refused_until_resolved,
        ),
        ("invalid_files_are_refused_before_anything_runs", invalid_files_are_refused_before_anything_runs),
        ("squash_and_rebase_over_concurrent_migrations", squash_and_rebase_over_concurrent_migrations),
        (
            "new_splits_index_builds_into_a_concurrent_migration",
            new_splits_index_builds_into_a_concurrent_migration,
        ),
        (
            "new_suggests_concurrent_indexes_and_reads_the_config",
            new_suggests_concurrent_indexes_and_reads_the_config,
        ),
        (
            "new_with_only_index_builds_writes_one_concurrent_file",
            new_with_only_index_builds_writes_one_concurrent_file,
        ),
        ("new_empty_txmode_none", new_empty_txmode_none),
        ("apply_builds_indexes_after_the_transaction", apply_builds_indexes_after_the_transaction),
        ("apply_failure_in_the_concurrent_phase_converges", apply_failure_in_the_concurrent_phase_converges),
        ("apply_rebuilds_invalid_indexes_concurrently", apply_rebuilds_invalid_indexes_concurrently),
        ("waiting_for_the_lock_does_not_cancel_the_build", waiting_for_the_lock_does_not_cancel_the_build),
    ];
    cases
        .iter()
        .map(|&(name, case)| {
            let server = server.clone();
            Trial::test(name, move || case(server.as_deref().expect("server")))
        })
        .collect()
}

fn ensure(cond: bool, msg: impl Into<String>) -> Result<(), Failed> {
    if cond {
        Ok(())
    } else {
        Err(msg.into().into())
    }
}

fn history(p: &Project) -> Vec<String> {
    p.query_strings("SELECT version || ' ' || execution FROM ecliptra.migration_history ORDER BY id")
}

fn progress(p: &Project) -> Vec<String> {
    p.query_strings(
        "SELECT version || ' ' || statements_done || '/' || cardinality(statements) FROM ecliptra.migration_progress",
    )
}

/// `name valid|invalid` for every index of `public.users` that isn't the primary key.
fn indexes(p: &Project) -> Vec<String> {
    p.query_strings(
        "SELECT i.relname || CASE WHEN ix.indisvalid THEN ' valid' ELSE ' invalid' END
         FROM pg_index ix JOIN pg_class i ON i.oid = ix.indexrelid
         WHERE ix.indrelid = 'public.users'::regclass AND NOT ix.indisprimary ORDER BY 1",
    )
}

fn apply(p: &Project, extra: &[&str]) -> std::process::Output {
    let mut args = vec!["migrate", "apply", "--yes"];
    args.extend_from_slice(extra);
    p.cmd().args(&args).output().unwrap()
}

// ---------------------------------------------------------------------------------------

fn builds_indexes_without_a_transaction(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.migration("V0001__users.sql", USERS);
    p.migration(
        "V0002__indexes.sql",
        "-- ecliptra migration 2: indexes\n-- ecliptra:txmode none\n\n\
         SET maintenance_work_mem = '64MB';\n\
         CREATE UNIQUE INDEX CONCURRENTLY users_email_key ON public.users (lower(email));\n\
         CREATE INDEX CONCURRENTLY users_name_idx ON public.users (name);\n",
    );
    let out = apply(&p, &["--to", "1"]);
    ensure(out.status.success(), stderr(&out))?;
    p.exec("INSERT INTO users SELECT g, 'u' || g || '@x', 'n' || g FROM generate_series(1, 1000) g");

    // The table exists now, yet the concurrent builds don't count as blocking (L002).
    p.cmd()
        .args(["migrate", "apply", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("execute V0002__indexes  (no transaction, statement by statement)"))
        .stdout(predicate::str::contains("L002").not());

    let out = apply(&p, &[]);
    ensure(out.status.success(), stderr(&out))?;
    ensure(history(&p) == ["1 executed", "2 executed"], format!("{:?}", history(&p)))?;
    ensure(progress(&p).is_empty(), format!("{:?}", progress(&p)))?;
    ensure(indexes(&p) == ["users_email_key valid", "users_name_idx valid"], format!("{:?}", indexes(&p)))?;
    // ecliptra's own session settings were restored: nothing to check from the outside, but
    // a second run must be a no-op.
    p.cmd()
        .args(["migrate", "apply", "--yes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No pending"));
    Ok(())
}

fn concurrent_writes_keep_the_index_consistent(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.migration("V0001__users.sql", USERS);
    p.migration(
        "V0002__index.sql",
        "-- ecliptra:txmode none\nCREATE UNIQUE INDEX CONCURRENTLY users_email_key ON public.users (email);\n",
    );
    let out = apply(&p, &["--to", "1"]);
    ensure(out.status.success(), stderr(&out))?;
    p.exec("INSERT INTO users SELECT g, 'u' || g || '@x', 'n' || g FROM generate_series(1, 300000) g");

    // Writers keep inserting and updating while the index is built.
    let stop = Arc::new(AtomicBool::new(false));
    let written = Arc::new(AtomicUsize::new(0));
    let writer = {
        let (url, stop, written) = (p.url.clone(), stop.clone(), written.clone());
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                let (client, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.unwrap();
                tokio::spawn(conn);
                let mut id: i64 = 1_000_000;
                while !stop.load(Ordering::SeqCst) {
                    id += 1;
                    client
                        .batch_execute(&format!(
                            "INSERT INTO users VALUES ({id}, 'w{id}@x', 'w'); \
                             UPDATE users SET email = 'moved{id}@x' WHERE id = {}",
                            id - 999_000
                        ))
                        .await
                        .unwrap();
                    written.fetch_add(1, Ordering::SeqCst);
                }
            })
        })
    };
    let out = apply(&p, &[]);
    stop.store(true, Ordering::SeqCst);
    writer.join().map_err(|_| "writer panicked")?;
    ensure(out.status.success(), stderr(&out))?;
    ensure(written.load(Ordering::SeqCst) > 0, "the writer never ran")?;
    ensure(indexes(&p) == ["users_email_key valid"], format!("{:?}", indexes(&p)))?;
    // Every heap tuple is in the index, and the index is well formed.
    p.exec("CREATE EXTENSION IF NOT EXISTS amcheck");
    p.exec("SELECT bt_index_check('public.users_email_key', true)");
    Ok(())
}

const UNIQUE_THEN_NAME: &str = "-- ecliptra:txmode none\n\
     CREATE INDEX CONCURRENTLY users_name_idx ON public.users (name);\n\
     CREATE UNIQUE INDEX CONCURRENTLY users_email_key ON public.users (email);\n";

/// Applies V1, adds duplicate emails, then fails V2 at its second statement.
fn fail_at_second_statement(p: &Project) -> Result<(), Failed> {
    p.migration("V0001__users.sql", USERS);
    p.migration("V0002__indexes.sql", UNIQUE_THEN_NAME);
    let out = apply(p, &["--to", "1"]);
    ensure(out.status.success(), stderr(&out))?;
    p.exec("INSERT INTO users VALUES (1, 'dup@x', 'a'), (2, 'dup@x', 'b'), (3, 'ok@x', 'c')");
    let out = apply(p, &[]);
    let err = stderr(&out);
    ensure(!out.status.success(), "expected the unique build to fail")?;
    ensure(err.contains("failed at statement 2/2"), err.clone())?;
    ensure(err.contains("users_email_key the failed build left behind was dropped"), err.clone())?;
    ensure(indexes(p) == ["users_name_idx valid"], format!("no invalid index may stay: {:?}", indexes(p)))?;
    ensure(history(p) == ["1 executed"], format!("{:?}", history(p)))?;
    ensure(progress(p) == ["2 1/2"], format!("{:?}", progress(p)))?;
    Ok(())
}

fn failed_unique_build_cleans_up_and_resumes(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    fail_at_second_statement(&p)?;
    p.cmd().args(["migrate", "status"]).assert().success().stdout(predicate::str::contains(
        "partial (1/2 statements, last error: migration V0002__indexes failed",
    ));
    p.cmd()
        .args(["migrate", "apply", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("(no transaction, resumes at statement 2/2)"));

    p.exec("DELETE FROM users WHERE id = 2");
    let out = apply(&p, &[]);
    ensure(out.status.success(), stderr(&out))?;
    ensure(history(&p) == ["1 executed", "2 executed"], format!("{:?}", history(&p)))?;
    ensure(progress(&p).is_empty(), format!("{:?}", progress(&p)))?;
    ensure(indexes(&p) == ["users_email_key valid", "users_name_idx valid"], format!("{:?}", indexes(&p)))?;
    Ok(())
}

fn completed_statement_is_not_run_twice(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    fail_at_second_statement(&p)?;
    // As if the process died after building users_name_idx but before recording it.
    p.exec("UPDATE ecliptra.migration_progress SET statements_done = 0");
    let oid = || p.query_strings("SELECT 'public.users_name_idx'::regclass::oid::text");
    let before = oid();
    p.exec("DELETE FROM users WHERE id = 2");
    let out = apply(&p, &[]);
    ensure(out.status.success(), stderr(&out))?;
    ensure(oid() == before, "users_name_idx was rebuilt instead of recognized as done")?;
    ensure(history(&p) == ["1 executed", "2 executed"], format!("{:?}", history(&p)))?;
    Ok(())
}

fn existing_index_with_another_definition_is_not_touched(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.migration("V0001__users.sql", USERS);
    p.migration(
        "V0002__index.sql",
        "-- ecliptra:txmode none\nCREATE INDEX CONCURRENTLY users_name_idx ON public.users (name);\n",
    );
    let out = apply(&p, &["--to", "1"]);
    ensure(out.status.success(), stderr(&out))?;
    p.exec("CREATE INDEX users_name_idx ON users (email)");
    let out = apply(&p, &[]);
    ensure(!out.status.success(), "expected a clash")?;
    ensure(stderr(&out).contains("already exists with another definition"), stderr(&out))?;
    let def = p.query_strings("SELECT pg_get_indexdef('public.users_name_idx'::regclass)");
    ensure(def[0].ends_with("(email)"), format!("the existing index was changed: {def:?}"))?;
    ensure(history(&p) == ["1 executed"], format!("{:?}", history(&p)))?;
    Ok(())
}

fn edited_partial_migration_is_refused_until_resolved(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    fail_at_second_statement(&p)?;
    // Give up on uniqueness: edit the partly applied file.
    let edited = UNIQUE_THEN_NAME.replace("CREATE UNIQUE INDEX", "CREATE INDEX");
    p.migration("V0002__indexes.sql", &edited);
    let out = apply(&p, &[]);
    ensure(!out.status.success(), "an edited partial migration must not run")?;
    ensure(stderr(&out).contains("has changed since"), stderr(&out))?;
    ensure(stderr(&out).contains("migrate resolve 2 --rolled-back"), stderr(&out))?;

    p.cmd()
        .args(["migrate", "resolve", "2", "--rolled-back", "--yes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1. [done] CREATE INDEX CONCURRENTLY users_name_idx"))
        .stdout(predicate::str::contains("2. [interrupted]"))
        .stdout(predicate::str::contains("dropped index public.users_name_idx"));
    ensure(indexes(&p).is_empty(), format!("{:?}", indexes(&p)))?;
    ensure(progress(&p).is_empty(), format!("{:?}", progress(&p)))?;
    p.cmd().args(["migrate", "resolve", "2", "--rolled-back", "--yes"]).assert().failure();

    let out = apply(&p, &[]);
    ensure(out.status.success(), stderr(&out))?;
    ensure(indexes(&p) == ["users_email_key valid", "users_name_idx valid"], format!("{:?}", indexes(&p)))?;
    Ok(())
}

fn invalid_files_are_refused_before_anything_runs(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.migration("V0001__users.sql", USERS);
    p.migration(
        "V0002__mixed.sql",
        "-- ecliptra:txmode none\nCREATE INDEX CONCURRENTLY users_name_idx ON public.users (name);\n\
         ALTER TABLE public.users ADD COLUMN age int;\n",
    );
    for args in [&["migrate", "apply", "--yes"][..], &["migrate", "status"][..]] {
        let out = p.cmd().args(args).output().unwrap();
        ensure(!out.status.success(), format!("{args:?} should fail"))?;
        ensure(stderr(&out).contains("move this statement to a regular migration"), stderr(&out))?;
    }
    ensure(
        p.query_strings("SELECT coalesce(to_regclass('public.users')::text, '')") == [""],
        "V0001 ran although V0002 is invalid",
    )?;

    p.migration("V0002__mixed.sql", "CREATE INDEX CONCURRENTLY users_name_idx ON public.users (name);\n");
    let out = apply(&p, &[]);
    ensure(!out.status.success(), "CONCURRENTLY without the directive should fail")?;
    ensure(stderr(&out).contains("starts with `-- ecliptra:txmode none`"), stderr(&out))?;

    p.migration("V0002__mixed.sql", "-- ecliptra:txmod none\nSELECT 1;\n");
    let out = apply(&p, &[]);
    ensure(stderr(&out).contains("unknown directive"), stderr(&out))?;
    ensure(history_missing(&p), "nothing may have run")?;
    Ok(())
}

fn history_missing(p: &Project) -> bool {
    p.query_strings("SELECT coalesce(to_regclass('ecliptra.migration_history')::text, '')") == [""]
}

fn squash_and_rebase_over_concurrent_migrations(server: &Server) -> Result<(), Failed> {
    let old = Project::new(server);
    old.migration("V0001__users.sql", USERS);
    old.migration(
        "V0002__index.sql",
        "-- ecliptra:txmode none\nCREATE INDEX CONCURRENTLY users_name_idx ON public.users (name);\n",
    );
    let out = apply(&old, &[]);
    ensure(out.status.success(), stderr(&out))?;

    // Squash replays the txmode none file in the dev database.
    let out = old.cmd().args(["migrate", "squash"]).output().unwrap();
    ensure(out.status.success(), stderr(&out))?;
    let baseline = old.read_migration("B0002__baseline.sql");
    ensure(baseline.contains("CREATE INDEX users_name_idx ON public.users"), baseline.clone())?;
    ensure(!baseline.contains("CONCURRENTLY"), baseline.clone())?;

    let out = apply(&old, &[]);
    ensure(out.status.success(), stderr(&out))?;
    ensure(history(&old).last().map(String::as_str) == Some("2 rebased"), format!("{:?}", history(&old)))?;

    let fresh = Project::new(server);
    let out = old.cmd_on(&fresh).args(["migrate", "apply", "--yes"]).output().unwrap();
    ensure(out.status.success(), stderr(&out))?;
    ensure(indexes(&fresh) == ["users_name_idx valid"], format!("{:?}", indexes(&fresh)))?;
    Ok(())
}

const DESIRED: &str = "CREATE TABLE users (id bigint PRIMARY KEY, email text NOT NULL, name text, age int);
CREATE INDEX users_name_idx ON users (name);
CREATE UNIQUE INDEX users_email_key ON users (email);
CREATE TABLE orders (id bigint PRIMARY KEY, user_email text REFERENCES users (email));
CREATE INDEX orders_user_email_idx ON orders (user_email);
";

fn new_splits_index_builds_into_a_concurrent_migration(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.migration("V0001__users.sql", USERS);
    p.schema(DESIRED);
    let out = p.cmd().args(["migrate", "new", "add_orders", "--concurrent-indexes"]).output().unwrap();
    ensure(out.status.success(), stderr(&out))?;
    ensure(
        p.migration_files() == ["V0001__users.sql", "V0002__add_orders.sql", "V0003__add_orders_indexes.sql"],
        format!("{:?}", p.migration_files()),
    )?;

    let regular = p.read_migration("V0002__add_orders.sql");
    for expected in [
        "ADD COLUMN age",
        "CREATE TABLE public.orders",
        // Empty new table: a plain build.
        "CREATE INDEX orders_user_email_idx ON public.orders",
        // The new foreign key may need it, so it stays in the transaction.
        "CREATE UNIQUE INDEX users_email_key ON public.users",
        "FOREIGN KEY (user_email) REFERENCES public.users(email)",
    ] {
        ensure(regular.contains(expected), format!("missing {expected:?} in:\n{regular}"))?;
    }
    let statements = regular.lines().filter(|l| !l.starts_with("--")).collect::<Vec<_>>().join("\n");
    ensure(!statements.contains("users_name_idx") && !statements.contains("CONCURRENTLY"), regular.clone())?;

    let concurrent = p.read_migration("V0003__add_orders_indexes.sql");
    ensure(concurrent.starts_with("-- ecliptra:txmode none\n"), concurrent.clone())?;
    ensure(
        concurrent.contains("CREATE INDEX CONCURRENTLY users_name_idx ON public.users USING btree (name);"),
        concurrent.clone(),
    )?;
    ensure(!concurrent.contains("L002"), format!("concurrent builds aren't blocking:\n{concurrent}"))?;

    // Both run, on a database with data, and produce the desired schema.
    p.cmd().args(["migrate", "apply", "--yes", "--to", "1"]).assert().success();
    p.exec("INSERT INTO users SELECT g, 'u' || g || '@x', 'n' || g FROM generate_series(1, 1000) g");
    let out = apply(&p, &[]);
    ensure(out.status.success(), stderr(&out))?;
    ensure(history(&p) == ["1 executed", "2 executed", "3 executed"], format!("{:?}", history(&p)))?;
    p.cmd().arg("check").assert().success();
    p.cmd()
        .args(["migrate", "new", "again", "--concurrent-indexes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No changes"));
    Ok(())
}

fn new_suggests_concurrent_indexes_and_reads_the_config(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.migration("V0001__users.sql", USERS);
    p.schema(DESIRED);
    let out = p.cmd().args(["migrate", "new", "add_orders"]).output().unwrap();
    ensure(out.status.success(), stderr(&out))?;
    ensure(stderr(&out).contains("tip: 1 index build(s) on existing tables block writes"), stderr(&out))?;
    ensure(
        p.migration_files() == ["V0001__users.sql", "V0002__add_orders.sql"],
        format!("{:?}", p.migration_files()),
    )?;
    let file = p.read_migration("V0002__add_orders.sql");
    ensure(file.contains("[high L002]") && file.contains("ecliptra:txmode none"), file.clone())?;

    std::fs::remove_file(p.path().join("migrations/V0002__add_orders.sql")).unwrap();
    p.write_config("\n[migrations]\nconcurrent_indexes = true\n");
    let out = p.cmd().args(["migrate", "new", "add_orders"]).output().unwrap();
    ensure(out.status.success(), stderr(&out))?;
    ensure(!stderr(&out).contains("tip:"), stderr(&out))?;
    ensure(p.migration_files().len() == 3, format!("{:?}", p.migration_files()))?;
    Ok(())
}

fn new_with_only_index_builds_writes_one_concurrent_file(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.migration("V0001__users.sql", USERS);
    p.schema(&format!("{USERS}CREATE INDEX users_name_idx ON users (name);\n"));
    let out = p.cmd().args(["migrate", "new", "name_index", "--concurrent-indexes"]).output().unwrap();
    ensure(out.status.success(), stderr(&out))?;
    ensure(
        p.migration_files() == ["V0001__users.sql", "V0002__name_index.sql"],
        format!("{:?}", p.migration_files()),
    )?;
    let file = p.read_migration("V0002__name_index.sql");
    ensure(file.starts_with("-- ecliptra:txmode none\n-- ecliptra migration 2: name_index\n"), file.clone())?;
    let out = apply(&p, &[]);
    ensure(out.status.success(), stderr(&out))?;
    ensure(indexes(&p) == ["users_name_idx valid"], format!("{:?}", indexes(&p)))?;
    Ok(())
}

fn new_empty_txmode_none(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.cmd().args(["migrate", "new", "indexes", "--empty", "--txmode", "none"]).assert().success();
    let file = p.read_migration("V0001__indexes.sql");
    ensure(file.starts_with("-- ecliptra:txmode none\n"), file.clone())?;
    // Valid while still empty.
    p.cmd().args(["migrate", "status"]).assert().success().stdout(predicate::str::contains("pending"));
    p.cmd().args(["migrate", "new", "x", "--txmode", "none"]).assert().failure();
    p.cmd().args(["migrate", "new", "x", "--empty", "--concurrent-indexes"]).assert().failure();
    Ok(())
}

fn phases(p: &Project) -> Vec<String> {
    p.query_strings("SELECT phase FROM ecliptra.schema_history ORDER BY id")
}

fn declarative_base(p: &Project, rows: &str) -> Result<(), Failed> {
    p.schema(USERS);
    p.cmd().args(["apply", "--yes"]).assert().success();
    p.exec(&format!("INSERT INTO users VALUES {rows}"));
    Ok(())
}

fn apply_builds_indexes_after_the_transaction(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    declarative_base(&p, "(1, 'a@x', 'a'), (2, 'b@x', 'b')")?;
    p.schema(&format!(
        "{}\nCREATE INDEX users_name_idx ON users (name);\n",
        USERS.replace("name text", "name text, age int")
    ));

    p.cmd()
        .args(["plan", "--concurrent-indexes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("add column public.users.age"))
        .stdout(predicate::str::contains("after the transaction commits, without a transaction"))
        .stdout(predicate::str::contains("CREATE INDEX CONCURRENTLY users_name_idx ON public.users"))
        .stdout(predicate::str::contains("L002").not());
    p.cmd().args(["plan", "--concurrent-indexes", "--format", "sql"]).assert().success().stdout(
        predicate::str::contains(
            "-- after the transaction has committed, outside a transaction:\nCREATE INDEX CONCURRENTLY",
        ),
    );
    // Without the option, the same change is a plain, blocking build.
    p.cmd().arg("plan").assert().success().stdout(predicate::str::contains("[high L002]"));

    let out = p.cmd().args(["apply", "--yes", "--concurrent-indexes"]).output().unwrap();
    ensure(out.status.success(), stderr(&out))?;
    ensure(phases(&p) == ["transaction", "transaction", "concurrent"], format!("{:?}", phases(&p)))?;
    ensure(indexes(&p) == ["users_name_idx valid"], format!("{:?}", indexes(&p)))?;
    p.cmd().arg("check").assert().success();
    p.cmd().args(["check", "--concurrent-indexes"]).assert().success();
    Ok(())
}

fn apply_failure_in_the_concurrent_phase_converges(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    declarative_base(&p, "(1, 'dup@x', 'a'), (2, 'dup@x', 'b')")?;
    p.schema(&format!(
        "{}\nCREATE UNIQUE INDEX users_email_key ON users (email);\n",
        USERS.replace("name text", "name text, age int")
    ));
    let out = p.cmd().args(["apply", "--yes", "--concurrent-indexes"]).output().unwrap();
    let err = stderr(&out);
    ensure(!out.status.success(), "the unique build should fail on duplicates")?;
    ensure(err.contains("users_email_key the failed build left behind was dropped"), err.clone())?;
    ensure(err.contains("transactional part of the plan is committed"), err.clone())?;
    // The transactional part stays, the history says so, and no invalid index is left.
    ensure(
        p.query_strings("SELECT count(*)::text FROM information_schema.columns WHERE table_name = 'users' AND column_name = 'age'") == ["1"],
        "the column should have been added",
    )?;
    ensure(phases(&p) == ["transaction", "transaction"], format!("{:?}", phases(&p)))?;
    ensure(indexes(&p).is_empty(), format!("{:?}", indexes(&p)))?;

    p.exec("DELETE FROM users WHERE id = 2");
    p.cmd()
        .args(["plan", "--concurrent-indexes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1 change(s)"))
        .stdout(predicate::str::contains("CREATE UNIQUE INDEX CONCURRENTLY users_email_key"));
    let out = p.cmd().args(["apply", "--yes", "--concurrent-indexes"]).output().unwrap();
    ensure(out.status.success(), stderr(&out))?;
    ensure(phases(&p) == ["transaction", "transaction", "concurrent"], format!("{:?}", phases(&p)))?;
    p.cmd().arg("check").assert().success();
    Ok(())
}

fn apply_rebuilds_invalid_indexes_concurrently(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.write_config("\n[apply]\nconcurrent_indexes = true\n");
    let desired = format!("{USERS}CREATE UNIQUE INDEX users_email_key ON users (email);\n");
    p.schema(&desired);
    p.cmd().args(["apply", "--yes"]).assert().success();
    p.exec("DROP INDEX users_email_key; INSERT INTO users VALUES (1, 'dup@x', 'a'), (2, 'dup@x', 'b')");
    ensure(
        p.try_exec("CREATE UNIQUE INDEX CONCURRENTLY users_email_key ON public.users (email)").is_err(),
        "the hand-run build should fail",
    )?;
    ensure(indexes(&p) == ["users_email_key invalid"], format!("{:?}", indexes(&p)))?;
    p.exec("DELETE FROM users WHERE id = 2");

    let out = p.cmd().arg("plan").output().unwrap();
    let plan = stdout(&out);
    let header = plan.find("after the transaction commits").ok_or(plan.clone())?;
    let drop = plan.find("DROP INDEX CONCURRENTLY IF EXISTS public.users_email_key").ok_or(plan.clone())?;
    let create = plan.find("CREATE UNIQUE INDEX CONCURRENTLY users_email_key").ok_or(plan.clone())?;
    ensure(header < drop && drop < create, plan.clone())?;
    ensure(plan.contains("L009 invalid-index") && !plan.contains("L002"), plan.clone())?;

    let out = p.cmd().args(["apply", "--yes"]).output().unwrap();
    ensure(out.status.success(), stderr(&out))?;
    ensure(indexes(&p) == ["users_email_key valid"], format!("{:?}", indexes(&p)))?;
    p.cmd().arg("check").assert().success();
    Ok(())
}

/// Holds the ecliptra advisory lock on a separate connection until the returned sender is
/// used or dropped.
fn hold_ecliptra_lock(p: &Project) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (locked, is_locked) = std::sync::mpsc::channel::<()>();
    let url = p.url.clone();
    let holder = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let (client, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await.unwrap();
            tokio::spawn(conn);
            client.batch_execute("SELECT pg_advisory_lock(7305802220639122017)").await.unwrap();
            locked.send(()).unwrap();
            let _ = released.recv();
            client.batch_execute("SELECT pg_advisory_unlock(7305802220639122017)").await.unwrap();
        })
    });
    is_locked.recv().unwrap();
    (release, holder)
}

/// Another ecliptra run queued for the lock while an index is built concurrently must not
/// hold a snapshot: the build waits for every older snapshot, Postgres sees a deadlock and
/// cancels the build.
fn waiting_for_the_lock_does_not_cancel_the_build(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.write_config("[apply]\nlock_timeout = \"60s\"\nconcurrent_lock_timeout = \"60s\"\n");
    declarative_base(&p, "(1, 'a@x', 'a'), (2, 'b@x', 'b')")?;
    p.schema(&format!("{USERS}CREATE INDEX users_name_idx ON users (name);\n"));
    // A migration-managed schema in the same database: it doesn't conflict with the
    // declarative run whichever of the two gets the lock first.
    let other = Project::new(server);
    other.write_config_with_schemas(&["other"], "[apply]\nlock_timeout = \"60s\"\n");
    other.migration("V0001__other.sql", "CREATE SCHEMA other;\nCREATE TABLE other.t (id int);\n");

    let spawn = |mut c: std::process::Command| {
        c.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap()
    };
    let (release, holder) = hold_ecliptra_lock(&p);
    let mut build = p.std_cmd();
    build.args(["apply", "--yes", "--concurrent-indexes"]);
    let build = spawn(build);
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let mut migrate = other.std_cmd();
    migrate.env("TEST_DATABASE_URL", &p.url).args(["migrate", "apply", "--yes"]);
    let migrate = spawn(migrate);
    std::thread::sleep(std::time::Duration::from_millis(1500));
    release.send(()).unwrap();
    let build = build.wait_with_output().unwrap();
    let migrate = migrate.wait_with_output().unwrap();
    holder.join().map_err(|_| "lock holder panicked")?;
    ensure(build.status.success(), format!("apply: {}", stderr(&build)))?;
    ensure(migrate.status.success(), format!("migrate apply: {}", stderr(&migrate)))?;
    ensure(indexes(&p) == ["users_name_idx valid"], format!("{:?}", indexes(&p)))?;
    ensure(p.query_strings("SELECT count(*)::text FROM other.t") == ["0"], "other.t missing")?;
    p.cmd().arg("check").assert().success();
    Ok(())
}
