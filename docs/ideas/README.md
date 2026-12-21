# Ideas

Follow-ups that aren't planned yet. Each file describes the problem, a possible approach and
the open questions. When one is picked up, it becomes a design note in [`../design`](../design).

| Idea | Rules | Summary |
|---|---|---|
| [Online constraints in `apply`](online-constraints.md) | L003, L004, L005 | Add unique and primary keys over a concurrently built index, and check and foreign keys as `NOT VALID` + `VALIDATE`. |
| [Rebuild invalid indexes in place](reindex-invalid-indexes.md) | L009 | Use `REINDEX INDEX CONCURRENTLY` instead of drop + create. |
| [Partitioned tables](partitioned-tables.md) | – | Manage partitioned tables and their partitions, and build their indexes without blocking writes. |
