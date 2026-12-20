# Design: diff analysis (destructive and unoptimized changes)

Status: phases 1 to 3 implemented · Scope: `ecliptra-core`, `ecliptra-postgres`, `ecliptra-cli`

## 1. Goal

Before a plan runs, check every change in it and report the ones that are **destructive**
(they lose data), **blocking** (they take long locks or rewrite tables), **breaking** (they
can fail on existing data or break running applications) or **unoptimized** (the resulting
schema will perform badly). Each finding has a documented **severity**. Findings are printed
with the plan. There are two modes:

- **warn**: print the findings, exit as usual.
- **fail**: print the findings and exit non-zero when any finding is at or above a severity
  threshold. `apply` stops before it asks for confirmation.

## 2. What exists today

- `diff::diff(current, desired)` returns a `Vec<Change>`, and `plan::build_plan` turns it
  into `Step { description, destructive, statements, change }`.
- "Destructive" is one boolean, `Change::is_destructive()`, true only for
  `DropSchema/DropTable/DropColumn/DropEnum`. `Plan::ensure_allowed` uses it to refuse an
  apply unless `--allow-destructive` is set.
- There is no SQL parser on purpose. Desired SQL is normalized by Postgres, so the analysis
  must work on the **model** (`Change`, `Database`), not on SQL text. That works well:
  every change is already structured.
- `Driver::plan()` throws away the `current` model. The analysis needs it, for example to
  know whether a table already exists or is created in the same plan.

## 3. Severity ranks

There are four ranks, ordered (`Severity: Ord`). The rank says how bad the worst realistic
outcome is, not how likely it is.

| Rank | Meaning | Typical outcome |
|---|---|---|
| `critical` | Data is lost permanently. | Dropped table or column, values lost in a type conversion. |
| `high` | Production impact while the change runs: a long `ACCESS EXCLUSIVE` lock, a full table rewrite, or a statement that is likely to fail on existing data. | Outage or a failed deploy on a large table. |
| `medium` | Can break applications or degrade performance, but the data and the apply itself are safe. | Dropped index (queries get slow), dropped default (inserts fail), a new enum value that can't be used in the same transaction. |
| `low` | Schema-design smell or advice. | Foreign key without a covering index, table without a primary key, redundant index. |

Each finding also has a **category**, independent of its rank: `destructive`, `locking`,
`compatibility` or `performance`. Categories make output easy to filter and explain. Ranks
decide pass or fail.

## 4. Rule catalogue (first version, Postgres 13+)

Rule IDs are stable and never reused. The letter is the category, the number is the rule.
Severities are defaults; each can be changed in config (§7).

### Destructive (`D`)

| ID | Name | Change | Default | Notes / safer alternative |
|---|---|---|---|---|
| D001 | drop-schema | `DropSchema` | critical | Drops every object in it. |
| D002 | drop-table | `DropTable` | critical | A rename shows up as drop + create (see C005). |
| D003 | drop-column | `DropColumn` | critical | Deploy app code that stops reading the column first. |
| D004 | drop-enum | `DropEnum` | critical | |
| D005 | lossy-type-change | `AlterColumnType` that narrows (`text→varchar(n)`, `bigint→int`, `numeric(p,s)` smaller, `timestamptz→date`, …) | critical | The `USING col::to` cast truncates or fails. Which casts are lossy is decided by the dialect. |

### Locking / rewrites (`L`)

| ID | Name | Change | Default | Notes |
|---|---|---|---|---|
| L001 | table-rewrite-type-change | `AlterColumnType` that is not binary-compatible | high | Rewrites the table under `ACCESS EXCLUSIVE`. No finding for rewrite-free changes (`varchar(n)→varchar(m>n)`, `varchar→text`, `numeric(p,s)→numeric(p'>p,s)`). |
| L002 | non-concurrent-index | `CreateIndex` on a table that **already exists** | high | Plain `CREATE INDEX` blocks writes for the whole build. Ecliptra applies inside one transaction, so `CONCURRENTLY` isn't possible there. Hint: build it with `CREATE INDEX CONCURRENTLY` by hand first; ecliptra will then see it as in sync. |
| L003 | set-not-null-scan | `SetNotNull` on an existing column | high | Full table scan under `ACCESS EXCLUSIVE`. Can also fail (see C001). Hint: `CHECK (col IS NOT NULL) NOT VALID` → `VALIDATE` → `SET NOT NULL`. |
| L004 | validating-constraint | `AddConstraint` of kind FK / check on an existing table | high | Validated in the same statement, which scans the table (both tables for an FK) while holding locks. Hint: `NOT VALID` + `VALIDATE CONSTRAINT`. |
| L005 | index-backed-constraint | `AddConstraint` PK / unique / exclusion on an existing table | high | Builds the index under lock. Hint: `CREATE UNIQUE INDEX CONCURRENTLY`, then `ADD CONSTRAINT … USING INDEX`. |
| L006 | volatile-default-rewrite | `AddColumn` with a **volatile** default (`random()`, `gen_random_uuid()`, `clock_timestamp()`, `nextval` on a non-serial, …) | high | Non-volatile defaults are fast on PG 11+. Volatile ones rewrite the table. The dialect decides. |
| L007 | add-identity-or-serial | `AddColumn` with identity or serial on an existing table | high | Rewrites the table to fill values. |
| L008 | index-replace-window | `DropIndex` + `CreateIndex` of the same name in one plan | medium | The old index is gone while the new one builds. |

### Compatibility (`C`)

| ID | Name | Change | Default | Notes |
|---|---|---|---|---|
| C001 | not-null-without-default | `AddColumn` with `NOT NULL` and no default (not identity, serial or generated) on an existing table | high | Fails if the table has any rows. The failure risk of `SetNotNull` is part of L003, so one change gives one finding. |
| C002 | drop-default | `DropDefault` | medium | Inserts that relied on the default now fail or store NULL. |
| C003 | drop-constraint | `DropConstraint` PK / unique / FK / check that isn't re-added | medium | Integrity is lost silently. Not reported when the constraint is dropped and re-added (a changed definition); L004/L005 cover that. |
| C004 | enum-value-same-tx | `AddEnumValue` and the new value is used by a default or check in the same plan | medium | Postgres refuses it: the value can't be used in the transaction that adds it. Today this fails at apply time. |
| C005 | probable-rename | `DropTable`+`CreateTable`, or `DropColumn`+`AddColumn` on the same table, with an identical shape | medium | Raised **together with** D002/D003, as a hint: "looks like a rename; rename by hand first". |
| C006 | drop-identity | `DropIdentity` | medium | Inserts without an explicit value now fail. |

### Performance / schema design (`P`), checked on the **desired** model for touched tables

| ID | Name | Trigger | Default | Notes |
|---|---|---|---|---|
| P001 | fk-without-index | An FK whose columns are not a leading prefix of any index | low | Deletes and updates on the parent table scan the child table. |
| P002 | missing-primary-key | Created or altered table with no PK | low | Logical replication and many tools need one. |
| P003 | redundant-index | An index whose columns are a prefix of another index with the same method and predicate | low | Write overhead with no read benefit. |
| P004 | duplicate-index | Two indexes with an identical definition apart from the name | medium | |
| P005 | drop-index | `DropIndex` that isn't re-created | medium | Queries that used it get slower. |

**No-false-positive rule:** `L*` and `C001` are never raised for a table created in the same
plan, because it is empty and nobody is using it yet. This is why the analyzer needs the
`current` model.

**Out of scope for v1** (documented as such): checks on hand-written migration SQL at the
statement level (`DELETE` without `WHERE`, `UPDATE` of whole tables), table-size-aware
severity, and objects ecliptra doesn't manage (views, functions).

## 5. Architecture

```
current ─┐
         ├─ diff ─► Vec<Change> ─► Plan ─┐
desired ─┘                                ├─► analyze::analyze(&ctx) ─► Report { findings }
                    AnalysisConfig ───────┘         │                         │
                    Dialect::assess(change) ────────┘                         ▼
                                                                  print · exit code · JSON
```

### `ecliptra-core/src/analyze.rs` (new, engine-agnostic)

```rust
pub enum Severity { Low, Medium, High, Critical }      // Ord, Serialize, FromStr
pub enum Category { Destructive, Locking, Compatibility, Performance }

pub struct Finding {
    pub rule: &'static str,        // "L003"
    pub name: &'static str,        // "set-not-null-scan"
    pub severity: Severity,        // after config overrides
    pub category: Category,
    pub object: String,            // "public.users.email"
    pub message: String,           // what happens
    pub hint: Option<String>,      // safer alternative
    pub step: Option<usize>,       // index into Plan::steps (None for P* checks)
}

pub struct Report { pub findings: Vec<Finding> }   // sorted by severity desc, then step
impl Report {
    pub fn max_severity(&self) -> Option<Severity>;
    pub fn count(&self, s: Severity) -> usize;
    pub fn exceeds(&self, threshold: Severity) -> bool;
}

pub struct AnalysisContext<'a> {
    pub current: &'a Database,
    pub desired: &'a Database,
    pub plan: &'a Plan,
    pub dialect: &'a dyn Dialect,
}

pub struct AnalysisConfig {
    pub overrides: BTreeMap<String, RuleSetting>,   // "L002" => Off | Severity(..)
    pub ignore: Vec<Ignore>,                        // { rule, object glob }
}

pub fn analyze(ctx: &AnalysisContext, cfg: &AnalysisConfig) -> Report;
```

Rules are plain functions `fn(&AnalysisContext) -> Vec<Finding>` in a static `RULES` table
that also holds each rule's ID, name, category, default severity and one-line description.
`ecliptra rules` and the docs are generated from (or checked against) that table, so the
code and the documentation can't drift apart.

### Dialect hook (engine-specific facts)

Add a method with a default body to `Dialect`, so other engines keep compiling:

```rust
fn assess(&self, change: &Change) -> ChangeTraits { ChangeTraits::conservative() }

pub struct ChangeTraits {
    pub rewrites_table: bool,      // type change / add column needs a rewrite
    pub lossy: bool,               // type change may lose or reject data
    pub volatile_default: bool,
}
```

`PostgresDialect` implements it with a table of binary-compatible and widening casts plus a
list of known volatile functions. The conservative default (rewrite = true, lossy = false)
reports too much rather than too little.

### Plan plumbing

- Add `Driver::plan_with_current(desired, schemas) -> (Database, Plan)` (default impl
  using `inspect` + `build_plan`). Keep `plan()` as a wrapper so the operator API stays the
  same.
- Leave `Step.destructive` and `Plan::ensure_allowed` unchanged. The `--allow-destructive`
  gate stays a separate safety net. Make D001–D004 the single source of truth for which
  changes count as destructive (`is_destructive` then matches those rules), so the two can't
  disagree.

## 6. CLI behaviour

### Modes

| Setting | Values | Default |
|---|---|---|
| `--analysis <mode>` / `analysis.mode` | `off`, `warn`, `fail` | `warn` |
| `--fail-on <severity>` / `analysis.fail_on` | `low`, `medium`, `high`, `critical` | `high` |

- **warn**: findings go to the output and the exit code doesn't change.
- **fail**: if `report.exceeds(fail_on)`:
  - `plan` / `check`: print the plan and findings, exit **3** (new `EXIT_ANALYSIS`).
    `plan --exit-code` still returns 2 for "changes and no blocking findings". 3 takes
    precedence over 2.
  - `apply`: print, then stop **before** confirmation and before connecting for the apply.
    Error: `analysis found 2 issue(s) at or above 'high'; fix them, ignore them in config, or re-run with --analysis warn`.
- Findings below the threshold are still printed as warnings in fail mode.

### Commands

| Command | Analysis |
|---|---|
| `plan`, `apply`, `check` | Runs after the plan is built, with the configured mode. |
| `analyze` (new) | Like `plan`, but prints only the findings. Defaults to `--analysis fail`. Made for CI. |
| `rules` (new) | Lists every rule: ID, name, category, default and effective severity, description. No database needed. |
| `migrate new` | Writes findings as comments above the generated statement (`-- [high L003] set-not-null-scan: …`) and prints them. Mode `fail` refuses to write the file. |
| `migrate apply` (phase 3) | For each pending file: replay migrations up to N-1 and up to N in the dev database (the `migrate new` machinery does this already), diff, analyze. Statement-level details of hand-written SQL aren't visible, and this is documented. |

### Output (text, on stdout after the plan)

```
Analysis: 4 issue(s): 1 critical, 2 high, 1 low  (mode: fail, fail-on: high)

  CRITICAL  D003 drop-column           public.users.legacy_name        step 5
            Drops the column and all its data.
            hint: deploy code that no longer reads it, then drop.
  HIGH      L003 set-not-null-scan     public.orders.user_id           step 3
            Scans the whole table under ACCESS EXCLUSIVE.
            hint: ADD CHECK (user_id IS NOT NULL) NOT VALID; VALIDATE; then SET NOT NULL.
  HIGH      L002 non-concurrent-index  public.orders (orders_created_idx)  step 4
            ...
  LOW       P001 fk-without-index      public.orders.user_id_fkey
            ...

error: analysis failed: 3 issue(s) at or above 'high'
```

Severity colours: critical bold red, high red, medium yellow, low dim (`NO_COLOR` is
respected). In the plan listing, each step also gets an inline tag such as `[high L003]`
next to the existing `[destructive]` tag.

- **JSON**: the existing plan object gets `"analysis": { "mode", "fail_on", "max_severity", "counts": {…}, "findings": [Finding…], "failed": bool }`.
- **SQL**: findings go to **stderr** as `-- ` comment lines, so stdout stays an executable script.

## 7. Configuration

```toml
[analysis]
mode = "warn"            # off | warn | fail
fail_on = "high"         # low | medium | high | critical

[analysis.rules]         # per-rule override: "off" or a severity
L002 = "medium"          # we accept short write blocks on these tables
P002 = "off"

[[analysis.ignore]]      # silence one rule on matching objects
rule = "D003"
object = "public.users.legacy_*"
reason = "column retired in RFC-12"   # required, so suppressions are explained
```

Precedence matches the existing settings: CLI flag > env (`ECLIPTRA_ANALYSIS`,
`ECLIPTRA_FAIL_ON`) > file > default. Unknown rule IDs in config are an error, so typos don't
silently do nothing.

## 8. Documentation

- New `docs/analysis.md`: modes, exit codes, the severity table (§3), and **one section per
  rule** with what triggers it, why it matters, an example plan, the safer manual procedure,
  and how to suppress it. Anchors (`#l003`) are linked from CLI output (`see docs/analysis.md#l003`).
- `docs/configuration.md`: the `[analysis]` keys and the new flags/env vars in the
  precedence table.
- `docs/how-it-works.md`: replace "Indexes are built with plain CREATE INDEX… plan carefully"
  with a pointer to the analyzer. Add a row to the safety-guarantees table.
- README: a short "Safety analysis" section with one example.
- A unit test checks that every ID in `RULES` has a heading in `docs/analysis.md`.

## 9. Implementation phases

1. **Core and the obvious rules.** `analyze.rs` types, rule table, D001–D004, L002–L005,
   C001–C003, C006, P005, with config overrides and ignores. Unit tests build
   `Database`/`Change` fixtures by hand (no database). Wire into `plan`/`apply`/`check`,
   text and JSON output, exit code 3, `[analysis]` config, `docs/analysis.md`.
2. **Dialect-aware rules.** `Dialect::assess`, Postgres cast and volatility tables:
   D005, L001, L006, L007. Rename heuristics C005, L008, C004. P001–P004. New commands
   `analyze` and `rules`.
3. **Migrations.** `migrate new` annotations, `migrate apply` analysis through replay-diff.
4. **Later (optional).** Severity that depends on table size: introspect
   `pg_class.reltuples` into `Table.estimated_rows: Option<i64>` (serde default, so it stays
   compatible) and lower `L*` by one rank below `analysis.large_table_rows`. Kept out of v1
   so results are deterministic and don't depend on statistics.

## 10. Testing

- **Unit (core):** one positive and one negative test per rule. Negative tests include
  "same change on a newly created table → no finding" and "widening varchar → no L001".
  Tests for threshold logic, overrides, ignore globs, sorting.
- **Unit (postgres):** cast and volatility classification tables.
- **Integration (`tests/integration.rs`):** a real database with a seeded table. Then
  `plan --analysis fail` on a desired schema that sets NOT NULL and drops a column gives
  exit 3 and the expected IDs in JSON. `--analysis warn` gives exit 0. `apply --analysis fail`
  leaves the database unchanged. Config `rules`/`ignore` take effect.
- **Docs test:** every rule is documented (§8).

## 11. Decisions

1. Default mode: `warn`.
2. Analysis failures exit with code **3**, which takes precedence over 2.
3. `--allow-destructive` (and `apply.allow_destructive`) covers D001–D004: they are printed,
   marked `allowed`, and never fail the analysis. `plan` accepts `--allow-destructive` so CI
   can check a plan the way `apply` will run it.
4. The library API is available from phase 1 (`ecliptra_core::analyze`,
   `Driver::plan_with_current`).

## 12. Phase 1 as built

Rules: D001–D004, L002–L005, C001–C003, C006, P005. Differences from the plan above:

- C001 covers only new `NOT NULL` columns without a default (see the table in §4).
- L004 skips constraints whose definition is already `NOT VALID`.
- The documentation test checks for a `### <ID> <name>` heading per rule in
  `docs/analysis.md`; a second test checks IDs are unique and their prefix matches the category.

## 13. Phase 2 as built

Rules: D005, L001, L006, L007, L008, C004, C005, C007, P001–P004, and the `analyze` and
`rules` commands. Differences from the plan above:

- The dialect hook is three methods with default bodies: `assess(change) -> ChangeTraits`
  (`rewrites_table`, `lossy`, `may_fail`, `volatile_default`), `index_shape(index)` and
  `constraint_columns(constraint)`. Index and constraint parsing moved into the dialect too,
  because definitions are engine syntax. Without answers, type and default rules assume the
  worse case and index rules skip.
- New rule **C007 type-change-may-fail** (high): casts that can reject values (narrowing
  integers, parsing text). D005 is kept for casts that silently change values, and C007
  doesn't repeat a change D005 reports. The design had lumped both into D005.
- **C004** is `high`, not `medium`: Postgres always rejects the apply.
- **L007** is named `add-generated-column` and also covers stored generated columns.
- **L008** is `high`, not `medium`: `DROP INDEX` takes `ACCESS EXCLUSIVE` and the single
  transaction holds it through the rebuild, which blocks reads too.
- `analyze` ignores `analysis.mode` and defaults to `fail` (flag and env still win).
  `rules` reads only `[analysis]`, without a database URL.
- The Postgres cast and default tables were checked against a real server: rewrite or not
  via `pg_relation_filenode` before and after, truncation of explicit casts, and the
  enum-value error.

## 14. Phase 3 as built

`migrate new` annotates and gates the migration it generates; `migrate apply` analyzes each
pending versioned migration by replay-diff. Differences from the plan above:

- **Renames.** A replay-diff would see a hand-written `RENAME` as drop + create and report
  critical data loss. A fourth dialect method, `apply_renames(sql, db)`, finds `RENAME`
  statements (tables, columns, constraints, indexes) with a small tokenizer and rewrites the
  "before" schema, including the index and foreign key definitions that mention the old
  names. Schema, type and enum value renames are not handled.
- **What "existing" means.** For `apply`, lock and data rules consider only tables the live
  database has, followed through the renames of the earlier pending migrations. Tables
  created earlier in the same run are empty. For `new`, the replayed migrations stand for
  production.
- **Unanalyzable files** (the declarative diff refuses the change, or the replay fails) are a
  warning, not a failure.
- `migrate new` and `migrate apply` take `--allow-destructive`. On `migrate apply` it only
  affects the analysis, because versioned migrations have no destructive gate.
- Baselines and rebases are not analyzed.
- In JSON, migration findings carry `change` (the derived change's description) instead of
  `step`, since the derived plan isn't printed.

Not yet built: severity based on table size (phase 4).
