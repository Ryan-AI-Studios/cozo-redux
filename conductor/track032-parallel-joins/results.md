# Track 032 results

Copy of a real Ledgerful store, Windows, 16 threads, SQLite as bundled with `sqlite3-src`. 47,662 nodes, 340,921 edges. Medians of five, database kept open. "Before" is 0.9.0 (`53c16449`). Both were measured one after the other on the same copy, while other programs were using the PC. On a quiet PC an earlier build of this track took 333 ms instead of 742 ms for the risk query. All results have the same hash before and after.

| Statement | Before | After |
| :--- | ---: | ---: |
| Risk by neighbours (the query in the spec) | 862 ms | 387 ms |
| The join alone (`count` of it) | 496 ms | 82 ms |
| The same query, edges first | 1,578 ms | 555 ms |
| A value column of all edges, by node | 918 ms | 327 ms |
| Edges to nodes with a risk above 0 (whole keys) | 1,140 ms | 219 ms |
| Reachable in three steps from five nodes | 167 ms | 91 ms |
| First 20 rows of the join | 0.9 ms | 0.6 ms |

Made-up data, few rows on the left side with many matches each:

| | Before | After |
| :--- | ---: | ---: |
| 12 rows with 50,000 matches each | 459 ms | 295 ms |
| 40 rows with 3,000 matches each | 174 ms | 23 ms |
| Either of them with a filter and `:limit 5` | 5 ms | 3 ms |

What remains of the risk query is mostly 341,000 rows of results that come down to 23,000 different ones. That part does not touch the file.

## Lock

| Another connection could commit after | Before | After |
| :--- | ---: | ---: |
| Risk query | 1,078 ms | 116 ms |
| All edges | 377 ms | 93 ms or less |

(The probe starts 90 ms after the query, so that it does not get in the way of the helpers.)

Before, SQLite kept the shared lock until the end of the transaction, because the statement that had looked up the relation at the start was never reset.

One commit that arrives some time after the start of the risk query, median wait of nine, longest in brackets:

| Arrives after | Before | After |
| ---: | ---: | ---: |
| 5 ms | 1,192 ms (1,541) | 28 ms (574) |
| 20 ms | 1,217 ms (1,523) | 1,103 ms (1,211) |
| 40 ms | 1,207 ms (1,316) | 553 ms (574) |
| 80 ms | 1,199 ms (1,302) | 103 ms (141) |
| 150 ms | 864 ms (872) | 6 ms (23) |
| 300 ms | 672 ms (765) | 7 ms (16) |

A commit that arrives in the first 20 to 40 ms can come before the helpers. SQLite lets no new reader in while a writer waits, so the query goes on with one connection, and the writer waits about as long as before. A writer that commits without a pause has the same effect.
