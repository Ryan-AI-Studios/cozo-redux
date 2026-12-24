# Track 032 review

Independent read of the diff before the commit. No wrong rows or order, lost snapshot, deadlock or leaked lock found. Four findings, all fixed:

1. Joins with few rows on the left side and many matches each lost the parallel scans they had. Now a join with more than 4,096 matches per row stays with those, and otherwise the chunks get smaller the more matches there are.
2. A join that was dropped early (`:limit`) waited for each helper to finish its range if a filter let nothing through. Helpers now look every 256 rows that they read.
3. Results read ahead were bounded in rows but not in bytes. Batches now end at 256 KiB as well.
4. The work that decides about help counted the rows returned, not those read.

Tests added for 1 and 2, for a panic in a helper, for joins in write transactions and for filter errors. The test for 2 also caught a mistake in the fix for 4: a closure captured a copy of the counter, so that it stayed at zero.
