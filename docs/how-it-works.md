# How it works

```
 schema/*.sql ──► temporary dev database ──► introspect ──► desired model ─┐
                                                                         ├─► diff ──► plan (SQL) ──► apply
 target database ───────────────────────────► introspect ──► current model ─┘
```

1. **Normalize the desired state.** The SQL files run in a throwaway database, which is
   then read back through the catalog. Postgres itself resolves types, defaults, constraint
   names and index definitions, so `ecliptra` contains no SQL parser. What you get is exactly
   what Postgres would create.
2. **Inspect the target.** The target's managed schemas are read through the same catalog
   queries, in a read-only, repeatable-read transaction.
3. **Diff.** Both sides become the same engine-agnostic model (`ecliptra-core::model`), with
   expressions as engine-normalized strings. The diff yields ordered changes: drop changed
   FKs, indexes and constraints first; then create schemas and types, create and alter tables;
   then add constraints, indexes and FKs; drop tables, types and schemas last.
4. **Render.** The driver's dialect turns each change into DDL. That is the plan you review.
5. **Apply** (see below).

## Safety guarantees

| Guarantee | How |
|---|---|
| All or nothing | The whole plan runs in a single transaction (Postgres has transactional DDL). Each versioned migration runs in its own. A `-- ecliptra:txmode none` migration runs statement by statement and is resumed, cleaned up and verified instead ([details](migrations.md#building-indexes-concurrently)). With [concurrent indexes](#building-indexes-concurrently), index builds run after the transaction. |
| One applier at a time | An advisory lock on a fixed key, shared by `apply` and `migrate`. Concurrent runs (CI, operator replicas) wait up to `lock_timeout`, then fail. They poll for the lock, so a waiting run never holds up a concurrent index build. |
| What you reviewed is what runs | The plan is recomputed under the lock. If its fingerprint differs from the printed one, apply aborts. |
| Risky changes are flagged | Every plan is [analyzed](analysis.md) for destructive, locking and breaking changes. With `--analysis fail` they stop `apply` (exit code 3). |
| No accidental data loss | `DROP SCHEMA/TABLE/COLUMN/TYPE` steps are marked `[destructive]` and refused without `--allow-destructive` / `apply.allow_destructive`. |
| Bounded blocking | `SET LOCAL lock_timeout` makes the apply fail instead of queueing behind long transactions forever. |
| Audit trail | Each non-empty apply adds a row (time, who, version, fingerprint, statements, duration, phase) to `ecliptra.schema_history`. The versioned workflow records migrations in `ecliptra.migration_history` ([details](migrations.md)). |

Changes that cannot be expressed safely fail at plan time and nothing is applied. Examples:
removing or reordering enum values, converting between `serial` and plain columns, changing
a generated column's expression.

## Building indexes concurrently

By default an index on an existing table is built with plain `CREATE INDEX`, which blocks
writes to the table until it's done ([L002](analysis.md#l002-non-concurrent-index)). With
`--concurrent-indexes` or `apply.concurrent_indexes = true`, `apply` runs in two steps:

```console
$ ecliptra plan --concurrent-indexes
Plan 0bdff1fd245673d7: 2 change(s)

  + add column public.orders.note
      ALTER TABLE public.orders ADD COLUMN note text;

  after the transaction commits, without a transaction (does not block writes):
  + create index orders_user_id_idx on public.orders
      CREATE INDEX CONCURRENTLY orders_user_id_idx ON public.orders USING btree (user_id);

Analysis: no issues found  (mode: warn)
```

1. Everything else runs in one transaction and commits, with its own history row.
2. The index builds run one by one with `CONCURRENTLY`, then a second history row
   (`phase = 'concurrent'`) is written.

Which builds move: indexes on tables that exist and are kept, including indexes re-created
because their definition changed, and rebuilds of [invalid indexes](analysis.md#l009-invalid-index)
(dropped with `DROP INDEX CONCURRENTLY` first). A unique index that a new foreign key needs
stays in the transaction. Indexes on new tables are always built in the transaction.

Guarantees for the concurrent part:

- The lock is held across both steps, so no other ecliptra run starts in between.
- An index that already exists with the planned definition is skipped. One with another
  definition stops the run. An invalid one is dropped and built again.
- A failed build (say, duplicates for a unique index) drops the invalid index it left behind.
  The error says the transactional part is committed. Fix the cause and run `apply` again:
  the plan is recomputed from the live schema and only the missing indexes remain.
- Each build is checked to be valid, with the planned definition, before the history row is
  written.
- A concurrent build waits for transactions that started before it. It holds only a lock that
  doesn't block reads or writes, so waiting is safe. By default it waits as long as it takes;
  set `apply.concurrent_lock_timeout` to give up instead.

The fingerprint covers the two steps, so a plan reviewed with the option must be applied with
it. Without the option, plans and fingerprints are as before.

## What is managed (Postgres)

| Object | Create | Alter | Drop |
|---|---|---|---|
| Schemas | ✓ | – | ✓ destructive |
| Tables | ✓ | – | ✓ destructive |
| Columns: type, `NULL`/`NOT NULL`, default | ✓ | ✓ | ✓ destructive |
| Identity (`GENERATED … AS IDENTITY`), `serial` | ✓ | identity ✓ | ✓ |
| Generated columns | ✓ | ✗ | ✓ |
| Primary key, unique, check, exclusion, foreign key constraints | ✓ | drop + add | ✓ |
| Indexes (all access methods, partial, expression) | ✓ | drop + create | ✓ |
| Enum types | ✓ | add values | ✓ destructive |

**Not managed yet:** views, materialized views, functions, procedures, triggers, standalone
sequences, partitioned tables, domains, composite types, comments, grants, row-level
security, collations. Such objects in the desired files show up as warnings
(`warning: view public.v is not managed …`). In the target they are left alone. Renames show
up as drop + create; rename manually first.

Other things to know:

- Supported Postgres versions: **13+** (tested against 13 to 18 in CI).
- Column order of existing tables is not enforced. New columns are appended.
- Type changes use `ALTER COLUMN … TYPE … USING col::type`, which rewrites the table and takes
  an `ACCESS EXCLUSIVE` lock. Indexes are built with plain `CREATE INDEX` unless
  [concurrent indexes](#building-indexes-concurrently) are on. The [plan analysis](analysis.md)
  flags these on existing tables and shows the online alternative.
- Invalid indexes (left by a failed or still running `CREATE INDEX CONCURRENTLY`) are never
  in sync: the plan rebuilds them and the analysis reports [L009](analysis.md#l009-invalid-index).
- A new enum value can't be used as a default in the same apply (a Postgres restriction).
  Apply it in two steps.
- `sslmode=verify-ca` behaves like `verify-full` (the hostname is checked too).

## Library use (operator)

```rust
use ecliptra_core::{ApplyOptions, Driver, SqlSource};
use ecliptra_postgres::PostgresDriver;

let driver = PostgresDriver::new(&shard_url, Some(&dev_url))?;
let schemas = vec!["public".to_string()];
let desired = driver.load_desired(&sources, &schemas).await?;  // once per desired revision
let plan = driver.plan(&desired, &schemas).await?;              // per shard
if !plan.is_empty() {
    driver.apply(&desired, &schemas, Some(&plan.fingerprint()), &ApplyOptions::default()).await?;
}
```

`desired` is an ordinary serializable value. Compute it once and reconcile any number of
shards against it.
