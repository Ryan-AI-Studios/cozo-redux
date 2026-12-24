# Track 031 results

Copy of a real Ledgerful store, Windows, 16 threads, Ledgerful's feature set and its SQLite (3.54.1 through `rusqlite` 0.41.1). 12,548 vectors × 768; 47,662 nodes; 340,921 edges. Medians, database kept open. "Original" is the state before track 030 (`ce7d2769`), "Before" is `8fbc26da`. Before and after were run twice in turn; the second round differs by less than 15%.

| Statement | Original | Before | After | Times, against original |
| :--- | ---: | ---: | ---: | ---: |
| Count all edges | 716 ms | 470 ms | 10 ms | 70 |
| PageRank | 2,100 ms | 1,627 ms | 140 ms | 15 |
| Vector search | 227 ms | 25 ms | 10 ms | 23 |
| Vector search, database opened each time | 214 ms | 46 ms | 22 ms | 10 |
| Louvain | 63.6 s | 1,536 ms | 380 ms | 167 |
| Count all nodes | | 100 ms | 5 ms | |
| Count by category | | 202 ms | 28 ms | |
| Louvain on 2,000 chosen nodes | | 819 ms | 130–147 ms | |
| Shortest path over all edges | | 2,737 ms | 762 ms | |
| Export all edges | | 1,036 ms | 293 ms | |
| All links to one target | | 939 ms | 53 ms | |
| Risk by neighbours (row-by-row join) | | 1,306 ms | 755 ms | |

Vector search missed 0 of 10,000 before and after.

## Same results

The result of every statement above has the same hash before and after, and so do 800 lookups by source, all edges, all nodes, counts by category and Louvain (570 communities, modularity 0.709683).

## What each part brings

* Several connections: a scan of all edges by key 352 ms to about 80 ms. More than four bring little, as the thread that collects the rows becomes the limit. So the readers put the finished tuples together themselves (PageRank 167 ms to 140 ms).
* Counting in the index: 26 ms on one connection, 10 ms on several, against 470 ms for reading the rows.
* Taking SQLite's shared lock costs about 75 µs on Windows. Holding it during row-by-row joins brought the search from 17 ms to 10 ms. Helpers take it one after the other, because Windows readers that try at the same moment make each other sleep.
* One bound for all readers of a vector search: without it, each of the 190 parts returned all of its rows.

## For applications

With `mimalloc` as the global allocator of the program, most of these get faster again: PageRank 94 ms, export 185 ms, Louvain 292 ms, search 9 ms. A library cannot choose that for a program.

## What is left

Every connection has to touch the file's pages once after it is opened, which is most of the difference between the two search rows. Row-by-row joins run on one connection (D-031-01).
