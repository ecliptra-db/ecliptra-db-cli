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

- **Desired state, not a migration log.** Every shard converges to the same SQL definition,
  whatever state it starts from. No per-shard migration history to reconcile.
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

Edit the files in `schema/`, then run `plan` / `apply` again. To ship changes as reviewed,
numbered migration files instead, see [versioned migrations](docs/migrations.md). A larger example lives in
[`examples/basic`](examples/basic).

## Commands

| Command | What it does |
|---|---|
| `init` | Scaffold `ecliptra.toml` and `schema/`. |
| `inspect [--format sql\|json]` | Print the current schema. The SQL output can be used directly as a desired schema. |
| `plan [--format text\|sql\|json] [--exit-code]` (alias `diff`) | Dry run: show the changes needed. `--exit-code` returns 2 when there are changes. |
| `apply [--dry-run] [-y] [--allow-destructive]` | Print the plan, ask for confirmation, apply. Non-interactive runs need `--yes`. |
| `check` | CI / drift gate: exit `0` in sync, `2` drift, `1` error. |
| `migrate new\|status\|apply\|squash` | Versioned workflow: generate numbered migrations from `schema/`, apply them, squash them into a baseline. See [migrations](docs/migrations.md). |

Global flags: `-c/--config`, `--url`, `--dev-url`, `--schema` (repeatable), `--src` (repeatable), `-v`.

## Docs

- [Configuration](docs/configuration.md): `ecliptra.toml`, environment variables, TLS
- [Versioned migrations](docs/migrations.md): `migrate new/apply/status/squash`, baselines and rebasing
- [How it works](docs/how-it-works.md): planning, safety guarantees, what is managed, limitations
- [Development](docs/development.md): repository layout, tests, adding a database engine, releasing

## License

Apache-2.0
