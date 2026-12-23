# Track 030 review

Independent read of the diff, before the commit. Four findings, all fixed, with tests for the first three:

1. High: a zero vector ranked as the nearest neighbour of everything in a bulk-built Cosine index (NaN order).
2. Medium: a very large `k` made the exact search allocate for it.
3. Low: `m: 1` gave an infinite level, and later rows were left out of the index.
4. Very low: the raw vector reader could be misled by a crafted vector key.

Found correct: statement reuse, key order of the bulk write, query reorder, removal of old text entries, Louvain totals.
