# Track 031 review

Independent read of the diff, before the commit. No problem found in the locking, the snapshot, the parts or the shutdown of the helpers. Seven findings, all fixed, with tests for 1 to 4:

1. Medium: `?[count(a)] := *t{a} :limit 5 :offset 1` returned the row that `:offset` skips.
2. Medium: of several bad edges, graph algorithms reported the first one instead of the last.
3. Medium-low: a condition such as `*r{a, b: 'x'}, a >= 0` used a key range that leaves out `a = -0.0`. (Older cases of this: D-031-02.)
4. Low: a type error in a filter was hidden for rows that do not join.
5. Low: a parallel count went on without the lock if another process emptied the range at that moment.
6. Low: a helper gave its connection back to the pool even if it could not read the file.
7. Very low: JSON `0.0` and `-0.0` counted as duplicates in intermediate results.
