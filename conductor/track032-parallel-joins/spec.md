# Track 032: row-by-row joins on several connections

**Status:** Completed. Asked for by the owner on 2026-12-23 for Ledgerful's risk query (D-031-01), with the condition that the shared lock is held for as short a time as possible, because other Ledgerful processes write to the same file.

```
?[id, s] := *node{id: src, risk_score: src_s}, *edge{source: src, target: id}, s = src_s * 0.5
```

## Limits

As in tracks 030 and 031: no change to the on-disk format, rollback journal, CozoScript, results or their order, or error messages.

## Rules

1. The rules of track 031 for several connections apply. The transaction's connection takes the shared lock before the first helper starts and keeps it until the last one has stopped. Helpers never wait for a lock. Write transactions and WAL files use one connection.
2. The left side is read by the transaction's own thread and handed out in chunks. Results come out in the order of the left side.
3. A join gets help only after about 4,096 rows of work, so that short lookups and recursive rules with few new rows are not slowed down.
4. Only one join per transaction has helpers at a time.
5. What is read ahead is bounded, also when a few rows match very many.
6. A query sees one state of the file. The lock is given up before the end only if it is certain that nothing more will be read: a single read-only query whose result comes from one rule that uses no other rule.
