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
ecliptra migrate new indexes --concurrent-indexes   # index builds on existing tables go into a
                                          # second file, built with CONCURRENTLY
ecliptra migrate new idx --empty --txmode none      # empty file for hand-written concurrent builds
ecliptra migrate status                   # applied / pending / squashed, per file
ecliptra migrate apply [--dry-run] [-y] [--to 7] [--format text|sql|json] [--analysis warn|fail|off]
ecliptra migrate squash [--to 7] [--name baseline] [--keep-files] [--force]
ecliptra migrate resolve 7 --rolled-back  # abandon a partly applied txmode none migration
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

## Building indexes concurrently

`CREATE INDEX CONCURRENTLY` doesn't block writes, but it can't run in a transaction. To ship
it as a migration, put it in a file of its own that starts with this comment:

```sql
-- ecliptra:txmode none

SET maintenance_work_mem = '1GB';
CREATE UNIQUE INDEX CONCURRENTLY users_email_key ON public.users (lower(email));
CREATE INDEX CONCURRENTLY orders_created_at_idx ON public.orders (created_at);
```

Each statement then runs on its own. The comment must come before the first statement; a
misspelled `-- ecliptra:` comment is an error.

**Generating it.** `migrate new --concurrent-indexes` (or `concurrent_indexes = true` under
`[migrations]`) writes the plan as two files:

```console
$ ecliptra migrate new add_orders --concurrent-indexes
created migrations/V0004__add_orders.sql           # everything else, in one transaction
created migrations/V0005__add_orders_indexes.sql   # -- ecliptra:txmode none + CREATE INDEX CONCURRENTLY
```

Only index builds on tables that already exist move to the second file. These stay in the
first:

- indexes on tables created in the same migration (they're empty, so a plain build is fast);
- an index re-created under the same name because its definition changed (a concurrent build
  can't reuse a name that still exists; L008 explains the alternative);
- a unique index on a table that a new foreign key references, because the key may need it.

If only index builds change, a single `txmode none` file is written. Without the flag,
`migrate new` prints a tip when some index builds could move.

**What such a file may contain.** Only statements ecliptra can resume and check:

- `CREATE [UNIQUE] INDEX CONCURRENTLY <name> ON <schema>.<table> …`, with a name and a
  schema-qualified table, on a table in the managed schemas, and without `IF NOT EXISTS`;
- `DROP INDEX CONCURRENTLY [IF EXISTS] <schema>.<name>`, one index per statement;
- `SET` of `maintenance_work_mem`, `max_parallel_maintenance_workers`, `statement_timeout`
  or `lock_timeout`. They last until the end of the file.

Anything else in that file, or `CONCURRENTLY` in a regular migration, is rejected when the
directory is read: `migrate status`, `migrate apply --dry-run` and `migrate apply` fail before
anything runs.

**What you can rely on.** Without a transaction, ecliptra keeps these guarantees instead:

| | |
|---|---|
| Recorded only when done | The history row is written only after every statement succeeded **and** the live indexes match what the file produces in the dev database, valid and with the same definition. |
| No half-built indexes | When a build fails (a unique index on duplicate data, a lock timeout), the invalid index it leaves is dropped right away. |
| Safe re-runs | Progress is kept in `migration_progress`. The next `migrate apply` resumes the file and checks the catalog before each statement, so nothing runs twice. An index that already exists with a different definition stops the run; ecliptra never drops what it didn't build. |
| No edits halfway | A partly applied file that has changed since is refused. |
| One run at a time | The ecliptra lock is held for the whole run, as for every migration. |

A failed run stops at that file, and later migrations wait. `migrate status` shows it as
`partial (1/2 statements, last error: …)` and `migrate apply --dry-run` shows where it will
resume. Fix the cause (for example the duplicate rows) and run `migrate apply` again.

If the file itself is wrong, roll it back first:

```sh
ecliptra migrate resolve 7 --rolled-back
```

This drops the indexes the file already built, forgets its progress, and lets the corrected
file run from the start. Indexes it dropped are not restored.

**Waiting for locks.** A concurrent build waits for transactions that started before it. It
doesn't block reads or writes meanwhile, so by default it waits as long as it takes. Set
`migrations.concurrent_lock_timeout` (for example `"1h"`) to give up instead; the run then
fails cleanly and can be retried.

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

`ecliptra.migration_progress` has one row while a `txmode none` migration is partly applied:
its version, checksum, statements, how many completed, and the last error. The row is
replaced by the history row once the migration is verified.

## Limitations

- Apart from concurrent index statements in `txmode none` files, statements that can't run
  in a transaction (`VACUUM`, `REINDEX CONCURRENTLY`) aren't supported in migration files.
- No down migrations. Roll forward with a new migration.
- Out-of-order migrations (a new file with a version below the database version) are
  rejected.
