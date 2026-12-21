# Design: concurrent index builds (`-- ecliptra:txmode none`)

Status: phases 0 to 3 implemented · Scope: `ecliptra-core`, `ecliptra-postgres`, `ecliptra-cli`

## 1. Goal

Let users ship `CREATE INDEX CONCURRENTLY` and `DROP INDEX CONCURRENTLY` through ecliptra
instead of running them by hand. They opt in with a directive comment at the top of a
migration file, as Atlas does with `-- atlas:txmode none`:

```sql
-- ecliptra:txmode none

CREATE INDEX CONCURRENTLY orders_created_at_idx ON public.orders (created_at);
CREATE UNIQUE INDEX CONCURRENTLY users_email_key ON public.users (lower(email));
```

Postgres refuses these statements inside a transaction block, so such a file can't keep the
guarantee every migration has today: "the migration and its history row commit together".
This design gives that guarantee up **only** for files that ask for it, and puts guarantees
of the same strength back for them (§4):

- nothing is recorded as applied unless the live schema shows it was;
- a failed statement leaves no half-built (`INVALID`) index behind;
- a re-run continues where the last run stopped and never applies a statement twice;
- a file that changes after it partly ran is refused;
- anything that isn't safe outside a transaction is refused **before anything runs**.

## 2. What exists today

- `migrate apply` (`ecliptra-postgres/src/migrations.rs`) holds the session advisory lock
  for the whole run and runs each file with one `batch_execute` inside
  `client.transaction()`, together with its `migration_history` row.
- A multi-statement `batch_execute` is one implicit transaction in Postgres. So
  `CONCURRENTLY` fails **even without** an explicit `BEGIN`. That also applies to
  `load_desired`, which replays migration files in the dev database for analysis, for
  baseline verification and for `migrate new`.
- Today a `CONCURRENTLY` statement fails only when its file runs. Files before it in the same
  run are already committed, so the run stops halfway.
- Introspection (`introspect.rs`) reads every `pg_index` row and doesn't look at
  `indisvalid`. An `INVALID` index left behind by a failed concurrent build looks like a
  healthy one, so `plan` and `check` report "in sync" while the index enforces nothing
  reliable and serves no queries. **This is a bug today**, because users already run
  `CONCURRENTLY` by hand as the L002 hint tells them to.
- `renames.rs` already has a Postgres-aware tokenizer (comments, quoted identifiers,
  string and dollar quoting). It is the basis for the statement splitter below. There is
  still no general SQL parser.
- The declarative `apply` runs the whole plan in one transaction under
  `pg_advisory_xact_lock`.

## 3. The directive

### Syntax

- Directives are `-- ecliptra:<name> <value>` lines in the **leading comment block** of a
  file, which ends at the first line that isn't a comment or blank. Elsewhere in the file the
  same text is an ordinary comment, and the analysis reports it with a warning.
- `txmode` takes one of two values:
  - `file` (the default): the whole file runs in one transaction, as today.
  - `none`: each statement runs on its own in autocommit mode.
- An unknown directive (`-- ecliptra:txmod none`) or an unknown value is a **parse error**
  when the migrations directory is loaded. A typo must never quietly change how a file runs.
- The directive is part of the file content, so the existing checksum covers it. Adding or
  removing it after a file has been applied is a checksum mismatch.

Parsing happens in `ecliptra-core::migrate` (`MigrationFile::parse` gets a
`tx_mode: TxMode` field). It is engine-agnostic: it reads only comments.

### What a `txmode none` file may contain (strict allow-list)

Statements are classified by a new `Dialect::classify_statements(sql) -> Result<Vec<Stmt>>`.
The Postgres version reuses and generalizes the `renames.rs` tokenizer into a shared
`sqlscan` module that splits statements on `;` outside quotes, comments and dollar quotes.

| Allowed | Notes |
|---|---|
| `CREATE [UNIQUE] INDEX CONCURRENTLY [IF NOT EXISTS] <name> ON [ONLY] <table> …` | An explicit name is **required** (§4.3 needs it). The table must be schema-qualified or resolve in a managed schema. |
| `DROP INDEX CONCURRENTLY [IF EXISTS] <schema>.<name>` | One index per statement, no `CASCADE` (Postgres's own limits). |
| `SET [SESSION] maintenance_work_mem / max_parallel_maintenance_workers / statement_timeout / lock_timeout = …` | Session settings for the build. ecliptra restores its own settings after the file. |

Everything else is refused with an error that names the file, the statement and the fix:
"move it to a regular migration". That includes mixing in `ALTER TABLE`, `REINDEX`, data
statements, a non-concurrent `CREATE INDEX`, `BEGIN` or `COMMIT`. The rule is deliberate.
If one file mixed transactional DDL with autocommit statements, a failure could leave any
prefix of it applied, and ecliptra couldn't put that back together safely. With the
allow-list, every statement in such a file has a known way to be undone or redone, and
§4 relies on that.

The reverse check applies too. A `CONCURRENTLY` statement in a `txmode file` migration, a
baseline or a desired-schema file is an error at load time, with a hint to add the directive
or to move the statement. This turns today's failure halfway through a run into a failure
before anything runs.

Both checks run in `plan_migrations` validation, so `migrate status`, `migrate apply
--dry-run` and CI see them without a database connection.

## 4. Data integrity for `txmode none` files

### 4.1 Locking

- The file runs on the same session that holds the session-level advisory lock
  (`run_migrations`). Other ecliptra processes, migrate and declarative alike, stay excluded
  for the whole run, as today.
- Concurrent builds wait for older transactions. During the file ecliptra uses
  `migrations.concurrent_lock_timeout` (new; default: unbounded). A waiting concurrent build
  holds only `SHARE UPDATE EXCLUSIVE`, which doesn't block reads or writes, so waiting is
  safe for traffic. A short timeout would just leave invalid indexes and retries behind.
  `statement_timeout` is set to `0` unless the file sets it.
- A declarative `apply` from another process that is waiting for the ecliptra lock
  (`pg_advisory_xact_lock` inside a transaction) holds a snapshot. The concurrent build waits
  for it, and it waits for the build. Postgres sees the cycle as a deadlock and the waiting
  side's `lock_timeout` ends it. Documented, and covered by an integration test.
  *As implemented (phase 3), Postgres cancels the build rather than the waiter. Every ecliptra
  process now polls for the lock instead of blocking, see §13.*

### 4.2 Progress tracking without misleading older binaries

A new table, `<history_schema>.migration_progress`, has one row per started, unfinished
non-transactional migration:

```
version bigint PRIMARY KEY, name text, checksum text, statements_total int,
statements_done int, last_error text, started_at timestamptz, updated_at timestamptz
```

- `migration_history` gets **no row until the whole file has succeeded and been verified**
  (§4.4). The progress row is deleted and the history row inserted in one transaction.
- The partial state is kept out of `migration_history` on purpose. Older ecliptra
  binaries treat any history row whose `execution` isn't `rebased` as executed, so a
  `partial` value there would make them skip a half-applied migration. With a separate table,
  an older binary sees the migration as pending, re-runs it and fails loudly
  (`relation already exists`). That is safe.
- `statements_done` is updated in its own autocommit statement after each successful
  statement. The update can be lost if the process dies between the two; §4.3 covers that
  window.

### 4.3 Running and resuming each statement

ecliptra already replays migrations in the dev database for analysis, so the **expected**
index definitions after the file are known: `load_desired(before + file)`, run statement by
statement for `txmode none` sources. Before each statement `i ≥ statements_done`, the live
catalog is checked:

| Statement | Live state of the named index | Action |
|---|---|---|
| `CREATE … CONCURRENTLY` | absent | run it |
| | present, `INVALID` (left by an earlier failed run) | `DROP INDEX CONCURRENTLY` it, then run |
| | present, valid, `pg_get_indexdef` equals the expected definition | already done (the process died before the progress update): mark it done, don't run it |
| | present, valid, different definition | **error**: name clash, not ours; nothing is dropped |
| `DROP … CONCURRENTLY` | present | run it |
| | absent | already done: mark it done |
| `SET …` | – | always re-run (session state isn't persisted) |

When a statement fails, for example a unique build on duplicate data or a lock timeout:

1. ecliptra drops, best effort, the `INVALID` index the failed build left
   (`DROP INDEX CONCURRENTLY`). An invalid **unique** index still rejects conflicting
   writes, so leaving it would change application behavior with nothing recorded.
2. It writes `last_error` to the progress row.
3. It stops the run with the original Postgres error and the cleanup result. Later files
   don't run.

If the cleanup itself fails, the error says so and names the index. The next run deletes it
anyway (second row of the table), and the invalid-index rule (§5) reports it meanwhile.

### 4.4 Verification before recording

After the last statement, ecliptra introspects the live tables the file touched and compares
their indexes with the expected after-schema from the dev replay, using the same `diff` the
rest of ecliptra uses. Every index must exist, be **valid** and have the expected definition,
and every dropped index must be gone. Only then is the history row written. If the
comparison fails, the progress row stays, the run errors and nothing is recorded as applied.

### 4.5 Edited or abandoned partial migrations

- On the next run, a progress row whose checksum doesn't match the file is an error:
  "migration V7 was partly applied (2/3 statements) and has changed since".
- `ecliptra migrate status` shows `partial (2/3, last error: …)`.
- `migrate apply` with no flags resumes the partial file before anything else, and the
  fingerprint covers the resume (`p:<version>:<checksum>:<done>` is added to the plan hash).
  What was reviewed is still what runs.
- A new `ecliptra migrate resolve <version> --rolled-back` command is for a user who
  deliberately abandons a partial file. It drops the file's indexes that are already built
  (shown and confirmed first), then deletes the progress row. There is no `--applied`
  shortcut: recording without verification would break §4.4.

### 4.6 Baselines, squash and rebase

- Baselines are always transactional (they only run on empty databases). `squash` renders
  the indexes of `txmode none` files as plain `CREATE INDEX` in the snapshot, which is
  correct for an empty database.
- `squash` refuses while a progress row exists for a version it would squash.
- Baseline verification (`verify_baseline`) and `Replayer` replay through `load_desired`,
  which runs `txmode none` sources statement by statement (`SqlSource` gets a `tx_mode`).

## 5. Analysis changes

| Change | Detail |
|---|---|
| L002 knows about concurrent builds | The analysis input gets the set of indexes built concurrently, from `Dialect::classify_statements` on the file being analyzed. L002 skips them. |
| L008 for concurrent replace | A `DROP … CONCURRENTLY` plus `CREATE … CONCURRENTLY` of the same name doesn't lock the table, but the index is missing in between. The finding stays, at `medium`, with a hint to build under a new name and rename. |
| New **L009 invalid-index** (`high`, locking) | The current schema has an `INVALID` index. Introspection reads `indisvalid` and `Index` gets `valid: bool` (serde default `true`, so serialized `Database` values from operators still load). `diff` treats an invalid index as needing a rebuild, so `check` reports drift instead of "in sync". |
| Directive problems are errors, not findings | They protect integrity, so they can't be turned off with `[analysis.rules]` or `ignore`. |
| L002 hint | "Add `-- ecliptra:txmode none` to a separate migration with `CREATE INDEX CONCURRENTLY …`, or generate it with `migrate new --concurrent-indexes`." This is the prompt the user acts on: the generated file shows it as a comment above the statement. |

## 6. Generating concurrent migrations: `migrate new --concurrent-indexes`

Config: `migrations.concurrent_indexes = false`. Off by default, because it produces two
files.

When the plan contains `CreateIndex` changes on tables that **already exist** in the
replayed schema (the same test L002 uses), `migrate new` writes:

1. `V<n>__<name>.sql`: everything else, transactional, as today.
2. `V<n+1>__<name>_indexes.sql`: `-- ecliptra:txmode none` followed by those indexes,
   rendered with the new `Dialect::render_concurrent(change) -> Option<Vec<String>>`
   (`CONCURRENTLY` inserted after `INDEX` in `pg_get_indexdef` output).

Version `n+1` in sequence mode; `timestamp + 1s` in timestamp mode. Rules that keep the result
correct:

- Indexes on tables created in the same plan stay in file 1. They're empty, and plain is
  faster and transactional.
- `DropIndex` stays in file 1 in v1. Moving it is unsafe when the same plan drops or retypes
  the index's columns, and a plain `DROP INDEX` is quick.
- A changed definition under the same name (drop + create) stays in file 1 with its L008
  finding. A concurrent build can't reuse a name that exists. The finding's hint describes
  the rename approach.
- Without the flag, nothing changes. The L002 comment written into the file includes the
  hint from §5, so the user can split the file by hand.

`migrate new --empty --txmode none` writes an empty file that has the directive and the
allow-list as comments.

## 7. Declarative `apply` (phase 3)

Config: `apply.concurrent_indexes = false`. A desired-schema file can't carry the directive.
Postgres normalizes the SQL, and `pg_get_indexdef` never says `CONCURRENTLY`, so the option is
set in config.

- `build_plan` marks `CreateIndex` steps on existing tables as `phase: concurrent`. They
  render with `render_concurrent`, and the plan output groups them under
  "after commit, without a transaction".
- `apply` takes the **session** advisory lock once (same key, so it still excludes every other
  ecliptra process). It runs the transactional steps in one transaction as today, commits,
  then runs each concurrent step under the rules of §4.3 and writes the `schema_history`
  row last.
- The fingerprint includes a phase marker only when concurrent steps exist, so fingerprints
  stored by existing operators stay valid.
- Declarative apply resumes by design. If the concurrent phase fails, the next `apply`
  recomputes the plan from the live schema. The transactional part is already done, invalid
  indexes come back as rebuild steps (L009), and only the missing indexes remain.

Out of scope here: `CREATE UNIQUE INDEX CONCURRENTLY` + `ADD CONSTRAINT … USING INDEX` for
L005, and `NOT VALID` + `VALIDATE` for L004. They follow the same two-phase structure later.

## 8. Rollout

| Phase | Contents | Done when |
|---|---|---|
| 0 ✓ | Introspect `indisvalid`, `Index.valid`, L009, invalid index counts as drift. | Implemented. |
| 1 ✓ | `sqlscan` splitter, directive parsing, allow-list and reverse check, `SqlSource.tx_mode`, non-transactional execution with progress, resume, cleanup and verification, `migrate status` and `migrate resolve`, L002/L008 changes. | Implemented; see §11 for where it differs from this plan. |
| 2 ✓ | `migrate new --concurrent-indexes`, `--empty --txmode none`, docs. | Implemented; see §12. |
| 3 ✓ | Declarative `apply.concurrent_indexes`. | Implemented; see §13. |

Documentation to update: `migrations.md` (remove the "not supported yet" limitation; add a
"Non-transactional migrations" section), `how-it-works.md` (the "All or nothing" row becomes
"per file; `txmode none` files per statement, with resume and verification"), `analysis.md`
(L002 hint, L008, L009), `configuration.md` (the three new keys).

## 9. Tests

Unit (`ecliptra-core`, `ecliptra-postgres`, no database):

- Splitter: `;` inside `'…'`, `"…"`, `$$…$$`, `$tag$…$tag$`, nested `/* */`, `--` comments;
  a trailing statement without `;`.
- Directive: only in the leading block; an unknown name or value is an error; CRLF files;
  the checksum changes when the directive is added.
- Allow-list: each allowed form; each refused form (mixed DDL, unnamed index, `CASCADE`,
  `BEGIN`); `CONCURRENTLY` in a `txmode file` file or in a baseline.
- Plan fingerprint includes resume state; `plan_migrations` puts a partial file first.

Integration (compose Postgres, CI matrix 13 to 18):

1. Happy path: a `txmode none` file builds two indexes; the history row is written; the
   progress row is gone; the indexes are valid.
2. **Concurrent writes:** a background task inserts and updates the table while the
   migration builds a unique index. Afterwards the index is valid, `amcheck`'s
   `bt_index_check(…, heapallindexed => true)` passes, and the row count matches.
3. Unique build on duplicate data: the error is shown, no invalid index is left, there is no
   history row, and the progress row has `last_error`. After removing the duplicates, the
   re-run resumes and succeeds.
4. Crash window: put a valid matching index and a stale `statements_done` in place by hand;
   the re-run skips the statement without running it twice. With a different definition
   under the same name, the re-run errors and drops nothing.
5. Leftover invalid index from a cancelled build (`pg_cancel_backend` during the build):
   the next run drops it and rebuilds; `plan` and `check` report L009 and drift meanwhile.
6. File edited after a partial run: refused. `migrate resolve --rolled-back` cleans up.
7. Mixed file and `CONCURRENTLY` without the directive: refused at plan time; no earlier
   file in the same run is executed.
8. Squash and baseline rebase over a history that contains `txmode none` files.
9. An older-binary simulation: read `migration_history` with a partial migration in progress
   and see it as pending.
10. Phase 3: declarative apply with `concurrent_indexes`, failure in the concurrent phase,
    then a converging re-run; another declarative apply waiting on the lock times out
    cleanly.

## 10. Open questions

1. **Directive name.** `-- ecliptra:txmode none` copies Atlas's spelling, so it's familiar.
   The alternative is `-- ecliptra:no-transaction`. Recommendation: `txmode`, which leaves room
   for an `all` value later (the whole run in one transaction).
2. **`REINDEX … CONCURRENTLY`** in the allow-list. It's useful, but a failure leaves
   `<name>_ccnew` indexes that need their own cleanup rule. Recommendation: phase 1.5.
3. **`concurrent_lock_timeout` default.** Unbounded is safe for traffic, but an operator
   rollout can then hang behind one long query. A large finite default such as `1h` is
   another option.
4. **Partitioned tables** (Postgres can't build concurrently on the parent). They aren't
   managed today. When they are, the build has to be split per partition followed by
   `ALTER INDEX … ATTACH PARTITION`.

## 11. Phase 1 as implemented

Decisions taken, and differences from the plan above:

- **Directive spelling and timeout default** (open questions 1 and 3): `-- ecliptra:txmode none`,
  and `migrations.concurrent_lock_timeout` unset waits as long as it takes (`"1h"` and similar
  values are accepted; durations gained the `h` unit).
- **Stricter allow-list.** `CREATE INDEX CONCURRENTLY` must name the index and schema-qualify
  the table, and may not use `IF NOT EXISTS`; `DROP INDEX CONCURRENTLY` must schema-qualify
  the index. That way the index ecliptra looks up when resuming is the one the statement
  builds, whatever the `search_path`, and an index that existed before is never mistaken for
  one the migration built.
- **Indexes on managed tables only.** The expected definitions come from the dev replay, which
  sees only the managed schemas, so a file touching another table is refused before it runs.
- **Validation runs in the CLI when the directory is loaded** (`migrate status`, `apply`,
  `new`, `squash`) and again in the driver under the lock, rather than inside
  `plan_migrations`, because it needs the dialect.
- **L008** is skipped for a concurrent drop and rebuild of the same name, rather than kept at
  `medium`: findings have no per-instance severity. `analysis.md` explains that the index is
  missing during the rebuild.
- **The progress row stores the statements**, so that `migrate resolve` knows what the
  migration built even when the file has since changed or disappeared.
- **`migrate resolve` drops** indexes built by completed statements and an invalid index left by
  the interrupted one. A valid index from the interrupted statement is left in place and
  reported, because nothing proves the migration built it.
- **Not done:** rejecting `CONCURRENTLY` in desired-schema files. It is harmless there: a file
  holding only that statement loads normally, and in a larger file Postgres rejects it with its
  own error. Also not done: the declarative-apply deadlock test, which belongs to phase 3.

## 12. Phase 2 as implemented

Implemented as planned in §6, with these additions:

- **The rule for what moves lives in core** (`plan::concurrent_index_steps`), so other engines
  reuse it through `Dialect::render_concurrent`. On top of the rules in §6, a **unique** index
  on a table that a foreign key added by the same plan references stays in the transactional
  file. The key may need the index, and the transactional file runs first. An index whose
  definition the dialect can't read counts as unique.
- **One analysis for both files.** The plan is analyzed once, with the moved indexes marked as
  concurrent, and each finding is written into the file that holds its step. A failing
  analysis writes neither file.
- **A tip** is printed when the flag is off and some index builds could move.
- **An empty `txmode none` file is valid**, so `migrate new --empty --txmode none` can be
  committed and filled in later. A file holding only `SET` statements is still an error.
- `--txmode` needs `--empty`, and `--concurrent-indexes` conflicts with it.

## 13. Phase 3 as implemented

Implemented as planned in §7, with these differences:

- **The flag is also on the command line.** `plan`, `apply`, `check` and `analyze` take
  `--concurrent-indexes`, which overrides `apply.concurrent_indexes = false`.
  `apply.concurrent_lock_timeout` (default: no limit) bounds the lock waits of the concurrent
  phase. Without either, plans and fingerprints are exactly as before.
- **Which steps move** is `concurrent_index_steps` from phase 2, plus invalid indexes: their
  drop is rendered `DROP INDEX CONCURRENTLY IF EXISTS` and moves with the rebuild. If the
  rebuild can't move, the drop doesn't either. `use_concurrent_indexes` marks the steps
  (`Step.concurrent`) and moves them to the end of the plan. The fingerprint adds a marker only
  when such steps exist.
- **Two history rows.** `schema_history` gains a `phase` column (`transaction` or
  `concurrent`; added with `ADD COLUMN IF NOT EXISTS`, older rows read `transaction`). The
  transactional part commits with its own row. The concurrent part writes its row once every
  index is built and verified. A run that fails in between leaves the first row only, and the
  error says the transactional part is committed.
- **Each build follows §4.3:** an existing valid index with the planned definition is skipped,
  an invalid one is dropped concurrently first, an index with another definition is an
  error. A failed build drops the invalid index it left, and a finished build is checked to
  be valid with the planned definition.
- **Polling locks.** The deadlock in §4.1 is real, but Postgres picks the concurrent build as
  the victim, not the waiter, so the build fails and leaves an invalid index. This affected
  phase 1 migrations as well. Every ecliptra lock (declarative apply, `migrate apply`,
  `migrate resolve`) is now taken with `pg_try_advisory_(xact_)lock` in a loop, sleeping on
  the client side between attempts. Between statements a `READ COMMITTED` transaction holds
  no snapshot, so the build doesn't wait for it. The wait is still bounded by `lock_timeout`.
  An integration test queues a migration behind a concurrent build and fails with blocking
  locks.
- **Not done:** `REINDEX CONCURRENTLY` for invalid indexes (a drop and rebuild does the same
  for btree), partitioned tables (concurrent builds aren't supported on them, and ecliptra
  doesn't manage them), and the two-step patterns for L004 and L005.
