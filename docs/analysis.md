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
on `plan`, `apply` and `check`.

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

## Severities

| Severity | Meaning | Examples |
|---|---|---|
| `critical` | Data is lost permanently. | Dropped table or column. |
| `high` | Production impact while the change runs (a long `ACCESS EXCLUSIVE` lock, a full table rewrite), or a statement likely to fail on existing data. | Index built without `CONCURRENTLY`, `SET NOT NULL` on a big table. |
| `medium` | Can break applications or slow queries down; the data and the apply itself are safe. | Dropped index, dropped default. |
| `low` | Schema-design advice. | (Rules arrive in a later version.) |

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
**L**ocking, **C**ompatibility, **P**erformance. Gaps in the numbering are rules planned for
a later version (see `docs/design/diff-analysis.md`).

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

`CONCURRENTLY` can't run inside a transaction, which is why ecliptra doesn't do it itself.
If the build fails it leaves an `INVALID` index behind; drop it and retry.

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

### C001 not-null-without-default

**Default:** high

**Fires on:** a new `NOT NULL` column without a default (and not identity, serial or
generated) on a table that already exists.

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

### C006 drop-identity

**Default:** medium

**Fires on:** removing `GENERATED ... AS IDENTITY` from a column.

The column stops generating values. Inserts that omit it store NULL, or fail if the column
is `NOT NULL`. Deploy application code that supplies the value first.

### P005 drop-index

**Default:** medium

**Fires on:** dropping an index that the plan doesn't re-create under the same name.

Queries that used the index fall back to slower plans. Before dropping it, check that it is
unused, for example with `pg_stat_user_indexes.idx_scan` on every replica.
