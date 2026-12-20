# Versioned migrations

`ecliptra apply` makes a database match `schema/` directly (declarative). `ecliptra migrate`
is the other workflow: you still author `schema/`, but changes ship as reviewed, numbered SQL
files that every database runs in the same order. Use it when you want the exact DDL in code
review, hand-written data migrations, or an audit trail per version.

Pick one workflow per database. Both use the same lock, so they never run at the same time.

```
edit schema/ ──► migrate new <name> ──► review + commit migrations/V…sql ──► migrate apply (every database)
                                                     │
                     many files later ──► migrate squash ──► B…__baseline.sql
```

## Files

| File | Meaning |
|---|---|
| `V<version>__<name>.sql` | Versioned migration. Runs once, in version order, in its own transaction. |
| `B<version>__<name>.sql` | Baseline: a snapshot of the whole schema as of `<version>` that replaces every migration up to it. |

Versions are integers. `migrate new` uses `0001, 0002, …`, or UTC timestamps
(`20261217093000`) with `version_format = "timestamp"`, which avoids number clashes between
branches. A checksum of every applied file is stored, and editing an applied migration is an
error.

## Commands

```sh
ecliptra migrate new add_orders           # generate V0004__add_orders.sql from schema/
ecliptra migrate new backfill --empty     # empty file for hand-written SQL
ecliptra migrate status                   # applied / pending / squashed, per file
ecliptra migrate apply [--dry-run] [-y] [--to 7] [--format text|sql|json] [--analysis warn|fail|off]
ecliptra migrate squash [--to 7] [--name baseline] [--keep-files] [--force]
```

**`new`** replays the existing migrations in a temporary database, diffs the result against
`schema/`, and writes the next file containing exactly that delta. Destructive statements
are marked with `-- WARNING destructive`. When there is no difference it writes nothing;
use `--empty` for a manual migration. Without a `schema/` directory it always writes an empty
file.

Both `new` and `apply` run the [plan analysis](analysis.md#versioned-migrations): `new`
writes each finding as a comment above its statement, and `apply` analyzes every pending
migration before running any. With `--analysis fail`, a finding at or above `--fail-on`
stops them (exit code 3).

**`apply`** runs pending migrations under the ecliptra advisory lock. Each migration and its
history row are committed together, so a failing migration leaves nothing behind. The plan
is recomputed under the lock and must match the one printed for confirmation.

## Squashing into a baseline

After many migrations, `migrate squash` replays everything up to `--to` (default: latest)
and writes the resulting schema as `B<version>__baseline.sql`. It then deletes the files it
replaces; they stay in git history. You don't need an extra flag at apply time, because
`migrate apply` recognizes baselines:

| Database state | What `migrate apply` does with `B<N>` |
|---|---|
| Empty | **Executes** the baseline, then only the migrations after `N`. |
| At version `≥ N` | **Rebases**: checks that the live schema equals the baseline (plus the migrations after it that the database already has), then records the baseline as `rebased` and marks the older history rows `superseded`. Nothing is executed. |
| At version `< N` and squashed files deleted | **Error.** The database needs migrations that no longer exist. Use `--keep-files` when squashing while such databases remain, or apply them from an older revision first. |
| At version `< N`, files kept (`--keep-files`) | Runs the remaining old migrations up to `N`, then rebases. |

If the live schema differs from the baseline (drift), the rebase is refused and the
differences are listed. Fix the drift, or pass `--no-verify-baseline` to record the baseline
anyway.

Squash refuses, unless you pass `--force`, when the snapshot would silently drop something:

- objects ecliptra does not manage (views, functions, triggers, …) created by migrations;
- data statements (`INSERT`, `UPDATE`, `DELETE`, `COPY`, …) in squashed migrations, such as
  seed data. Move them into a new versioned migration first.

The snapshot covers the managed `schemas` only.

## History table

`ecliptra.migration_history` (schema set by `apply.history_schema`):

| Column | |
|---|---|
| `version`, `name`, `kind` | `kind` is `versioned` or `baseline` |
| `checksum` | SHA-256 of the file (line endings normalized) |
| `execution` | `executed`, or `rebased` (baseline recorded without running) |
| `superseded` | `true` for rows replaced by a later baseline |
| `applied_at`, `applied_by`, `db_user`, `tool_version`, `duration_ms` | audit |

The database version is the highest non-superseded `version`.

## Limitations

- Each migration runs in one transaction, so statements that can't run in a transaction
  (`CREATE INDEX CONCURRENTLY`, `VACUUM`) aren't supported in migration files yet.
- No down migrations. Roll forward with a new migration.
- Out-of-order migrations (a new file with a version below the database version) are
  rejected.
