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
| All or nothing | The whole plan runs in a single transaction (Postgres has transactional DDL). Each versioned migration runs in its own. A `-- ecliptra:txmode none` migration runs statement by statement and is resumed, cleaned up and verified instead ([details](migrations.md#building-indexes-concurrently)). |
| One applier at a time | `pg_advisory_xact_lock` on a fixed key. Concurrent runs (CI, operator replicas) queue up to `lock_timeout`, then fail. |
| What you reviewed is what runs | The plan is recomputed under the lock. If its fingerprint differs from the printed one, apply aborts. |
| Risky changes are flagged | Every plan is [analyzed](analysis.md) for destructive, locking and breaking changes. With `--analysis fail` they stop `apply` (exit code 3). |
| No accidental data loss | `DROP SCHEMA/TABLE/COLUMN/TYPE` steps are marked `[destructive]` and refused without `--allow-destructive` / `apply.allow_destructive`. |
| Bounded blocking | `SET LOCAL lock_timeout` makes the apply fail instead of queueing behind long transactions forever. |
| Audit trail | Each non-empty apply adds a row (time, who, version, fingerprint, statements, duration) to `ecliptra.schema_history`. The versioned workflow records migrations in `ecliptra.migration_history` ([details](migrations.md)). |

Changes that cannot be expressed safely fail at plan time and nothing is applied. Examples:
removing or reordering enum values, converting between `serial` and plain columns, changing
a generated column's expression.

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
  an `ACCESS EXCLUSIVE` lock. Indexes are built with plain `CREATE INDEX`, not
  `CONCURRENTLY`. The [plan analysis](analysis.md) flags these on existing tables and shows
  the online alternative to run by hand first.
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
