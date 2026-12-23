# Track 030 results

Copy of a real Ledgerful store, Windows, 16 threads, Ledgerful's feature set. 12,548 vectors × 768, `m: 16`, `ef_construction: 100`, L2; 47,662 nodes; 340,921 edges. Baseline is `ce7d2769`.

| Statement | Before | After | Times |
| :--- | ---: | ---: | ---: |
| `::hnsw create` | 346.8 s | 2.8 s | 123 |
| `*edge{source, ...}, source = $id` | 689 ms | 0.4 ms | 1,800 |
| Louvain | 63.6 s | 1.6 s | 40 |
| Vector search, database kept open | 227 ms | 25 ms | 9 |
| Vector search, database opened each time | 214 ms | 46 ms | 5 |
| Replace a row with an indexed vector | 133 ms | 36–41 ms | 3–4 |
| Read all edges | 716 ms | 492 ms | 1.5 |
| PageRank | 2.10 s | 1.57 s | 1.3 |

| Accuracy | Before | After |
| :--- | ---: | ---: |
| Missed of the nearest 100 (10,000 rows) | 416–423 | 0 |
| Missed of the nearest 10 (1,000 rows) | 7–9 | 0 |
| Queries with all 100 right | 10 of 100 | 100 of 100 |
| Vectors no search can reach, after create | 10 | 0 |
| Wrong link counts after 50 replaced rows | 357 | 0 |

The queries are stored vectors, mixes of two and noisy ones, so real queries may have missed more before.

## Same results

Hashes of these are equal before and after: 800 lookups by source (four rule shapes), all edges, all nodes, counts by category, Louvain (570 communities, modularity 0.709683).

An index from the new build works in the old version and the other way round (search, replace, check).

## What each part brings

* Memory map: search 90 ms to 25 ms, whole reads about 1.4 times.
* The index made by the new build, searched through its links by the old version: 396 missed of 10,000, against 416–423 for the old build.

## Why not 100 times everywhere

An exact search has to read 38 MB of vectors from the file. A whole read of the edges is bound by SQLite's two lookups per row (D-030-02).
