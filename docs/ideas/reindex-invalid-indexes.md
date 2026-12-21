# Rebuild invalid indexes in place

Related rule: [L009](../analysis.md#l009-invalid-index).

## Problem

With `apply.concurrent_indexes`, an invalid index is fixed with
`DROP INDEX CONCURRENTLY` followed by `CREATE INDEX CONCURRENTLY`. Between the two:

- an invalid **unique** index, which still rejects duplicates, is gone, so duplicates can
  slip in and make the rebuild fail;
- the name is free, so nothing on the table matches the desired index for a while.

## Idea

Use `REINDEX INDEX CONCURRENTLY <schema>.<name>` when the invalid index already has the
desired definition. Postgres builds a new copy next to the old one and swaps them, so the
name and the uniqueness check stay in place throughout.

## Things to get right

- **Only when the definition matches.** A changed definition still needs drop + create.
- **Leftovers.** A failed `REINDEX CONCURRENTLY` leaves an invalid `<name>_ccnew` (or
  `_ccold`) index. ecliptra must recognize these as its own leftovers: drop them
  concurrently and retry, instead of reporting them as unmanaged drift.
- **Plan output and analysis.** A new step kind (`reindex index …`) in the plan, the
  fingerprint and the L009 hint.
- **Versioned workflow.** Allow `REINDEX INDEX CONCURRENTLY <schema>.<name>` in
  `txmode none` files, with the same verification (the index is valid afterwards) and
  cleanup of `_ccnew` leftovers.
- `REINDEX CONCURRENTLY` exists since Postgres 12, so every supported version (13+) has it.

## Open questions

- Is it worth it for non-unique indexes, where drop + create is just as safe?
