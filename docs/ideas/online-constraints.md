# Online constraints in `apply`

Related rules: [L003](../analysis.md#l003-set-not-null-scan),
[L004](../analysis.md#l004-validating-constraint),
[L005](../analysis.md#l005-index-backed-constraint). Builds on phase 3 of
[concurrent indexes](../design/concurrent-indexes.md).

## Problem

With `apply.concurrent_indexes`, index builds no longer block writes, but adding a
constraint to an existing table still does:

- **Primary key, unique (L005).** The index behind the constraint is built under
  `ACCESS EXCLUSIVE`, so reads and writes wait for the whole build.
- **Check, foreign key (L004).** Every existing row is checked in the same statement: a full
  scan under `ACCESS EXCLUSIVE` for a check, `SHARE ROW EXCLUSIVE` on both tables for a
  foreign key.
- **`SET NOT NULL` (L003).** A full scan under `ACCESS EXCLUSIVE`, unless a valid
  `CHECK (col IS NOT NULL)` already proves it.

Today the analysis shows the safe sequence and the user runs it by hand before `apply`.

## Idea

Extend the two-step `apply` from phase 3, under the same opt-in (or a sibling option such as
`apply.online_constraints`):

| Change | In the transaction | After commit |
|---|---|---|
| Unique / primary key | – | `CREATE UNIQUE INDEX CONCURRENTLY <name>`, then a short transaction: `ADD CONSTRAINT <name> UNIQUE USING INDEX <name>` (or `PRIMARY KEY USING INDEX`) |
| Check | `ADD CONSTRAINT … NOT VALID` | `VALIDATE CONSTRAINT` (`SHARE UPDATE EXCLUSIVE`, doesn't block writes) |
| Foreign key | `ADD CONSTRAINT … NOT VALID` | `VALIDATE CONSTRAINT` (`SHARE UPDATE EXCLUSIVE` on the table, `ROW SHARE` on the referenced one; writes continue) |
| `SET NOT NULL` | `ADD CONSTRAINT <tmp> CHECK (col IS NOT NULL) NOT VALID` | `VALIDATE CONSTRAINT <tmp>`; `SET NOT NULL` (no scan); `DROP CONSTRAINT <tmp>` |

`NOT VALID` already protects every new and updated row from the moment the first transaction
commits, so data integrity for new writes holds before validation finishes.

## Things to get right

- **Drift between the steps.** A `NOT VALID` constraint shows up in `pg_get_constraintdef`
  with `NOT VALID`, so the diff sees it as different from the desired constraint. The diff
  should treat "same definition, not yet validated" as a step of its own (`VALIDATE`)
  instead of a drop and re-add. That also makes an interrupted run converge: the next plan
  only validates.
- **Failed validation.** Existing rows that break the constraint make `VALIDATE` fail. The
  constraint stays `NOT VALID` and keeps checking new rows, which is safe to leave. The
  error should say which constraint and suggest a query that finds the offending rows.
- **Failed unique build.** Same as phase 3: drop the invalid index and report the duplicates.
- **`USING INDEX` limits.** The index must be a plain btree unique index with no
  expressions or predicate, and the constraint takes the index name. Deferrable constraints
  and `NULLS NOT DISTINCT` need checking. Anything that doesn't fit stays in the transaction
  (L005 still fires). Exclusion constraints have no online path.
- **Primary keys** also need the columns `NOT NULL`; combine with the `SET NOT NULL`
  sequence above, or keep it in the transaction when the columns are nullable.
- **Ordering.** A foreign key that references a new unique constraint must wait until that
  constraint exists, so it moves to the end of the concurrent phase.
- **Fingerprint and history.** Same as phase 3: steps are marked, a marker is added only when
  present, and the concurrent history row is written last.
- **Versioned workflow.** `migrate new --concurrent-indexes` could write the same split:
  the `NOT VALID` part in the transactional file and `VALIDATE` in a second regular file
  (`VALIDATE` can run in a transaction; it only needs to be a separate one).

## Open questions

- One option for everything, or `concurrent_indexes` plus `online_constraints`?
- Should a temporary check constraint for `SET NOT NULL` be named predictably so that an
  interrupted run can find and finish it?
