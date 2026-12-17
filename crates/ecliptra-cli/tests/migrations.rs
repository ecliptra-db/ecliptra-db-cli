//! End-to-end tests of the versioned workflow (`ecliptra migrate …`) against real PostgreSQL.
//! Same fixtures as `integration.rs`: one server, one database per test (or two, for
//! baseline scenarios that need an "old" and a "fresh" database).

mod support;

use libtest_mimic::{Arguments, Failed, Trial};
use predicates::prelude::*;
use std::sync::Arc;
use support::{stderr, stdout, Project, Server};

const V1: &str =
    "CREATE TABLE users (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, email text NOT NULL);\n";
const V2: &str =
    "CREATE TABLE orders (id bigint PRIMARY KEY, user_id bigint NOT NULL REFERENCES users (id));\n";
const V3: &str =
    "CREATE INDEX orders_user_id_idx ON orders (user_id);\nALTER TABLE users ADD COLUMN name text;\n";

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
        (
            "new_generates_migrations_from_the_desired_schema",
            new_generates_migrations_from_the_desired_schema,
        ),
        ("apply_status_and_checksums", apply_status_and_checksums),
        ("squash_then_rebase_existing_and_bootstrap_fresh", squash_then_rebase_existing_and_bootstrap_fresh),
        ("rebase_refuses_a_drifted_database", rebase_refuses_a_drifted_database),
        ("database_behind_a_baseline", database_behind_a_baseline),
        ("squash_refuses_to_lose_objects_or_data", squash_refuses_to_lose_objects_or_data),
        ("timestamp_versions", timestamp_versions),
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

/// `version kind execution superseded` for every history row.
fn history(p: &Project) -> Vec<String> {
    p.query_strings(
        "SELECT version || ' ' || kind || ' ' || execution || CASE WHEN superseded THEN ' superseded' ELSE '' END
         FROM ecliptra.migration_history ORDER BY id",
    )
}

fn hand_written(p: &Project) {
    p.migration("V0001__users.sql", V1);
    p.migration("V0002__orders.sql", V2);
    p.migration("V0003__index.sql", V3);
}

// ---------------------------------------------------------------------------------------

fn new_generates_migrations_from_the_desired_schema(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.schema("CREATE TABLE users (id bigint PRIMARY KEY, email text NOT NULL);");

    p.cmd().args(["migrate", "new", "init"]).assert().success();
    ensure(p.migration_files() == ["V0001__init.sql"], format!("{:?}", p.migration_files()))?;
    let v1 = p.read_migration("V0001__init.sql");
    ensure(v1.contains("CREATE TABLE public.users"), v1)?;

    // Nothing changed in the schema: no file.
    p.cmd()
        .args(["migrate", "new", "again"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No changes"));
    ensure(p.migration_files().len() == 1, "no file for an empty diff")?;

    // Hand-written migration with the next version.
    p.cmd().args(["migrate", "new", "Backfill data", "--empty"]).assert().success();
    ensure(
        p.migration_files().contains(&"V0002__backfill_data.sql".to_string()),
        format!("{:?}", p.migration_files()),
    )?;

    // The next generated migration contains only the delta, including destructive warnings.
    p.schema("CREATE TABLE users (id bigint PRIMARY KEY, name text);");
    p.cmd().args(["migrate", "new", "rename"]).assert().success();
    let v3 = p.read_migration("V0003__rename.sql");
    ensure(v3.contains("ALTER TABLE public.users ADD COLUMN name text;"), v3.clone())?;
    ensure(v3.contains("-- WARNING destructive: drop column public.users.email"), v3)?;

    p.cmd()
        .args(["migrate", "apply", "--yes"])
        .assert()
        .success()
        .stderr(predicate::str::contains("version 3: 3 executed, 0 rebased"));
    // The migrations produce exactly the desired schema.
    p.cmd().arg("check").assert().success();
    Ok(())
}

fn apply_status_and_checksums(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    hand_written(&p);

    p.cmd()
        .args(["migrate", "apply", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("version 0 -> 3"))
        .stdout(predicate::str::contains("+ execute V0001__users"));
    p.cmd().args(["migrate", "apply", "--yes", "--to", "2"]).assert().success();
    ensure(history(&p) == ["1 versioned executed", "2 versioned executed"], format!("{:?}", history(&p)))?;

    let out = p.cmd().args(["migrate", "status"]).output()?;
    let status = stdout(&out);
    ensure(status.contains("Database version: 2 (latest available: 3)"), status.clone())?;
    ensure(status.lines().any(|l| l.contains("index") && l.ends_with("pending")), status.clone())?;

    p.cmd()
        .args(["migrate", "apply", "--yes"])
        .assert()
        .success()
        .stderr(predicate::str::contains("version 3: 1 executed"));
    p.cmd()
        .args(["migrate", "apply", "--yes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No pending migrations"));

    // Editing an applied migration is detected.
    p.migration("V0002__orders.sql", &format!("{V2}-- tweak\n"));
    p.cmd()
        .args(["migrate", "apply", "--yes"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("checksum mismatch for applied migration V0002__orders"));
    p.cmd()
        .args(["migrate", "status"])
        .assert()
        .success()
        .stdout(predicate::str::contains("checksum mismatch"));

    // A failing migration rolls back and is not recorded.
    p.migration("V0002__orders.sql", V2);
    p.migration(
        "V0004__broken.sql",
        "ALTER TABLE users ADD COLUMN x int;\nALTER TABLE nope ADD COLUMN y int;\n",
    );
    p.cmd()
        .args(["migrate", "apply", "--yes"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("migration V0004__broken.sql failed"));
    let cols = p.query_strings("SELECT column_name::text FROM information_schema.columns WHERE table_name = 'users' AND column_name = 'x'");
    ensure(cols.is_empty(), "failed migration rolled back")?;
    ensure(history(&p).len() == 3, format!("{:?}", history(&p)))
}

fn squash_then_rebase_existing_and_bootstrap_fresh(server: &Server) -> Result<(), Failed> {
    let old = Project::new(server);
    let fresh = Project::new(server);
    hand_written(&old);
    old.cmd().args(["migrate", "apply", "--yes"]).assert().success();

    old.cmd()
        .args(["migrate", "squash"])
        .assert()
        .success()
        .stdout(predicate::str::contains("created"))
        .stdout(predicate::str::contains("removed V0001__users.sql"));
    ensure(old.migration_files() == ["B0003__baseline.sql"], format!("{:?}", old.migration_files()))?;
    let baseline = old.read_migration("B0003__baseline.sql");
    ensure(baseline.contains("CREATE TABLE public.orders"), baseline.clone())?;
    ensure(baseline.contains("CREATE INDEX orders_user_id_idx"), baseline)?;

    // Existing database: the baseline is verified and recorded, never executed.
    old.cmd()
        .args(["migrate", "apply", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("~ rebase onto B0003__baseline"));
    old.cmd()
        .args(["migrate", "apply", "--yes"])
        .assert()
        .success()
        .stderr(predicate::str::contains("0 executed, 1 rebased"));
    ensure(
        history(&old)
            == [
                "1 versioned executed superseded",
                "2 versioned executed superseded",
                "3 versioned executed superseded",
                "3 baseline rebased",
            ],
        format!("{:?}", history(&old)),
    )?;
    old.cmd().args(["migrate", "status"]).assert().success().stdout(predicate::str::contains("rebased"));

    // Fresh database: only the baseline runs.
    old.cmd_on(&fresh)
        .args(["migrate", "apply", "--yes"])
        .assert()
        .success()
        .stderr(predicate::str::contains("version 3: 1 executed, 0 rebased"));
    ensure(history(&fresh) == ["3 baseline executed"], format!("{:?}", history(&fresh)))?;

    // Both continue with the same new migrations and end up identical.
    old.migration("V0004__more.sql", "ALTER TABLE orders ADD COLUMN total numeric(10, 2);\n");
    old.cmd().args(["migrate", "apply", "--yes"]).assert().success();
    old.cmd_on(&fresh).args(["migrate", "apply", "--yes"]).assert().success();
    let a = stdout(&old.cmd().arg("inspect").output()?);
    let b = stdout(&old.cmd_on(&fresh).arg("inspect").output()?);
    ensure(a == b, format!("schemas differ:\n{a}\n---\n{b}"))
}

fn rebase_refuses_a_drifted_database(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    hand_written(&p);
    p.cmd().args(["migrate", "apply", "--yes"]).assert().success();
    p.cmd().args(["migrate", "squash"]).assert().success();

    p.exec("ALTER TABLE users ADD COLUMN hotfix text");
    p.cmd()
        .args(["migrate", "apply", "--yes"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot rebase onto baseline B0003__baseline"))
        .stderr(predicate::str::contains("drop column public.users.hotfix"));
    ensure(history(&p).iter().all(|h| !h.contains("baseline")), "nothing recorded")?;

    p.cmd().args(["migrate", "apply", "--yes", "--no-verify-baseline"]).assert().success();
    ensure(history(&p).last().map(String::as_str) == Some("3 baseline rebased"), format!("{:?}", history(&p)))
}

fn database_behind_a_baseline(server: &Server) -> Result<(), Failed> {
    // Squashed files removed: a database that never reached the baseline cannot continue.
    let p = Project::new(server);
    hand_written(&p);
    p.cmd().args(["migrate", "apply", "--yes", "--to", "1"]).assert().success();
    p.cmd().args(["migrate", "squash"]).assert().success();
    p.cmd()
        .args(["migrate", "apply", "--yes"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("behind baseline B0003__baseline"));

    // Squashed files kept: it catches up with the old migrations, then rebases.
    let q = Project::new(server);
    hand_written(&q);
    q.cmd().args(["migrate", "apply", "--yes", "--to", "1"]).assert().success();
    q.cmd().args(["migrate", "squash", "--keep-files"]).assert().success();
    let out = q.cmd().args(["migrate", "apply", "--yes"]).output()?;
    ensure(out.status.success(), stderr(&out))?;
    ensure(
        stdout(&out)
            .contains("+ execute V0002__orders\n  + execute V0003__index\n  ~ rebase onto B0003__baseline"),
        stdout(&out),
    )?;
    ensure(history(&q).last().map(String::as_str) == Some("3 baseline rebased"), format!("{:?}", history(&q)))
}

fn squash_refuses_to_lose_objects_or_data(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.migration("V0001__users.sql", V1);
    p.migration("V0002__seed.sql", "INSERT INTO users (email) VALUES ('admin@example.com');\n");
    p.migration("V0003__view.sql", "CREATE VIEW user_emails AS SELECT email FROM users;\n");
    p.cmd()
        .args(["migrate", "squash"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("view public.user_emails"))
        .stderr(predicate::str::contains("V0002__seed: data statement"));
    ensure(p.migration_files().len() == 3, "nothing changed")?;

    // Squash up to a version before the problems is fine.
    p.cmd().args(["migrate", "squash", "--to", "1"]).assert().success();
    ensure(
        p.migration_files() == ["B0001__baseline.sql", "V0002__seed.sql", "V0003__view.sql"],
        format!("{:?}", p.migration_files()),
    )?;
    p.cmd().args(["migrate", "squash", "--force", "--name", "snapshot"]).assert().success();
    ensure(p.migration_files() == ["B0003__snapshot.sql"], format!("{:?}", p.migration_files()))
}

fn timestamp_versions(server: &Server) -> Result<(), Failed> {
    let p = Project::new(server);
    p.write_config("[migrations]\nversion_format = \"timestamp\"\n");
    p.cmd().args(["migrate", "new", "first", "--empty"]).assert().success();
    let files = p.migration_files();
    ensure(
        files.len() == 1
            && files[0].len() == "V20261217000000__first.sql".len()
            && files[0].starts_with("V20"),
        format!("{files:?}"),
    )?;
    p.cmd().args(["migrate", "apply", "--yes"]).assert().success();
    Ok(())
}
