# Configuration

`ecliptra` reads `./ecliptra.toml` if it exists (or the file given with `-c/--config`).
Paths in the file are relative to the file. Every key is optional, but a database URL must
come from somewhere.

```toml
[database]
# driver = "postgres"            # inferred from the URL scheme
url = "${DATABASE_URL}"          # target database
# dev_url = "postgres://…/postgres"  # server for temporary databases (default: the target server)
schemas = ["public"]             # managed schemas; everything else is ignored

[schema]
paths = ["schema"]               # files, directories (recursive, *.sql) or globs

[apply]
allow_destructive = false        # allow DROP of schemas, tables, columns, types
lock_timeout = "10s"             # ms | s | m | h; applies to table locks and the ecliptra lock
history_schema = "ecliptra"      # where the history tables live; must not be managed
# concurrent_indexes = false     # build indexes on existing tables with CONCURRENTLY after the
                                 # transaction commits (--concurrent-indexes), see how-it-works.md
# concurrent_lock_timeout = "1h" # lock wait limit for those builds; unset or "0": no limit

[analysis]                       # plan analysis, see analysis.md
mode = "warn"                    # off | warn | fail
fail_on = "high"                 # in fail mode: low | medium | high | critical
# [analysis.rules]               # per rule: "off" or a severity
# L002 = "medium"
# [[analysis.ignore]]            # silence a rule on matching objects; reason is required
# rule = "D003"
# object = "public.users.legacy_*"
# reason = "retired in RFC-12"

[migrations]                     # versioned workflow (`ecliptra migrate …`)
dir = "migrations"
version_format = "sequence"      # "sequence" (0001, 0002) or "timestamp" (YYYYMMDDHHMMSS, UTC)
# concurrent_indexes = false     # `migrate new` writes index builds on existing tables to a
                                 # separate migration with CONCURRENTLY (--concurrent-indexes)
# concurrent_lock_timeout = "1h" # lock wait limit for `-- ecliptra:txmode none` migrations;
                                 # unset or "0" waits as long as it takes
```

## Precedence

`CLI flag` > `environment variable` > `ecliptra.toml` > default.

| Flag | Env var | Config key |
|---|---|---|
| `-c, --config` | `ECLIPTRA_CONFIG` | – |
| `--url` | `ECLIPTRA_DATABASE_URL` | `database.url` |
| `--dev-url` | `ECLIPTRA_DEV_URL` | `database.dev_url` |
| `--schema` (repeatable) | – | `database.schemas` |
| `--src` (repeatable) | – | `schema.paths` |
| `--allow-destructive` (apply, plan, analyze, migrate new/apply) | – | `apply.allow_destructive` |
| `--analysis` (plan, apply, check, analyze, migrate new/apply) | `ECLIPTRA_ANALYSIS` | `analysis.mode` |
| `--fail-on` (plan, apply, check, analyze, migrate new/apply) | `ECLIPTRA_FAIL_ON` | `analysis.fail_on` |
| `--concurrent-indexes` (plan, apply, check, analyze) | – | `apply.concurrent_indexes` |
| `--concurrent-indexes` (migrate new) | – | `migrations.concurrent_indexes` |
| `-v` / `-vv` | `ECLIPTRA_LOG` (e.g. `debug`) | – |

String values may reference the environment: `${VAR}` fails if `VAR` is unset,
`${VAR:-fallback}` uses the fallback. Keep passwords out of the file this way.

## Desired schema files

- Plain SQL, run in order: each `paths` entry in turn, and within an entry the files in
  lexical order. Prefix files (`001_types.sql`, `010_users.sql`) when one depends on another.
- Write the end state (`CREATE TABLE …`), not migrations (`ALTER TABLE …`).
- Only objects in the managed `schemas` are compared. If you manage a schema other than
  `public`, the SQL must `CREATE SCHEMA` it.
- The files run in a freshly created database, so `CREATE EXTENSION` works as long as the
  extension is available on the dev server.

## The dev database

To understand the desired SQL exactly as Postgres does, `ecliptra` runs it in a temporary
database (`ecliptra_dev_<pid>_<nonce>`, created from `template0`). It reads the result back
and drops it again, also when the SQL fails. By default this happens on the target server,
so the role needs `CREATEDB`. In production, point `dev_url` at a separate disposable server
(for example a sidecar container) running the same major version.

## Connection strings and TLS

URL (`postgres://user:pass@host:5432/db?sslmode=require`) and keyword
(`host=… user=… dbname=…`) forms are both accepted. `sslmode` follows libpq:

| `sslmode` | Encryption | Certificate verification |
|---|---|---|
| `disable` | no | – |
| `prefer` (default) | if the server supports it | no |
| `require` | yes | no |
| `verify-ca`, `verify-full` | yes | yes: system and Mozilla roots, or `sslrootcert=/path/ca.pem` |
