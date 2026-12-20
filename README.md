# ecliptra

A lightweight, declarative schema management CLI for relational databases, written in Rust.
PostgreSQL today; the engine-specific parts sit behind a driver trait so other engines can be added.

You describe the schema you **want** in plain SQL files. `ecliptra` compares it with the
schema the database **has**, shows you the exact DDL it will run, and applies it in one
transaction.

```console
$ ecliptra plan
Plan 3f9c0a1d2b7e4c55: 3 change(s)

  ~ add value 'shipped' to enum public.order_status
      ALTER TYPE public.order_status ADD VALUE 'shipped' AFTER 'paid';
  + add column public.users.name
      ALTER TABLE public.users ADD COLUMN name text;
  + create index orders_user_id_created_at_idx on public.orders
      CREATE INDEX orders_user_id_created_at_idx ON public.orders USING btree (user_id, created_at DESC);
```

## Why

`ecliptra` will be the schema engine behind a Kubernetes operator that manages schemas across
a database fleet (for example sharded Postgres). That use case needs:

- **Desired state first.** Every shard converges to the same SQL definition, whatever state
  it starts from. When you want reviewed, numbered migrations instead, they're generated from
  that same definition, and old ones squash into a baseline so new shards don't replay years
  of history.
- **Safe, repeatable runs.** Applies are transactional and serialized with an advisory lock.
  The plan is recomputed under that lock and must match the one that was reviewed.
  Destructive changes need explicit opt-in.
- **A library, not only a binary.** `ecliptra-core` and `ecliptra-postgres` are plain Rust
  crates the operator embeds directly.
- **No third-party schema tool in the loop.** No JVM, no SaaS, no license gates: one static
  binary.

## Install

Grab a binary from [Releases](https://github.com/ecliptra-db/ecliptra-db-cli/releases)
(Linux static musl x86_64/arm64, macOS x86_64/arm64, Windows), use the container image
`ghcr.io/ecliptra-db/ecliptra`, or build from source:

```sh
cargo install --git https://github.com/ecliptra-db/ecliptra-db-cli ecliptra-cli
```

## Quickstart

```sh
docker compose up -d                       # local Postgres on :5432 (optional)
export DATABASE_URL=postgres://postgres:postgres@localhost:5432/postgres?sslmode=disable

ecliptra init          # writes ecliptra.toml and schema/001_init.sql
ecliptra plan          # dry run: what would change?
ecliptra apply         # show the plan, confirm, apply
ecliptra check         # exit 0 = in sync, 2 = drift
ecliptra inspect       # print the current schema as SQL
```

Edit the files in `schema/`, then run `plan` / `apply` again. A larger example lives in
[`examples/basic`](examples/basic).

## Safety analysis

Every plan is checked for changes that lose data, take long locks or can break running
applications. Findings are ranked `critical`, `high`, `medium` or `low` and printed after
the plan:

```console
$ ecliptra plan --analysis fail
...
Analysis: 2 issue(s): 1 critical, 1 high  (mode: fail, fail-on: high)

  CRITICAL  D003 drop-column  public.users.legacy_name  (step 1)
            drops column public.users.legacy_name and its data
  HIGH      L002 non-concurrent-index  public.orders.orders_created_at_idx  (step 2)
            CREATE INDEX orders_created_at_idx blocks writes to public.orders until the index is built
            hint: create it beforehand with CREATE INDEX CONCURRENTLY ...
error: analysis failed: 2 issue(s) at or above 'high'; ...
```

The default mode `warn` only prints. `fail` makes `plan`, `check` and `apply` exit with
code 3 on findings at or above `--fail-on` (default `high`). `ecliptra analyze` prints only
the findings and fails by default, for CI; `ecliptra rules` lists the rules. `migrate new`
and `migrate apply` analyze generated and hand-written migrations the same way. Every rule, its
severity and the safer manual alternative: [docs/analysis.md](docs/analysis.md).

## Versioned migrations and baselines

To ship changes as reviewed, numbered SQL files instead of applying `schema/` directly:

```sh
ecliptra migrate new add_orders     # writes migrations/V0004__add_orders.sql: the diff
                                    # between the existing migrations and schema/
ecliptra migrate new backfill --empty   # blank file for hand-written SQL
ecliptra migrate apply              # run pending migrations, one transaction each
ecliptra migrate status             # applied / pending / rebased, per file
```

**Squash.** After many migrations, collapse them into one baseline snapshot:

```console
$ ecliptra migrate squash            # everything up to the latest version
created migrations/B0042__baseline.sql
removed V0001__init.sql
...
removed V0042__add_orders.sql
```

`migrate apply` recognizes the baseline on its own, so the same files and the same command
work on every database:

- **Empty database:** runs `B0042` instead of the 42 migrations it replaces, then anything
  newer.
- **Database already at version 42 or later:** doesn't run it. It checks that the live
  schema matches the baseline, then records the baseline in its history table and marks the
  older entries as superseded (the version is rebased). Drift blocks the rebase and lists the
  differences.
- **Database still below 42:** needs the old files. Squash with `--keep-files` while such
  databases exist, and they catch up first, then rebase.

Squash refuses (unless `--force`) when the snapshot would lose views, functions, triggers or
seed data. Details: [docs/migrations.md](docs/migrations.md).

## Commands

| Command | What it does |
|---|---|
| `init` | Scaffold `ecliptra.toml` and `schema/`. |
| `inspect [--format sql\|json]` | Print the current schema. The SQL output can be used directly as a desired schema. |
| `plan [--format text\|sql\|json] [--exit-code]` (alias `diff`) | Dry run: show the changes needed. `--exit-code` returns 2 when there are changes. |
| `apply [--dry-run] [-y] [--allow-destructive]` | Print the plan, ask for confirmation, apply. Non-interactive runs need `--yes`. |
| `check` | CI / drift gate: exit `0` in sync, `2` drift, `1` error. |
| `migrate new <name> [--empty]` | Generate the next numbered migration from `schema/`, or an empty one. |
| `migrate apply [--dry-run] [-y] [--to N]` | Apply pending migrations; baselines run on empty databases and rebase existing ones. |
| `migrate status` | Applied, pending, rebased and squashed migrations. |
| `migrate squash [--to N] [--keep-files] [--force]` | Combine migrations up to N into one baseline `B<N>__baseline.sql`. |

Global flags: `-c/--config`, `--url`, `--dev-url`, `--schema` (repeatable), `--src` (repeatable), `-v`.

## Docs

- [Configuration](docs/configuration.md): `ecliptra.toml`, environment variables, TLS
- [Versioned migrations](docs/migrations.md): `migrate new/apply/status/squash`, baselines and rebasing
- [How it works](docs/how-it-works.md): planning, safety guarantees, what is managed, limitations
- [Development](docs/development.md): repository layout, tests, adding a database engine, releasing

## License

Apache-2.0
