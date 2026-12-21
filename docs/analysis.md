# Plan analysis

Before a plan runs, `ecliptra` checks every change in it for problems:

- **destructive** changes lose data,
- **locking** changes take long locks or rewrite tables,
- **compatibility** changes can fail on existing data or break running applications,
- **performance** changes leave a schema that performs worse.

Each finding has a [severity](#severities) and is printed after the plan. The analysis
works on the same schema model as the diff, not on SQL text, so it knows for example
whether a table already exists or is created by the same plan. Changes to a table created
by the same plan never get locking or data findings: the table is empty and nobody uses it
yet.

```console
$ ecliptra plan
Plan 1d0e6f3a9b2c4d58: 3 change(s), 1 destructive

  - drop column public.users.legacy_name  [destructive]  [critical D003]
      ALTER TABLE public.users DROP COLUMN legacy_name;
  ~ set public.orders.user_id NOT NULL  [high L003]
      ALTER TABLE public.orders ALTER COLUMN user_id SET NOT NULL;
  + create index orders_created_at_idx on public.orders  [high L002]
      CREATE INDEX orders_created_at_idx ON public.orders USING btree (created_at);

Analysis: 3 issue(s): 1 critical, 2 high  (mode: warn)

  CRITICAL  D003 drop-column  public.users.legacy_name  (step 1)
            drops column public.users.legacy_name and its data
            hint: deploy application code that no longer reads or writes the column first; ...
  HIGH      L003 set-not-null-scan  public.orders.user_id  (step 2)
            SET NOT NULL scans all of public.orders under an ACCESS EXCLUSIVE lock, and fails if any user_id is NULL
            hint: ADD CONSTRAINT ... CHECK (user_id IS NOT NULL) NOT VALID, then VALIDATE CONSTRAINT; ...
  HIGH      L002 non-concurrent-index  public.orders.orders_created_at_idx  (step 3)
            ...
```

## Modes

| Mode | Behavior |
|---|---|
| `warn` (default) | Print the findings. Exit codes don't change. |
| `fail` | Print the findings. If any finding is at or above the `fail_on` severity (default `high`), `plan` and `check` exit with code **3** and `apply` stops before it asks for confirmation, also exiting with 3. Findings below the threshold are still printed. |
| `off` | Don't analyze. |

Set the mode with `--analysis <mode>` (env `ECLIPTRA_ANALYSIS`, config `analysis.mode`) and
the threshold with `--fail-on <severity>` (env `ECLIPTRA_FAIL_ON`, config `analysis.fail_on`)
on `plan`, `apply`, `check` and `analyze`.

## Commands

| Command | What it does |
|---|---|
| `plan`, `apply`, `check` | Analyze the plan with the configured mode and print the findings after it. |
| `analyze` | Print only the findings, without the SQL. Its mode defaults to `fail` whatever `analysis.mode` says, so it fits a CI step: `ecliptra analyze` exits 3 on problems. Takes `--format text\|json`, `--allow-destructive`, `--analysis`, `--fail-on`. |
| `migrate new`, `migrate apply` | Analyze generated and pending migrations; see [Versioned migrations](#versioned-migrations). |
| `rules` | List every rule with its category, default and configured severity. Reads only the `[analysis]` section, so it needs no database. Takes `--format text\|json`. |

Exit codes:

| Code | Meaning |
|---|---|
| 0 | Success. |
| 1 | Error (connection, invalid SQL, refused destructive change, ...). |
| 2 | `check`, or `plan --exit-code`: the database differs from the desired schema. |
| 3 | Mode `fail`: the analysis found issues at or above the threshold. Takes precedence over 2. |

### Destructive changes and `--allow-destructive`

The rules D001 to D004 fire for exactly the changes that need `--allow-destructive`
(`apply.allow_destructive`). That opt-in also covers them in the analysis: they are still
printed, marked `(allowed)`, but never fail it. You opt in once, not twice. `plan` accepts
`--allow-destructive` too, so CI can check a plan the same way `apply` will.

## Versioned migrations

`ecliptra migrate new` and `ecliptra migrate apply` analyze too, with the same rules, modes
and configuration (`--analysis`, `--fail-on`, `--allow-destructive`, `[analysis]`).

**`migrate new`** analyzes the migration it generates. Each finding is written into the file as
a comment above its statement, and the findings are printed:

```sql
-- set public.users.name NOT NULL
-- [high L003] set-not-null-scan public.users.name: SET NOT NULL scans all of public.users under an ACCESS EXCLUSIVE lock, and fails if any name is NULL
--   hint: ADD CONSTRAINT ... CHECK (name IS NOT NULL) NOT VALID, then VALIDATE CONSTRAINT; SET NOT NULL then skips the scan
ALTER TABLE public.users ALTER COLUMN name SET NOT NULL;
```

In mode `fail`, a blocking finding means the file is **not written** (exit code 3).

**`migrate apply`** analyzes every pending versioned migration, hand-written ones included,
before running anything. A finding names the file, and in mode `fail` nothing is applied.
Baselines aren't analyzed, because they run only on empty databases.

How it works: there is no SQL parser, so a migration is judged by its *effect*. The migrations
before it and the migrations up to it are replayed in the dev database, the two schemas are
diffed like a declarative plan, and that plan is analyzed. This means:

- **Renames are recognized.** `ALTER TABLE ... RENAME TO`, `RENAME [COLUMN]`,
  `RENAME CONSTRAINT` and `ALTER INDEX ... RENAME TO` are carried over before diffing, so they
  aren't reported as drop + create. Renames of schemas, types and enum values aren't.
- **Only schema changes are seen**, not how the SQL makes them. Data statements (`UPDATE`,
  `DELETE`) aren't checked. `ADD CONSTRAINT ... NOT VALID` is seen (L004 doesn't fire), but a
  `VALIDATE CONSTRAINT` in the same file does make L004 fire, which is right: one transaction
  holds the stronger lock through the validation.
- **Each file is judged on its own.** A foreign key added in one file and indexed in the next
  gets P001 on the first.
- **"Existing" means live.** Lock and data rules fire only for tables the target database
  already has (followed through the renames of earlier pending migrations). On a fresh
  database, nothing created by the pending migrations is locked or scanned.
- A file whose effect the declarative diff can't express (for example
  `ALTER TYPE ... RENAME VALUE`) can't be analyzed: `could not analyze <file>` is printed as a
  warning, and it doesn't fail the analysis.
- **Concurrent index builds are recognized.** In a `-- ecliptra:txmode none` migration,
  indexes built or dropped with `CONCURRENTLY` don't trigger L002 or L008, because they don't
  lock the table.

JSON output (`migrate apply --format json`) has `analysis.files[]`, one entry per file with
`file`, `error`, `failed`, `counts` and `findings`. Each finding has `change`, the
description of the schema change, instead of `step`.

## Severities

| Severity | Meaning | Examples |
|---|---|---|
| `critical` | Data is lost permanently. | Dropped table or column. |
| `high` | Production impact while the change runs (a long `ACCESS EXCLUSIVE` lock, a full table rewrite), or a statement likely to fail on existing data. | Index built without `CONCURRENTLY`, `SET NOT NULL` on a big table. |
| `medium` | Can break applications or slow queries down; the data and the apply itself are safe. | Dropped index, dropped default. |
| `low` | Schema-design advice. | Foreign key without an index, table without a primary key. |

The severity says how bad the worst realistic outcome is, not how likely it is. Change it
per rule in the [configuration](#configuration).

## Configuration

```toml
[analysis]
mode = "warn"            # off | warn | fail
fail_on = "high"         # low | medium | high | critical

[analysis.rules]         # per-rule override: "off" or a severity
L002 = "medium"          # short write blocks are fine on our tables
P005 = "off"

[[analysis.ignore]]      # silence one rule on matching objects
rule = "D003"
object = "public.users.legacy_*"
reason = "column retired in RFC-12"   # required
```

- Unknown rule IDs are an error, so a typo doesn't silently do nothing.
- `object` is a glob (`*` matches any run of characters, `?` one character) matched
  against the finding's object. Objects are written `schema` (D001),
  `schema.object` (tables and enums) or `schema.table.member` (columns, constraints,
  indexes), exactly as the output shows them.
- `reason` is required, so that every suppression is explained.

## Output formats

- **text**: the findings follow the plan, most severe first, and each step of the plan
  carries tags such as `[high L003]`.
- **json**: the plan object gets an `analysis` key (`null` with mode `off`):

  ```json
  "analysis": {
    "mode": "fail",
    "fail_on": "high",
    "failed": true,
    "max_severity": "critical",
    "counts": { "critical": 1, "high": 2, "medium": 0, "low": 0 },
    "findings": [
      {
        "rule": "D003", "name": "drop-column", "severity": "critical", "category": "destructive",
        "object": "public.users.legacy_name", "message": "...", "hint": "...", "step": 0
      }
    ]
  }
  ```

  `step` indexes into `steps`. `allowed: true` marks findings covered by
  `--allow-destructive`.
- **sql**: the findings go to stderr as `--` comments, so stdout stays a script you can run.

## Rules

Rule IDs are stable and never reused. The letter is the category: **D**estructive,
**L**ocking, **C**ompatibility, **P**erformance. `ecliptra rules` lists them all.

Rules that depend on the engine (which casts lose data or rewrite the table, which defaults
are volatile, how to read index definitions) ask the driver's dialect. When a dialect can't
answer, the analysis assumes the worse case for type changes and defaults, and skips the
index rules.

Ecliptra applies a plan inside one transaction, so the online alternatives below
(`CONCURRENTLY`, `NOT VALID` + `VALIDATE`) are steps you run by hand **before** `apply`.
Once the database already has the object in its desired form, the plan no longer contains
the change.

### D001 drop-schema

**Default:** critical · **Covered by `--allow-destructive`**

**Fires on:** a managed schema that is no longer in the desired files.

`DROP SCHEMA` removes every table, type and other object in it, with all their data.
Back up anything that is still needed. If the schema should stay but no longer be managed,
remove it from `database.schemas` instead.

### D002 drop-table

**Default:** critical · **Covered by `--allow-destructive`**

**Fires on:** a table that is no longer in the desired files.

All rows are lost. Ecliptra sees a rename as drop + create, so if you renamed the table,
run `ALTER TABLE old RENAME TO new` by hand first; the plan then has nothing to do.

### D003 drop-column

**Default:** critical · **Covered by `--allow-destructive`**

**Fires on:** a column that is no longer in the desired table.

The column's data is lost, and running application code that still reads or writes it
starts to fail. Deploy code that no longer uses the column first, then drop it. For a
rename, run `ALTER TABLE t RENAME COLUMN old TO new` by hand first.

### D004 drop-enum

**Default:** critical · **Covered by `--allow-destructive`**

**Fires on:** an enum type that is no longer in the desired files.

Postgres refuses to drop a type that columns still use, so this normally comes with
D003 or D002 for those columns.


### D005 lossy-type-change

**Default:** critical · *Not* covered by `--allow-destructive`

**Fires on:** a column type change whose cast can change existing values without an error.

Ecliptra converts with `USING col::new_type`, an explicit cast, and explicit casts truncate
instead of failing: `'abcdef'::varchar(3)` is `'abc'`. Examples:

| From | To | What happens |
|---|---|---|
| `varchar(200)`, `text` | `varchar(100)`, `char(n)` | longer strings are cut |
| `numeric(10,4)` | `numeric(10,2)` | values are rounded |
| `numeric`, `real`, `double precision` | `integer` types | fractions are rounded away |
| `double precision` | `real` | precision is lost |
| `bigint`, `integer` | `double precision`, `real` | large values lose digits |
| `timestamp`, `timestamptz` | `date`, or a lower precision | the time part is lost or rounded |

Check that every value fits first (`SELECT count(*) FROM t WHERE length(col) > 100`), or
add a new column, copy and verify the data, and then switch over. The decision is made by
the engine's dialect; for Postgres see `crates/ecliptra-postgres/src/assess.rs`.

### L001 table-rewrite-type-change

**Default:** high

**Fires on:** a column type change that Postgres can't do in place.

The whole table and all its indexes are rewritten while an `ACCESS EXCLUSIVE` lock blocks
every read and write. On a large table that is an outage.

These changes are done in place and don't fire: `varchar(n)` to a larger `varchar(m)`, to
`varchar` or to `text`; `text` to `varchar`; `numeric(p,s)` to `numeric(p2,s)` with
`p2 >= p`, or to `numeric`; increasing a `timestamp`/`time` precision. Everything else
rewrites, including `integer` to `bigint`.

Safer: add a column of the new type, backfill it in batches, switch the application over,
then drop the old column.

### L002 non-concurrent-index

**Default:** high

**Fires on:** `CREATE INDEX` on a table that already exists (also when an index is
re-created because its definition changed).

A plain `CREATE INDEX` holds a `SHARE` lock: reads continue, but every `INSERT`, `UPDATE`
and `DELETE` on the table waits until the index is built, which can take minutes on a large
table.

Safer: build the index yourself before applying, with exactly the definition the plan shows
plus `CONCURRENTLY`:

```sql
CREATE INDEX CONCURRENTLY orders_created_at_idx ON public.orders USING btree (created_at);
```

`CONCURRENTLY` can't run inside a transaction. If the build fails it leaves an invalid
index behind, which L009 reports.

Or let the declarative `apply` do it: with `--concurrent-indexes` or
`apply.concurrent_indexes = true` it builds these indexes concurrently after the transaction
commits, and L002 doesn't fire for them (see
[how-it-works.md](how-it-works.md#building-indexes-concurrently)).

In the versioned workflow, put the statement in its own migration that starts with
`-- ecliptra:txmode none`, or let `migrate new --concurrent-indexes` write that migration (see
[migrations.md](migrations.md#building-indexes-concurrently)). L002 doesn't fire for indexes
built that way.

### L003 set-not-null-scan

**Default:** high

**Fires on:** `ALTER COLUMN ... SET NOT NULL` on a table that already exists.

Postgres checks every row under an `ACCESS EXCLUSIVE` lock, which blocks reads and writes
for the whole scan. If any row is NULL, the statement fails and the apply rolls back.

Safer (Postgres 12+): prove the constraint with a check first. `SET NOT NULL` then uses it
and skips the scan.

```sql
ALTER TABLE public.orders ADD CONSTRAINT orders_user_id_not_null CHECK (user_id IS NOT NULL) NOT VALID;
ALTER TABLE public.orders VALIDATE CONSTRAINT orders_user_id_not_null;   -- weaker lock
ALTER TABLE public.orders ALTER COLUMN user_id SET NOT NULL;              -- no scan
ALTER TABLE public.orders DROP CONSTRAINT orders_user_id_not_null;
```

Backfill the NULLs before you start.

### L004 validating-constraint

**Default:** high

**Fires on:** adding a foreign key or check constraint to a table that already exists.

The constraint is validated in the same statement. For a check constraint that is a full
scan under `ACCESS EXCLUSIVE`. For a foreign key both tables are locked
(`SHARE ROW EXCLUSIVE`) while every row is checked.

Safer: add it as `NOT VALID` (only new rows are checked), then validate it, which takes a
lock that doesn't block reads or writes:

```sql
ALTER TABLE public.orders ADD CONSTRAINT orders_user_id_fkey
    FOREIGN KEY (user_id) REFERENCES public.users(id) NOT VALID;
ALTER TABLE public.orders VALIDATE CONSTRAINT orders_user_id_fkey;
```

A changed constraint is dropped and re-added, so it fires then too.

### L005 index-backed-constraint

**Default:** high

**Fires on:** adding a primary key, unique or exclusion constraint to a table that already
exists.

The constraint's index is built under an `ACCESS EXCLUSIVE` lock, which blocks reads and
writes until it is done.

Safer, for primary keys and unique constraints:

```sql
CREATE UNIQUE INDEX CONCURRENTLY users_email_key ON public.users (email);
ALTER TABLE public.users ADD CONSTRAINT users_email_key UNIQUE USING INDEX users_email_key;
```

Exclusion constraints have no online alternative; apply them in a maintenance window.


### L006 volatile-default-rewrite

**Default:** high

**Fires on:** a new column on an existing table whose default is volatile, such as
`gen_random_uuid()`, `random()`, `clock_timestamp()` or `nextval(...)`.

Since Postgres 11 a constant or stable default (`true`, `'new'`, `now()`) is stored once and
costs nothing. A volatile default must be computed for every row, so the table is rewritten
under an `ACCESS EXCLUSIVE` lock.

Unknown functions, including your own, count as volatile, so this can over-report;
override the rule or add an ignore when you know better.

Safer: add the column without a default (or with a constant one), backfill it in batches,
then set the default.

### L007 add-generated-column

**Default:** high

**Fires on:** a new identity, `serial` or stored generated column on an existing table.

A value is computed for every existing row, which rewrites the table under an
`ACCESS EXCLUSIVE` lock. (Virtual generated columns, Postgres 18+, don't fire.)

Safer: add a plain column, backfill it in batches, then attach the identity
(`ALTER COLUMN ... ADD GENERATED ... AS IDENTITY`, which doesn't rewrite) or the default.

### L008 index-replace-window

**Default:** high

**Fires on:** an index on an existing table that the plan drops and re-creates under the same
name because its definition changed.

`DROP INDEX` takes an `ACCESS EXCLUSIVE` lock on the table, and because the plan is one
transaction the lock is held while the new definition is built (L002 also fires for the
build). Reads and writes wait for the whole rebuild.

Safer: build the new definition under a new name with `CREATE INDEX CONCURRENTLY`, drop the
old one with `DROP INDEX CONCURRENTLY`, and use the new name in the desired schema. A
`txmode none` migration that drops and rebuilds the index concurrently doesn't trigger L008,
but the index is missing while it is rebuilt.

### L009 invalid-index

**Default:** high

**Fires on:** an index that Postgres marks invalid (`pg_index.indisvalid = false`), which the
plan therefore drops, and rebuilds if the desired schema still has it.

A `CREATE INDEX CONCURRENTLY` or `REINDEX CONCURRENTLY` that fails or is cancelled leaves an
invalid index behind, and one that is still running looks the same. An invalid index serves
no queries, but it is still updated on every write, and a unique one still rejects
duplicates. ecliptra never treats it as in sync, so `check` reports drift until it's fixed.
L008 and P005 don't fire for it.

The plan rebuilds it with a plain `DROP INDEX` and `CREATE INDEX` (L002 also fires), which
blocks the table. Safer: if a build is still running, let it finish. Otherwise run
`DROP INDEX CONCURRENTLY` and `CREATE INDEX CONCURRENTLY` by hand (fix the duplicates first
if a unique build failed). The plan then has nothing to do. With `--concurrent-indexes`,
`apply` does both concurrently itself.

### C001 not-null-without-default

**Default:** high

**Fires on:** a new `NOT NULL` column without a default (and not identity, serial or
generated, which L007 covers) on a table that already exists.

Postgres can't fill existing rows, so the statement fails as soon as the table has any row.
Give the column a default, or add it nullable, backfill it, and set `NOT NULL` in a later
apply (see L003).

### C002 drop-default

**Default:** medium

**Fires on:** removing a column's default. Not reported when the default is only dropped
and set again around a type change.

Inserts that omit the column now store NULL, or fail if the column is `NOT NULL`. Deploy
application code that always sets the column first.

### C003 drop-constraint

**Default:** medium

**Fires on:** dropping a constraint that the plan doesn't re-create under the same name.
Not reported for constraints of tables the plan drops.

The database stops enforcing the rule (uniqueness, referential integrity, a check), so bad
data can get in unnoticed. Make sure nothing relies on it.


### C004 enum-value-same-tx

**Default:** high

**Fires on:** a plan that adds an enum value and also uses it: in a default, a check
constraint, a partial index predicate or a generated column.

Postgres refuses this (`unsafe use of new value ... New enum values must be committed before
they can be used`), so the apply fails and rolls back. Apply in two steps: first only the
new value, then the change that uses it.

### C005 probable-rename

**Default:** medium

**Fires on:**

- a dropped table and a created table in the same schema with exactly the same columns
  (names and types), or
- a dropped column and an added column of the same type on the same table.

Ecliptra can't tell a rename from drop + create, so a rename loses the data. This finding
comes together with D002 or D003 and names the likely new name. If it is a rename, run
`ALTER TABLE ... RENAME` by hand first; the plan then has nothing to do. If it isn't, ignore
the finding for that object.

### C006 drop-identity

**Default:** medium

**Fires on:** removing `GENERATED ... AS IDENTITY` from a column.

The column stops generating values. Inserts that omit it store NULL, or fail if the column
is `NOT NULL`. Deploy application code that supplies the value first.


### C007 type-change-may-fail

**Default:** high

**Fires on:** a column type change whose cast can reject existing values: narrowing integers
(`bigint` to `integer`), parsing text (`text` to `integer`, `uuid`, an enum), reducing the
integer digits of a `numeric`, and conversions the dialect doesn't know.

If any row doesn't convert, the statement fails and the whole apply rolls back. Not reported
when D005 already reports the change. Check the data first, for example
`SELECT col FROM t WHERE col !~ '^[0-9]+$'`.

### P001 fk-without-index

**Default:** low

**Fires on:** a foreign key added by the plan whose columns are not the leading columns of
any plain (non-partial) btree index, primary key or unique constraint of its table.

Deleting or updating a row of the referenced table must find the referencing rows; without
an index that is a scan of the whole table, often under lock, for every such row. Add
`CREATE INDEX ON child (fk_columns)` to the desired schema, unless the referenced rows never
change.

### P002 missing-primary-key

**Default:** low

**Fires on:** a table created by the plan without a primary key.

Logical replication can't replicate its updates and deletes, many tools need one, and rows
can't be addressed reliably. Add one, for example
`id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY`.

### P003 redundant-index

**Default:** low

**Fires on:** a non-unique btree index whose columns are a leading prefix of another btree
index with the same predicate, when the plan creates either of them. Example:
`(user_id)` next to `(user_id, created_at)`.

The wider index serves the same lookups, so the narrow one only costs writes and space.
Drop it from the desired schema, unless you measured that its smaller size matters.

### P004 duplicate-index

**Default:** medium

**Fires on:** two indexes, or an index and a primary key or unique constraint, with the same
method, keys, covering columns and predicate, when the plan creates one of them. The finding
names the one to drop: a plain index rather than a constraint, a non-unique one rather than
a unique one, the new one rather than the existing one.

### P005 drop-index

**Default:** medium

**Fires on:** dropping an index that the plan doesn't re-create under the same name.

Queries that used the index fall back to slower plans. Before dropping it, check that it is
unused, for example with `pg_stat_user_indexes.idx_scan` on every replica.
