# Track 030: speed and accuracy of what Ledgerful runs

**Status:** Completed. Minted under the owner's goal of 2026-12-23: "with Ledgerful in mind, make this fork 100x faster, 100x more accurate for Ledgerful than it currently is". Closes D-021-01.

## Metrics (fixed before the work)

* Speed: wall time of the CozoScript statements Ledgerful issues, on a copy of its real store.
* Accuracy: rows of the exact nearest `k` that a vector search misses.

A multiple is reported as measured, also where it is below 100.

## Limits

No change to the on-disk format, rollback journal, CozoScript, `::hnsw create` parameters, errors that Ledgerful matches on, or `cos_dist` (Ledgerful reproduces it bit by bit). No weaker durability. Results only change by getting more complete.

## Relation to earlier tracks

**024** (bulk create) was killed because writing took 0.94% of the time. This track does not batch writes for their own sake: it takes the graph out of the store while building, which is the 82.5% that **023** left (D-021-01).
