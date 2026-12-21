# ecliptra

Declarative schema management for Postgres, in one static binary.

You write the schema you want as plain SQL. ecliptra compares it with the live database,
shows you the exact DDL and flags anything risky. Then it applies the DDL in a single
transaction.

```console
$ ecliptra plan
Plan 3f9c0a1d2b7e4c55: 3 change(s)

  ~ add value 'shipped' to enum public.order_status
      ALTER TYPE public.order_status ADD VALUE 'shipped' AFTER 'paid';
  + add column public.users.name
      ALTER TABLE public.users ADD COLUMN name text;
  + create index orders_user_id_idx on public.orders  [high L002]
      CREATE INDEX orders_user_id_idx ON public.orders USING btree (user_id);

Analysis: 1 issue(s): 1 high  (mode: warn)

  HIGH      L002 non-concurrent-index  public.orders.orders_user_id_idx  (step 3)
            CREATE INDEX orders_user_id_idx blocks writes to public.orders until the index is built
            hint: create it beforehand with CREATE INDEX CONCURRENTLY (same name and definition, outside a transaction); ecliptra then sees it as in sync
```

## Why

ecliptra is built to be the schema engine of a Kubernetes operator that keeps a whole fleet
of databases, such as Postgres shards, on one schema. That job needs:

- **Desired state.** Every database converges to the same SQL, whatever state it's in. If
  your team reviews numbered migrations instead, ecliptra generates them from the same SQL.
- **Safe runs.** Each apply takes a lock, runs in one transaction and must match the plan
  you reviewed. Drops need explicit opt-in.
- **Embeddable.** `ecliptra-core` and `ecliptra-postgres` are plain Rust crates.
- **Nothing else to run.** No JVM, no SaaS, no license server.

## Install

Prebuilt binaries are for Linux on x86_64 and arm64. On Debian and Ubuntu, install with apt:

```sh
sudo install -d /etc/apt/keyrings
sudo curl -fsSLo /etc/apt/keyrings/ecliptra.asc \
  https://github.com/ecliptra-db/ecliptra-db-cli/releases/latest/download/ecliptra.asc
echo "deb [signed-by=/etc/apt/keyrings/ecliptra.asc] https://github.com/ecliptra-db/ecliptra-db-cli/releases/latest/download/ /" |
  sudo tee /etc/apt/sources.list.d/ecliptra.list
sudo apt update && sudo apt install ecliptra
```

`apt upgrade` then picks up new releases. The repository holds only the latest one; for a
specific version, download its `.deb` or `.tar.gz` from
[Releases](https://github.com/ecliptra-db/ecliptra-db-cli/releases). The binaries are static, so
the `.tar.gz` works on any distribution.

There is also a container image, `ghcr.io/ecliptra-db/ecliptra`. On other platforms, which
aren't tested in CI, build from source:

```sh
cargo install --git https://github.com/ecliptra-db/ecliptra-db-cli ecliptra-cli
```

## Quickstart

```sh
docker compose up -d   # optional: local Postgres on :5432
export DATABASE_URL=postgres://postgres:postgres@localhost:5432/postgres?sslmode=disable

ecliptra init      # creates ecliptra.toml and schema/001_init.sql
ecliptra plan      # what would change?
ecliptra apply     # show the plan, confirm, apply
```

Edit `schema/`, then run `plan` and `apply` again. A larger example is in
[`examples/basic`](examples/basic).

## Safety analysis

Every plan is checked for changes that lose data, lock tables for a long time or can break
running applications. Each finding is ranked `critical`, `high`, `medium` or `low` and comes
with a safer alternative.

- By default (`--analysis warn`), findings are printed and nothing else happens.
- With `--analysis fail`, `plan`, `apply` and `check` exit with code 3 on any finding at or
  above `--fail-on` (default `high`).
- `ecliptra analyze` is the CI version: it prints only the findings and fails by default.

`ecliptra rules` lists every rule. The details are in [docs/analysis.md](docs/analysis.md).

Index builds like the one above don't have to block writes: with `--concurrent-indexes` (or
`apply.concurrent_indexes = true`), `apply` commits the rest first, then builds them with
`CONCURRENTLY`, cleaning up and verifying each one
([details](docs/how-it-works.md#building-indexes-concurrently)).

## Versioned migrations

If you'd rather ship reviewed, numbered SQL files than apply `schema/` directly:

```sh
ecliptra migrate new add_orders          # migrations/V0004__add_orders.sql, generated from schema/
ecliptra migrate new backfill --empty    # blank file for hand-written SQL
ecliptra migrate apply                   # run pending files, one transaction each
ecliptra migrate status
```

Index builds that mustn't block writes go in a migration that starts with
`-- ecliptra:txmode none`, written with `CREATE INDEX CONCURRENTLY`. `migrate new
--concurrent-indexes` writes it for you. ecliptra runs it statement by statement, resumes it
if it's interrupted, and records it only once the indexes check out.

After many migrations, `ecliptra migrate squash` folds them into one baseline,
`B0042__baseline.sql`. `migrate apply` handles it on its own:

- On an **empty** database, it runs the baseline instead of the 42 files.
- On a database **already at version 42**, it checks that the schema matches the baseline,
  then records the baseline without running it.
- On a database **still behind**, it needs the old files: squash with `--keep-files` until
  those databases have caught up.

More in [docs/migrations.md](docs/migrations.md).

## Commands

| Command | |
|---|---|
| `init` | Create `ecliptra.toml` and `schema/`. |
| `inspect [--format sql\|json]` | Print the live schema. The SQL output works as a desired schema. |
| `plan` (alias `diff`) | Dry run. `--format text\|sql\|json`; `--exit-code` exits 2 when there are changes. |
| `apply` | Plan, confirm, apply. `--yes` for non-interactive runs, `--dry-run`, `--allow-destructive`. |
| `check` | Drift gate: exit 0 in sync, 2 drift, 3 analysis failed. |
| `analyze` | Print only the analysis findings (fails by default). |
| `rules` | List the analysis rules and their severities. |
| `migrate new \| apply \| status \| squash \| resolve` | Versioned migrations, see above. |

`plan`, `apply`, `check`, `analyze`, `migrate new` and `migrate apply` accept
`--analysis off|warn|fail` and `--fail-on <severity>`.

Global flags: `-c/--config`, `--url`, `--dev-url`, `--schema`, `--src`, `-v`.

## Docs

- [Configuration](docs/configuration.md): `ecliptra.toml`, environment variables, TLS
- [Analysis](docs/analysis.md): rules, severities, ignores
- [Versioned migrations](docs/migrations.md): generating, applying and squashing
- [How it works](docs/how-it-works.md): planning, safety guarantees, what's managed
- [Development](docs/development.md): layout, tests, adding an engine, releasing
- Design notes: [diff analysis](docs/design/diff-analysis.md),
  [concurrent indexes](docs/design/concurrent-indexes.md)

## License

Apache-2.0
