#![allow(dead_code)] // shared by several test binaries, each using a subset
//! Test fixtures: a Postgres server (container or external) and per-test databases/projects.

use assert_cmd::Command;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;
use tokio_postgres::NoTls;

/// Either a testcontainers-managed Postgres or an externally provided server.
pub struct Server {
    /// URL of a maintenance database with CREATEDB rights (e.g. `postgres://…/postgres`).
    pub admin_url: String,
    _container:
        Option<testcontainers_modules::testcontainers::Container<testcontainers_modules::postgres::Postgres>>,
}

impl Server {
    /// Uses `ECLIPTRA_TEST_DATABASE_URL` if set, otherwise starts `postgres:$ECLIPTRA_TEST_PG_VERSION`
    /// (default `17-alpine`) with testcontainers.
    pub fn start() -> Self {
        if let Ok(url) = std::env::var("ECLIPTRA_TEST_DATABASE_URL") {
            return Self { admin_url: url, _container: None };
        }
        use testcontainers_modules::postgres::Postgres;
        use testcontainers_modules::testcontainers::{runners::SyncRunner, ImageExt};
        let tag = std::env::var("ECLIPTRA_TEST_PG_VERSION").unwrap_or_else(|_| "17-alpine".into());
        let container = Postgres::default()
            .with_tag(tag)
            .start()
            .expect("failed to start postgres container (is docker running?)");
        let host = container.get_host().expect("container host");
        let port = container.get_host_port_ipv4(5432).expect("container port");
        Self {
            admin_url: format!("postgres://postgres:postgres@{host}:{port}/postgres?sslmode=disable"),
            _container: Some(container),
        }
    }
}

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A fresh database plus a temporary project directory.
pub struct Project {
    pub url: String,
    pub dir: TempDir,
    admin_url: String,
    dbname: String,
}

impl Project {
    pub fn new(server: &Server) -> Self {
        let dbname =
            format!("ecliptra_test_{}_{}", std::process::id(), COUNTER.fetch_add(1, Ordering::SeqCst));
        exec(&server.admin_url, &format!("CREATE DATABASE {dbname}"));
        let url = replace_dbname(&server.admin_url, &dbname);
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("schema")).unwrap();
        let p = Self { url, dir, admin_url: server.admin_url.clone(), dbname };
        p.write_config("");
        p
    }

    /// Writes ecliptra.toml; `extra` is appended verbatim (e.g. an [apply] section).
    pub fn write_config(&self, extra: &str) {
        self.write_config_with_schemas(&["public"], extra);
    }

    pub fn write_config_with_schemas(&self, schemas: &[&str], extra: &str) {
        let schemas = schemas.iter().map(|s| format!("{s:?}")).collect::<Vec<_>>().join(", ");
        let cfg = format!(
            "[database]\nurl = \"${{TEST_DATABASE_URL}}\"\nschemas = [{schemas}]\n\n[schema]\npaths = [\"schema\"]\n{extra}"
        );
        std::fs::write(self.dir.path().join("ecliptra.toml"), cfg).unwrap();
    }

    /// Replaces the whole desired schema with a single file.
    pub fn schema(&self, sql: &str) {
        let dir = self.dir.path().join("schema");
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("schema.sql"), sql).unwrap();
    }

    /// Writes `migrations/<file_name>`.
    pub fn migration(&self, file_name: &str, sql: &str) {
        let dir = self.dir.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(file_name), sql).unwrap();
    }

    /// Sorted file names in `migrations/`.
    pub fn migration_files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.dir.path().join("migrations"))
            .map(|rd| rd.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        names.sort();
        names
    }

    pub fn read_migration(&self, file_name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join("migrations").join(file_name)).unwrap()
    }

    /// `ecliptra` in this project directory but against another database.
    pub fn cmd_on(&self, other: &Project) -> Command {
        let mut c = self.cmd();
        c.env("TEST_DATABASE_URL", &other.url);
        c
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// `ecliptra` running inside the project directory against the project database.
    pub fn cmd(&self) -> Command {
        Command::from_std(self.std_cmd())
    }

    /// A plain `std::process::Command`, for runs that are spawned and awaited later.
    pub fn std_cmd(&self) -> std::process::Command {
        let mut c = std::process::Command::new(assert_cmd::cargo::cargo_bin("ecliptra"));
        c.current_dir(self.dir.path())
            .env("TEST_DATABASE_URL", &self.url)
            .env("NO_COLOR", "1")
            .env_remove("ECLIPTRA_DATABASE_URL")
            .env_remove("ECLIPTRA_DEV_URL")
            .env_remove("ECLIPTRA_CONFIG")
            .env_remove("ECLIPTRA_ANALYSIS")
            .env_remove("ECLIPTRA_FAIL_ON");
        c
    }

    /// Runs `ecliptra` and returns its PID, which is part of its temporary dev database names.
    pub fn run_with_pid(&self, args: &[&str]) -> (u32, std::process::Output) {
        let child = self
            .std_cmd()
            .args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        (pid, child.wait_with_output().unwrap())
    }

    pub fn dev_databases_of(&self, pid: u32) -> Vec<String> {
        query_strings(
            &self.admin_url,
            &format!("SELECT datname::text FROM pg_database WHERE datname LIKE 'ecliptra\\_dev\\_{pid}\\_%'"),
        )
    }

    pub fn exec(&self, sql: &str) {
        exec(&self.url, sql);
    }

    /// Like [`Project::exec`], for SQL that is expected to fail.
    pub fn try_exec(&self, sql: &str) -> Result<(), tokio_postgres::Error> {
        try_exec(&self.url, sql)
    }

    pub fn query_strings(&self, sql: &str) -> Vec<String> {
        query_strings(&self.url, sql)
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = try_exec(&self.admin_url, &format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.dbname));
    }
}

fn replace_dbname(url: &str, dbname: &str) -> String {
    let (base, query) = url.split_once('?').map(|(b, q)| (b, Some(q))).unwrap_or((url, None));
    let base = &base[..base.rfind('/').expect("url with a database")];
    match query {
        Some(q) => format!("{base}/{dbname}?{q}"),
        None => format!("{base}/{dbname}"),
    }
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

fn try_exec(url: &str, sql: &str) -> Result<(), tokio_postgres::Error> {
    rt().block_on(async {
        let (client, conn) = tokio_postgres::connect(url, NoTls).await?;
        tokio::spawn(conn);
        client.batch_execute(sql).await
    })
}

pub fn exec(url: &str, sql: &str) {
    try_exec(url, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// Runs a query whose first column is text-castable and returns it as strings.
pub fn query_strings(url: &str, sql: &str) -> Vec<String> {
    rt().block_on(async {
        let (client, conn) = tokio_postgres::connect(url, NoTls).await.unwrap();
        tokio::spawn(conn);
        let rows = client.query(sql, &[]).await.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        rows.iter().map(|r| r.get::<_, String>(0)).collect()
    })
}

pub fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}
