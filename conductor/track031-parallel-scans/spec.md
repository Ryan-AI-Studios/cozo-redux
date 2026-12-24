# Track 031: whole-relation reads on SQLite

**Status:** Completed. Minted under the owner's goal of 2026-12-23: "work towards best possible" for counting links, PageRank and vector search, "to the extent possible". Closes D-030-02 as far as the file format allows.

## Targets (set before the work, against the state before track 030)

| | After 030 | Best possible, as estimated |
| :--- | ---: | ---: |
| Count all links | 1.5x | 5x |
| PageRank | 1.3x | 15x |
| Vector search, store open | 9x | 26x |

## Limits

The same as in track 030: no change to the on-disk format, rollback journal, CozoScript, results or their order, errors that Ledgerful matches on, or `cos_dist`. A `WITHOUT ROWID` table is left out for that reason: it would rewrite existing stores.

## Rules for several connections

1. The statement that began the scan stays open until the end, so nobody can commit meanwhile and all connections see the same data.
2. Helpers never wait for a lock (busy timeout 0). If none gets one, the transaction's own connection reads on.
3. One connection only in write transactions, in WAL mode and for short ranges.
4. Rows come out in key order, and an error comes after the rows before it.
5. Dropping the scan joins the threads and leaves no lock behind.
