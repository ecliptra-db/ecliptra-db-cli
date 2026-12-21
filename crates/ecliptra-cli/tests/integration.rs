//! End-to-end tests: the real `ecliptra` binary against a real PostgreSQL server.
//!
//! One server is shared by all tests (a container started once, or
//! `ECLIPTRA_TEST_DATABASE_URL`); every test gets its own database, so tests run in parallel.
//!
//! Run with `cargo test --test integration`. Requires Docker unless
//! `ECLIPTRA_TEST_DATABASE_URL` points at a server where the user may create databases.

mod support;

use ecliptra_core::{ApplyOptions, Driver, Error, SqlSource};
use ecliptra_postgres::PostgresDriver;
use libtest_mimic::{Arguments, Failed, Trial};
use predicates::prelude::*;
use std::sync::Arc;
use support::{stderr, stdout, Project, Server};

const BASE_SCHEMA: &str = r#"
CREATE TYPE order_status AS ENUM ('new', 'paid');

CREATE TABLE users (
    id         bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    email      text NOT NULL UNIQUE,
    name       text,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE orders (
    id       serial PRIMARY KEY,
    user_id  bigint NOT NULL REFERENCES users (id),
    status   order_status NOT NULL DEFAULT 'new',
    amount   numeric(12, 2) NOT NULL CHECK (amount >= 0),
    note     varchar(200)
);

CREATE INDEX orders_user_id_idx ON orders (user_id);
"#;

fn main() {
    let args = Arguments::from_args();
    // Listing tests must not start a container.
    if args.list {
        libtest_mimic::run(&args, tests(None)).exit();
    }
    let server = Arc::new(Server::start());
    let conclusion = libtest_mimic::run(&args, tests(Some(server.clone())));
    drop(server); // stops the container before exiting
    conclusion.exit();
}

type Case = fn(&Server) -> Result<(), Failed>;

fn tests(server: Option<Arc<Server>>) -> Vec<Trial> {
    let cases: &[(&str, Case)] = &[
        ("init_scaffolds_a_working_project", init_scaffolds_a_working_project),
        ("apply_creates_schema_and_check_reports_in_sync", apply_creates_schema_and_check_reports_in_sync),
        ("dry_run_and_plan_do_not_modify_the_database", dry_run_and_plan_do_not_modify_the_database),
        ("plan_formats", plan_formats),
        ("inspect_output_round_trips", inspect_output_round_trips),
        ("alter_existing_objects", alter_existing_objects),
        ("destructive_changes_require_opt_in", destructive_changes_require_opt_in),
        ("check_detects_drift", check_detects_drift),
        ("invalid_indexes_are_drift_and_get_rebuilt", invalid_indexes_are_drift_and_get_rebuilt),
        ("invalid_desired_sql_reports_the_file", invalid_desired_sql_reports_the_file),
        ("unsupported_changes_are_rejected", unsupported_changes_are_rejected),
        ("non_interactive_apply_requires_yes", non_interactive_apply_requires_yes),
        ("history_is_recorded", history_is_recorded),
        ("non_public_schemas", non_public_schemas),
        ("unmanaged_objects_are_reported", unmanaged_objects_are_reported),
        ("apply_rejects_a_stale_plan", apply_rejects_a_stale_plan),
        ("analysis_skips_tables_created_by_the_plan", analysis_skips_tables_created_by_the_plan),
        ("analysis_warn_and_fail_modes", analysis_warn_and_fail_modes),
        ("analysis_configuration", analysis_configuration),
        ("analysis_engine_specific_rules", analysis_engine_specific_rules),
        ("analyze_command", analyze_command),
        ("rules_command_needs_no_database", rules_command_needs_no_database),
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

fn tables(p: &Project) -> Vec<String> {
    p.query_strings(
        "SELECT table_name::text FROM information_schema.tables WHERE table_schema = 'public' ORDER BY 1",
    )
}

// ---------------------------------------------------------------------------------------

fn init_scaffolds_a_working_project(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    std::fs::remove_file(p.path().join("ecliptra.toml"))?;
    std::fs::remove_dir_all(p.path().join("schema"))?;

    p.cmd().arg("init").assert().success();
    ensure(p.path().join("ecliptra.toml").exists(), "config created")?;
    ensure(p.path().join("schema/001_init.sql").exists(), "schema created")?;
    // Running init again must not clobber files.
    p.cmd().arg("init").assert().success().stderr(predicate::str::contains("skipping"));

    p.cmd()
        .env("DATABASE_URL", &p.url)
        .arg("plan")
        .assert()
        .success()
        .stdout(predicate::str::contains("+ create table public.users"));
    p.cmd().env("DATABASE_URL", &p.url).args(["apply", "--yes"]).assert().success();
    ensure(tables(&p) == ["users"], "users table created")
}

fn apply_creates_schema_and_check_reports_in_sync(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.schema(BASE_SCHEMA);

    p.cmd().arg("check").assert().code(2);
    p.cmd()
        .args(["apply", "--yes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("create enum public.order_status"))
        .stderr(predicate::str::contains("applied"));
    ensure(tables(&p) == ["orders", "users"], "tables created")?;

    p.cmd().arg("check").assert().success().stdout(predicate::str::contains("in sync"));
    p.cmd().args(["apply", "--yes"]).assert().success().stdout(predicate::str::contains("No changes"));

    // The created objects actually work.
    p.exec(
        "INSERT INTO users (email) VALUES ('a@example.com');
            INSERT INTO orders (user_id, amount) SELECT id, 10 FROM users;",
    );
    let status = p.query_strings("SELECT status::text FROM orders");
    ensure(status == ["new"], format!("enum default applied, got {status:?}"))
}

fn dry_run_and_plan_do_not_modify_the_database(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.schema(BASE_SCHEMA);

    let (pid, out) = p.run_with_pid(&["apply", "--dry-run"]);
    ensure(out.status.success(), stderr(&out))?;
    ensure(stdout(&out).contains("CREATE TABLE public.users"), stdout(&out))?;
    p.cmd().arg("plan").assert().success();
    ensure(tables(&p).is_empty(), "dry run must not create tables")?;
    ensure(p.dev_databases_of(pid).is_empty(), "temporary dev database left behind")
}

fn plan_formats(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.schema(BASE_SCHEMA);

    let out = p.cmd().args(["plan", "--format", "json"]).output()?;
    ensure(out.status.success(), stderr(&out))?;
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    ensure(json["changes"].as_u64() == Some(5), format!("5 changes expected: {json:#}"))?;
    ensure(json["destructive"] == 0, "nothing destructive")?;
    ensure(json["steps"][0]["change"]["kind"] == "create_enum", format!("{json:#}"))?;

    let out = p.cmd().args(["plan", "--format", "sql"]).output()?;
    let sql = stdout(&out);
    ensure(sql.starts_with("-- ecliptra plan "), sql.clone())?;
    // The SQL output is directly executable.
    p.exec(&sql);
    p.cmd().arg("check").assert().success();

    p.cmd().args(["plan", "--exit-code"]).assert().code(0);
    p.exec("DROP INDEX orders_user_id_idx");
    p.cmd().args(["plan", "--exit-code"]).assert().code(2);
    Ok(())
}

fn inspect_output_round_trips(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.schema(BASE_SCHEMA);
    p.cmd().args(["apply", "--yes"]).assert().success();

    let out = p.cmd().arg("inspect").output()?;
    ensure(out.status.success(), stderr(&out))?;
    let dump = stdout(&out);
    ensure(dump.contains("CREATE TYPE public.order_status AS ENUM ('new', 'paid');"), dump.clone())?;
    ensure(dump.contains("id serial NOT NULL"), dump.clone())?;

    // The dump, used as the desired schema, describes exactly the current database.
    p.schema(&dump);
    p.cmd().arg("check").assert().success();

    let out = p.cmd().args(["inspect", "--format", "json"]).output()?;
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    ensure(
        json["schemas"]["public"]["tables"]["users"]["columns"][0]["identity"] == "Always",
        format!("{json:#}"),
    )
}

fn alter_existing_objects(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.schema(BASE_SCHEMA);
    p.cmd().args(["apply", "--yes"]).assert().success();
    p.exec("INSERT INTO users (email, name) VALUES ('a@example.com', 'A')");

    let changed = BASE_SCHEMA
        .replace("('new', 'paid')", "('new', 'paid', 'shipped')")
        .replace(
            "name       text,",
            "name       varchar(100) NOT NULL DEFAULT '',\n    active boolean NOT NULL DEFAULT true,",
        )
        .replace("REFERENCES users (id)", "REFERENCES users (id) ON DELETE CASCADE")
        .replace("note     varchar(200)", "note     text")
        .replace(
            "orders (user_id);",
            "orders (user_id, status);\nCREATE INDEX users_created_at_idx ON users (created_at);",
        );
    p.schema(&changed);

    let out = p.cmd().arg("plan").output()?;
    let plan = stdout(&out);
    for expected in [
        "drop constraint orders_user_id_fkey on public.orders",
        "drop index orders_user_id_idx on public.orders",
        "add value 'shipped' to enum public.order_status",
        "ALTER TYPE public.order_status ADD VALUE 'shipped' AFTER 'paid'",
        "change type of public.users.name from text to character varying(100)",
        "set public.users.name NOT NULL",
        "add column public.users.active",
        "change type of public.orders.note from character varying(200) to text",
        "create index users_created_at_idx on public.users",
        "add constraint orders_user_id_fkey on public.orders",
    ] {
        ensure(plan.contains(expected), format!("plan is missing {expected:?}:\n{plan}"))?;
    }
    ensure(!plan.contains("destructive"), format!("nothing destructive expected:\n{plan}"))?;

    p.cmd().args(["apply", "--yes"]).assert().success();
    p.cmd().arg("check").assert().success();
    let active = p.query_strings("SELECT active::text FROM users");
    ensure(active == ["true"], format!("existing rows get the default: {active:?}"))
}

fn destructive_changes_require_opt_in(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.schema(BASE_SCHEMA);
    p.cmd().args(["apply", "--yes"]).assert().success();

    let start = BASE_SCHEMA.find("CREATE TABLE users").unwrap();
    let end = BASE_SCHEMA.find("CREATE TABLE orders").unwrap();
    let without_orders = BASE_SCHEMA[start..end].replace("    name       text,\n", "");
    p.schema(&without_orders);

    p.cmd()
        .arg("plan")
        .assert()
        .success()
        .stdout(predicate::str::contains("- drop table public.orders  [destructive]"))
        .stdout(predicate::str::contains("- drop column public.users.name  [destructive]"))
        .stdout(predicate::str::contains("- drop enum public.order_status  [destructive]"));
    p.cmd()
        .args(["apply", "--yes"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--allow-destructive"));
    ensure(tables(&p) == ["orders", "users"], "nothing dropped without opt-in")?;

    p.cmd().args(["apply", "--yes", "--allow-destructive"]).assert().success();
    ensure(tables(&p) == ["users"], "orders dropped")?;
    p.cmd().arg("check").assert().success();

    // The opt-in can also come from the config file.
    p.schema("CREATE TABLE users (id bigint);");
    p.write_config("[apply]\nallow_destructive = true\n");
    p.cmd().args(["apply", "--yes"]).assert().success();
    p.cmd().arg("check").assert().success();
    Ok(())
}

fn check_detects_drift(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.schema(BASE_SCHEMA);
    p.cmd().args(["apply", "--yes"]).assert().success();

    p.exec("ALTER TABLE users ADD COLUMN hotfix text; DROP INDEX orders_user_id_idx");
    p.cmd()
        .arg("check")
        .assert()
        .code(2)
        .stdout(predicate::str::contains("drop column public.users.hotfix"))
        .stdout(predicate::str::contains("create index orders_user_id_idx"));
    Ok(())
}

/// A failed CREATE INDEX CONCURRENTLY leaves an invalid index with the desired definition.
/// It must not count as in sync.
fn invalid_indexes_are_drift_and_get_rebuilt(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.schema(
        "CREATE TABLE accounts (id int PRIMARY KEY, email text);
         CREATE UNIQUE INDEX accounts_email_idx ON accounts (email);",
    );
    p.cmd().args(["apply", "--yes"]).assert().success();

    p.exec("DROP INDEX accounts_email_idx; INSERT INTO accounts VALUES (1, 'a@x'), (2, 'a@x')");
    let failed = p.try_exec("CREATE UNIQUE INDEX CONCURRENTLY accounts_email_idx ON public.accounts (email)");
    ensure(failed.is_err(), "the concurrent unique build should fail on duplicates")?;
    let valid = || {
        p.query_strings(
            "SELECT indisvalid::text FROM pg_index WHERE indexrelid = 'public.accounts_email_idx'::regclass",
        )
    };
    ensure(valid() == ["false"], format!("expected an invalid index, got {:?}", valid()))?;

    p.cmd()
        .arg("check")
        .assert()
        .code(2)
        .stdout(predicate::str::contains("drop invalid index accounts_email_idx on public.accounts"))
        .stdout(predicate::str::contains("create index accounts_email_idx on public.accounts"))
        .stdout(predicate::str::contains("L009 invalid-index"))
        .stdout(predicate::str::contains("L008").not());

    p.exec("DELETE FROM accounts WHERE id = 2");
    p.cmd().args(["apply", "--yes"]).assert().success();
    ensure(valid() == ["true"], format!("expected a valid index after apply, got {:?}", valid()))?;
    p.cmd().arg("check").assert().success();
    Ok(())
}

fn invalid_desired_sql_reports_the_file(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    std::fs::write(p.path().join("schema/01_ok.sql"), "CREATE TABLE a (id int);")?;
    std::fs::write(p.path().join("schema/02_broken.sql"), "CREATE TABLE b (id intt);")?;
    let (pid, out) = p.run_with_pid(&["plan"]);
    ensure(!out.status.success(), "plan must fail")?;
    ensure(stderr(&out).contains("02_broken.sql"), stderr(&out))?;
    ensure(stderr(&out).contains("type \"intt\" does not exist"), stderr(&out))?;
    ensure(p.dev_databases_of(pid).is_empty(), "temporary dev database left behind")
}

fn unsupported_changes_are_rejected(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.schema(BASE_SCHEMA);
    p.cmd().args(["apply", "--yes"]).assert().success();
    p.schema(&BASE_SCHEMA.replace("('new', 'paid')", "('paid', 'new')"));
    p.cmd().arg("plan").assert().failure().stderr(predicate::str::contains("values can only be added"));
    Ok(())
}

fn non_interactive_apply_requires_yes(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.schema(BASE_SCHEMA);
    p.cmd().arg("apply").assert().failure().stderr(predicate::str::contains("--yes"));
    ensure(tables(&p).is_empty(), "nothing applied")
}

fn history_is_recorded(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.schema(BASE_SCHEMA);
    p.cmd().args(["apply", "--yes"]).assert().success();
    p.cmd().args(["apply", "--yes"]).assert().success(); // no-op: not recorded

    let rows = p.query_strings(
        "SELECT applied_by || ' ' || array_length(statements, 1) FROM ecliptra.schema_history ORDER BY id",
    );
    ensure(rows.len() == 1, format!("one history row expected: {rows:?}"))?;
    ensure(rows[0].starts_with("ecliptra-cli/") && rows[0].ends_with(" 5"), format!("{rows:?}"))?;
    // The history schema itself is never part of the managed schema.
    p.cmd().arg("check").assert().success();
    Ok(())
}

fn non_public_schemas(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.write_config_with_schemas(&["app", "audit"], "");
    p.schema(
        "CREATE SCHEMA app;
         CREATE SCHEMA audit;
         CREATE TABLE app.\"Accounts\" (id int PRIMARY KEY, \"order\" int);
         CREATE TABLE audit.log (id int, account_id int REFERENCES app.\"Accounts\" (id));
         CREATE TABLE public.ignored (id int);",
    );
    p.cmd()
        .args(["apply", "--yes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("CREATE TABLE app.\"Accounts\""));
    p.cmd().arg("check").assert().success();
    ensure(tables(&p).is_empty(), "public is not managed")?;
    let out = p.cmd().arg("inspect").output()?;
    ensure(stdout(&out).contains("CREATE SCHEMA IF NOT EXISTS audit;"), stdout(&out))
}

fn unmanaged_objects_are_reported(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.schema("CREATE TABLE t (id int); CREATE VIEW v AS SELECT id FROM t;");
    p.cmd().arg("plan").assert().success().stderr(predicate::str::contains("view public.v is not managed"));
    Ok(())
}

/// Library-level: the plan is re-computed under the lock and must match the reviewed one.
fn apply_rejects_a_stale_plan(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    let rt = tokio::runtime::Runtime::new()?;
    let driver = PostgresDriver::new(&p.url, None)?;
    let schemas = vec!["public".to_string()];
    let sources = [SqlSource { name: "inline".into(), sql: "CREATE TABLE t (id int, v text);".into() }];
    let (desired, reviewed) = rt.block_on(async {
        let desired = driver.load_desired(&sources, &schemas).await?;
        let reviewed = driver.plan(&desired, &schemas).await?;
        Ok::<_, Error>((desired, reviewed))
    })?;

    p.exec("CREATE TABLE t (id int)"); // someone else changes the database meanwhile

    rt.block_on(async {
        let err = driver
            .apply(&desired, &schemas, Some(&reviewed.fingerprint()), &ApplyOptions::default())
            .await
            .unwrap_err();
        ensure(matches!(err, Error::PlanChanged { .. }), format!("{err}"))?;

        let fresh = driver.plan(&desired, &schemas).await?;
        driver.apply(&desired, &schemas, Some(&fresh.fingerprint()), &ApplyOptions::default()).await?;
        ensure(driver.plan(&desired, &schemas).await?.is_empty(), "converged")
    })
}

// ---------------------------------------------------------------------------------------
// Plan analysis

/// BASE_SCHEMA with a dropped column, a new NOT NULL constraint and a new index on existing tables.
fn risky_change() -> String {
    BASE_SCHEMA
        .replace("    name       text,\n", "")
        .replace("note     varchar(200)", "note     varchar(200) NOT NULL")
        .replace(
            "orders (user_id);",
            "orders (user_id);\nCREATE INDEX users_created_at_idx ON users (created_at);",
        )
}

fn analysis_skips_tables_created_by_the_plan(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.schema(BASE_SCHEMA);
    // Everything is new: indexes, constraints and NOT NULL columns on empty tables are fine.
    let out = p.cmd().args(["apply", "--yes", "--analysis", "fail", "--fail-on", "low"]).output()?;
    ensure(out.status.success(), format!("{}\n{}", stdout(&out), stderr(&out)))?;
    ensure(stdout(&out).contains("Analysis: no issues found"), stdout(&out))
}

fn analysis_warn_and_fail_modes(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.schema(BASE_SCHEMA);
    p.cmd().args(["apply", "--yes"]).assert().success();
    p.exec("INSERT INTO users (email, name) VALUES ('a@example.com', 'A')");
    p.schema(&risky_change());

    // warn (default): findings are printed, exit codes unchanged.
    p.cmd()
        .arg("plan")
        .assert()
        .success()
        .stdout(predicate::str::contains("- drop column public.users.name  [destructive]  [critical D003]"))
        .stdout(predicate::str::contains("[high L003]"))
        .stdout(predicate::str::contains("Analysis: 3 issue(s): 1 critical, 2 high  (mode: warn)"))
        .stdout(predicate::str::contains("L002 non-concurrent-index  public.users.users_created_at_idx"));
    p.cmd().args(["plan", "--exit-code"]).assert().code(2);

    // fail: exit 3, which wins over 2.
    p.cmd()
        .args(["plan", "--analysis", "fail", "--exit-code"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("analysis failed: 3 issue(s) at or above 'high'"));
    p.cmd().arg("check").env("ECLIPTRA_ANALYSIS", "fail").assert().code(3);
    p.cmd().arg("check").assert().code(2);

    // The threshold decides; --allow-destructive covers the drop.
    p.cmd().args(["plan", "--analysis", "fail", "--fail-on", "critical"]).assert().code(3);
    p.cmd()
        .args(["plan", "--analysis", "fail", "--fail-on", "critical", "--allow-destructive"])
        .assert()
        .success()
        .stdout(predicate::str::contains("public.users.name  (step 2)  (allowed)"));

    // JSON carries the findings.
    let out = p.cmd().args(["plan", "--format", "json", "--analysis", "fail"]).output()?;
    ensure(out.status.code() == Some(3), stderr(&out))?;
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let a = &json["analysis"];
    ensure(a["failed"] == true && a["max_severity"] == "critical", format!("{a:#}"))?;
    ensure(a["counts"]["high"] == 2, format!("{a:#}"))?;
    let rules: Vec<&str> =
        a["findings"].as_array().unwrap().iter().map(|f| f["rule"].as_str().unwrap()).collect();
    ensure(rules == ["D003", "L003", "L002"], format!("{rules:?}"))?;
    let out = p.cmd().args(["plan", "--format", "json", "--analysis", "off"]).output()?;
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    ensure(json["analysis"].is_null(), format!("{json:#}"))?;

    // SQL output stays executable: findings go to stderr.
    let out = p.cmd().args(["plan", "--format", "sql"]).output()?;
    ensure(!stdout(&out).contains("D003"), stdout(&out))?;
    ensure(stderr(&out).contains("-- [critical D003] drop-column public.users.name"), stderr(&out))?;

    // apply stops before doing anything.
    p.cmd().args(["apply", "--yes", "--allow-destructive", "--analysis", "fail"]).assert().code(3);
    let cols = p.query_strings(
        "SELECT column_name::text FROM information_schema.columns WHERE table_name = 'users' AND column_name = 'name'",
    );
    ensure(cols == ["name"], "apply must not run when the analysis fails")?;

    // warn mode applies as before.
    p.cmd().args(["apply", "--yes", "--allow-destructive"]).assert().success();
    p.cmd().arg("check").assert().success();
    Ok(())
}

fn analysis_configuration(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.schema(BASE_SCHEMA);
    p.cmd().args(["apply", "--yes"]).assert().success();
    p.schema(&risky_change());

    p.write_config("[analysis]\nmode = \"fail\"\n");
    p.cmd().arg("plan").assert().code(3);
    // The flag wins over the file.
    p.cmd().args(["plan", "--analysis", "warn"]).assert().success();

    p.write_config(
        r#"
[analysis]
mode = "fail"
fail_on = "medium"

[analysis.rules]
L002 = "off"
l003 = "low"

[[analysis.ignore]]
rule = "D003"
object = "public.users.na*"
reason = "replaced by display_name"
"#,
    );
    let out = p.cmd().arg("plan").output()?;
    ensure(out.status.success(), format!("{}\n{}", stdout(&out), stderr(&out)))?;
    let text = stdout(&out);
    ensure(text.contains("Analysis: 1 issue(s): 1 low  (mode: fail, fail-on: medium)"), text.clone())?;
    ensure(!text.contains("D003") && !text.contains("L002"), text.clone())?;

    p.write_config("[analysis.rules]\nL999 = \"off\"\n");
    p.cmd()
        .arg("plan")
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("unknown analysis rule \"L999\""));
    p.write_config("[[analysis.ignore]]\nrule = \"D003\"\nobject = \"*\"\n");
    p.cmd().arg("plan").assert().code(1).stderr(predicate::str::contains("reason"));
    Ok(())
}

fn analysis_engine_specific_rules(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.schema(BASE_SCHEMA);
    p.cmd().args(["apply", "--yes"]).assert().success();

    let changed = BASE_SCHEMA
        // Postgres can't use a new enum value in the transaction that adds it.
        .replace("('new', 'paid')", "('new', 'paid', 'shipped')")
        .replace("DEFAULT 'new'", "DEFAULT 'shipped'")
        // Lossy and rewriting; widening to text is neither.
        .replace("amount   numeric(12, 2)", "amount   numeric(12, 0)")
        .replace("note     varchar(200)", "note     text")
        // A volatile default rewrites the table; a constant one doesn't.
        .replace(
            "created_at timestamptz NOT NULL DEFAULT now()",
            "created_at timestamptz NOT NULL DEFAULT now(),\n    token uuid DEFAULT gen_random_uuid(),\n    active boolean DEFAULT true",
        )
        // A new table without a primary key, with an unindexed foreign key.
        + "\nCREATE TABLE audit (msg text, user_id bigint REFERENCES users (id));\n";
    p.schema(&changed);

    let out = p.cmd().args(["plan", "--format", "json"]).output()?;
    ensure(out.status.success(), stderr(&out))?;
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let mut found: Vec<String> = json["analysis"]["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| format!("{} {}", f["rule"].as_str().unwrap(), f["object"].as_str().unwrap()))
        .collect();
    found.sort();
    let expected = [
        "C004 public.order_status",
        "D005 public.orders.amount",
        "L001 public.orders.amount",
        "L006 public.users.token",
        "P001 public.audit.audit_user_id_fkey",
        "P002 public.audit",
    ];
    ensure(found == expected, format!("expected {expected:?}, got {found:?}"))?;

    // C004 is right: applying this plan fails in Postgres.
    p.cmd()
        .args(["apply", "--yes"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unsafe use of new value"));
    Ok(())
}

fn analyze_command(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.schema(BASE_SCHEMA);
    p.cmd().args(["apply", "--yes"]).assert().success();
    p.cmd().arg("analyze").assert().success().stdout(predicate::str::contains("No changes"));

    p.schema(&risky_change());
    // Fails by default, even when the config says warn.
    p.write_config("[analysis]\nmode = \"warn\"\n");
    let out = p.cmd().arg("analyze").output()?;
    ensure(out.status.code() == Some(3), format!("{}\n{}", stdout(&out), stderr(&out)))?;
    let text = stdout(&out);
    ensure(text.contains("Analysis: 3 issue(s)") && text.contains("D003 drop-column"), text.clone())?;
    ensure(!text.contains("DROP COLUMN name;"), format!("analyze prints no SQL:\n{text}"))?;

    p.cmd().args(["analyze", "--analysis", "warn"]).assert().success();
    p.cmd().args(["analyze", "--fail-on", "critical", "--allow-destructive"]).assert().success();

    let out = p.cmd().args(["analyze", "--format", "json"]).output()?;
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    ensure(json["analysis"]["failed"] == true && json["changes"] == 3, format!("{json:#}"))?;
    ensure(json.get("steps").is_none(), "analyze JSON has no steps")
}

fn rules_command_needs_no_database(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.write_config("[analysis]\nmode = \"fail\"\nfail_on = \"medium\"\n[analysis.rules]\nL002 = \"off\"\nP001 = \"high\"\n");
    let out = p.cmd().arg("rules").env_remove("TEST_DATABASE_URL").output()?;
    ensure(out.status.success(), stderr(&out))?;
    let text = stdout(&out);
    ensure(text.contains("Analysis mode: fail, fail-on: medium"), text.clone())?;
    ensure(text.lines().any(|l| l.starts_with("L002") && l.contains(" off ")), text.clone())?;
    ensure(text.lines().any(|l| l.starts_with("P001") && l.contains("low       high")), text.clone())?;

    let out = p.cmd().args(["rules", "--format", "json"]).env_remove("TEST_DATABASE_URL").output()?;
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let rules = json["rules"].as_array().unwrap();
    ensure(rules.len() >= 25, format!("{} rules", rules.len()))?;
    let l002 = rules.iter().find(|r| r["id"] == "L002").unwrap();
    ensure(l002["enabled"] == false && l002["severity"].is_null(), format!("{l002:#}"))?;

    p.write_config("[analysis.rules]\nX1 = \"off\"\n");
    p.cmd().arg("rules").env_remove("TEST_DATABASE_URL").assert().code(1);
    Ok(())
}
