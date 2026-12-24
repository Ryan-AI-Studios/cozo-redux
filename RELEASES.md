# CozoDB-redux Release Notes

## v0.9.2-redux

Track **032**. No on-disk format change, no CozoScript change, same results.

### Performance

* **Joins that look up rows one by one are read by up to eight connections on SQLite**, once they turn out to be long. On the store described under 0.9.0, `?[id, s] := *node{id: src, risk_score: r}, *edge{source: src, target: id}, s = r * 0.5` takes 387 ms instead of 862 ms, and the join itself 82 ms instead of 496 ms. Write transactions, files in WAL mode and builds without the `rayon` feature use one connection as before.
* **A single read-only query gives up SQLite's shared lock after its last read** if its result comes from one rule that uses no other rule. Until now it kept the lock until the end of its transaction. For the query above, others can commit after 0.12 s instead of 1.08 s. A commit that arrives in the first 20 to 40 ms can still wait as long as before, because SQLite then keeps the additional connections out.

## v0.9.1-redux

No on-disk format change, no CozoScript change.

### Fixed

* **A filter on a key column could miss rows with unusual numbers.** `*rel{a, b}, a >= 0` left out a row with `a = -0.0`, although the filter itself accepts it. The same happened with integers beyond 2^53 that were compared with a float, and with floats beyond the range of a 64-bit integer. The bug is older than this fork. Queries can now return rows that were missing before. Stored data was never affected.

## v0.9.0-redux

Tracks **030** and **031**, dependency and SQLite fixes. The middle number goes up because of the changes listed in [BREAKING.md](BREAKING.md).

No on-disk format change, no CozoScript change.

### Performance

Measured on a copy of a real Ledgerful store on Windows: SQLite, 12,548 vectors of 768 dimensions, 340,921 edges. Medians, before and after.

| Statement | Before | After |
| :--- | ---: | ---: |
| `::hnsw create` (`m: 16`, `ef_construction: 100`) | 346.8 s | 2.8 s |
| Vector search, `k: 100, ef: 100`, database kept open | 227 ms | 10 ms |
| Vector search, database opened for each query | 214 ms | 22 ms |
| Replacing a row that has an indexed vector | 133 ms | 36–41 ms |
| `*edge{source, target}, source = 'x'` | 689 ms | 0.4 ms |
| `CommunityDetectionLouvain` | 63.6 s | 0.4 s |
| `PageRank` | 2,100 ms | 140 ms |
| Counting all rows of a relation | 716 ms | 10 ms |

* **`::hnsw create` builds the index in memory** and then writes the same rows as before in key order, in the same transaction. The same vectors now always give the same index. Vectors that a search could not reach (10 of 12,548 in that store) are linked in. Indexes on several fields, on lists of vectors or on F64 vectors, and those with `extend_candidates`, are still built row by row.
* **Vector search compares the query with every row when that is cheaper** than following the links of the index, which is up to about `500 * ef` rows. The result is then exact. In 100 queries for the nearest 100, the index missed 416 of 10,000 rows, and now none. Indexes with a `filter` or product quantization, and larger ones, are searched through their links as before.
* **`x = 'text'` after a relation whose first column is `x`** reads only the matching rows, as `*rel{x: 'text'}` always did.
* `CommunityDetectionLouvain` keeps the totals of each community instead of adding them up again for each node. Same communities on the store above.
* **Long SQLite scans are read by up to eight connections at once**, after the first megabyte. Rows still come in key order and from one state of the database. Write transactions, files in WAL mode and builds without the `rayon` feature use one connection as before. See [BREAKING.md](BREAKING.md).
* **`?[count(x)] := *rel{x}` counts without reading the rows**, on every storage engine.
* **Columns that a query does not use are not decoded**, and if it uses only key columns, SQLite reads just its index.
* `*rel{col: 'text'}` on a column that is not the first no longer copies the whole relation into memory first.
* Joins that look up one row at a time keep SQLite's file lock instead of taking it for each row, which costs about 75 µs on Windows.
* Graph algorithms number their vertices through a hash map, and intermediate results are kept in a sorted list instead of a tree.
* SQLite reuses its range statements and reads through a memory map (up to SQLite's limit of 2 GB; the rest of a larger file is read as before). Writes, locks and the journal are unchanged. See [BREAKING.md](BREAKING.md).

### Dependencies

* **Vendored crates now reach downstream users.** `graph`, `graph_builder`, `fast2s` and `tikv-client` are path dependencies instead of `[patch.crates-io]` entries, which Cargo ignores for dependents. A git dependency on `cozo` no longer pulls in `fxhash` (RUSTSEC-2025-0057) or `bincode` (RUSTSEC-2025-0141), and works with current rayon releases (tested with 1.12).
* `swapvec` and `fast2s` use `postcard` without its default features, which removes `heapless` and `atomic-polyfill` (RUSTSEC-2023-0089).
* `chrono-tz` (RUSTSEC-2026-0555, RUSTSEC-2026-0559) is behind the new default feature `timezone`. See [BREAKING.md](BREAKING.md) if you set `default-features = false`.
* The vendored `graph_builder` requires `memmap2` 0.9.11 or later instead of 0.5.10 (RUSTSEC-2026-0186).
* This repository's own `Cargo.lock` has no known vulnerabilities (`cargo audit`, checked weekly in CI). Downstream users resolve their own versions.
* Builds without future-incompatibility warnings on current Rust (CI uses 1.100.1). No change to errors or messages.
* Removed the unused Node.js binding, and with it 41 Dependabot alerts in its installer's dependencies. See [BREAKING.md](BREAKING.md).
* CI builds a crate outside the workspace against each commit (`scripts/check-downstream.sh`).

### SQLite

* **Waits for a busy database.** When another process holds a conflicting lock, operations wait up to five seconds before failing with `database is locked`. This covers brief overlaps, not a writer that holds the lock for minutes, such as a large `::hnsw create`.
* Write transactions take the write lock when they start (`begin immediate`), because SQLite does not wait when a transaction that has already read needs to start writing.
* Opening an existing database only reads, so it does not wait for another process's write transaction.
* A locked database returns an error where it could panic: on open, when starting a read, and in range deletes.

### Fixed

* **Replacing a row left its old words in the full-text index**, and its old entries in the LSH index, if the relation had no plain index as well. Searches for words that were no longer in a row found it. Entries that are already stale stay until the index is dropped and created again.
* **Removing or replacing a vector left wrong link counts in the HNSW index** (357 after 50 replaced rows), so later changes kept too few or too many links. Counts that are already wrong stay until the index is dropped and created again.
* **Two processes creating relations in one SQLite file could give both relations the same internal id**, which mixed their rows. The last id is now re-read inside the write transaction that creates a relation.
* The timer thread of a query with `:timeout` ends with the query instead of sleeping for the full timeout.

## v0.8.2-redux

HNSW create/search spikes **021–029**. No on-disk format change. Ledgerful `::hnsw create { dim, dtype: F32, fields, distance: L2, m, ef_construction }` is unchanged.

### Performance (KEEP)

* **Create-wide VectorCache** (Track 023) — `::hnsw create` reuses one vector cache for the whole build. 14k×768 SQLite create dropped from ~19.9 min to ~12.6 min. Incremental `:put` still uses a fresh cache.
* **Parallel parent-tuple k-NN** (Track 029) — `HnswSearchRA` runs parent rows in lazy chunks of 8 when the storage snapshot is concurrent-read-safe (mem read txs, RocksDB, fjall). SQLite stays sequential. Same neighbors as sequential eval.

### Measured and not shipped (KILL)

* SIMD wide L2 (022), bulk create (024), skip-drop incremental rebuild (025), faster Ledgerful `m`/`ef_construction` presets (026), construction-time PQ (027), GPU distance oracle (028). Stay `m:16`, `ef_construction:100`. No `::hnsw optimize`.

### Compatibility tightening (`::hnsw train_pq`)

* `train_pq` requires L2. Cosine indexes are rejected (LUT is L2-only).
* `centroids` must be `1..=256`.
* PQ search re-ranks survivors with exact `v_dist`. `bind_distance` is exact L2, not ADC.

`hnsw_convert_to_pq` is not implemented. Cosine ADC is still absent (D-012-01).

### Compatibility

* No storage-format break vs 0.8.1-redux. Existing SQLite / RocksDB / fjall / mem databases open as before.
* `StoreTx::is_concurrent_read_safe` is new with default `false` (additive).
* See [BREAKING.md](BREAKING.md) for 0.8.1-redux storage/API breaks that still apply when upgrading from upstream 0.8.0 or `sled`.

## v0.8.1-redux

This release focuses on critical security remediations, storage backend modernization, and dependency decoupling across 6 major development tracks.

### Security Remediations

* **pyo3 Security Update** (Track 015) — Resolved OOB read vulnerabilities in `PyList` and `PyTuple` iterators by upgrading to pyo3 0.29.x.
* **tikv-client Hardening** (Track 020) — Upgraded and vendored `tikv-client` 0.4.0 with a patched `tonic` 0.11 stack. Resolved 6 security advisories in the `storage-tikv` path including `protobuf` recursion crashes, `rand` unsoundness, and multiple `rustls-webpki` CVEs.
* **Unsafe Allocator Removal** (Track 015) — Removed `wee_alloc` and other unmaintained allocator crates to improve system stability and security.
* **Modernized Crypto & TLS** — Swapped `atty` for `is-terminal` and upgraded `cbindgen` to resolve secondary audit findings.

### Storage & Dependency Modernization

* **sled → fjall Migration** (Track 019) — Replaced the unmaintained `sled` storage engine with `fjall`, a modern LSM-based engine, improving stability and performance for persistent key-value storage.
* **Serialization Overhaul in swapvec & fast2s** (Track 017) — Fully migrated from `bincode` (unmaintained) to `postcard` for internal data-value serialization in auxiliary storage crates.
* **jieba-rs Decoupling** (Track 016) — Removed `include-flate` and `proc-macro-error2` build dependencies by externalizing the `jieba` dictionary loading, significantly speeding up build times and reducing binary footprint.
* **fxhash Elimination** (Track 018) — Removed unmaintained `fxhash` and `graph` vendor dependencies in favor of `rustc-hash` for deterministic, high-performance hashing in graph algorithms.

### Infrastructure

* **ChangeGuard Integration** — Hardened the CI gate with ChangeGuard-verified behavior and provenance tracking for all security-sensitive edits.

## v0.8.0-redux

This is the consolidated release of the CozoDB-redux fork, incorporating 14 major development tracks for performance, security, and HNSW stability.

### New features

* **Product Quantization for HNSW** (`::hnsw train_pq`) — train codebooks on existing indexes to reduce vector storage and speed up approximate search.
* **In-loop predicate filtering for HNSW** — `filter:` clauses in HNSW queries now use biased traversal with `ef` expansion for correct K-results.

### Bug fixes

* **HNSW Engine Hardening** — Two-phase removal logic ensures no stale edges remain in the graph after deletion, preventing "key not found" panics.
* **Safe Error Propagation** — Replaced internal `unwrap()` and `expect()` calls with `miette`-based `Result` propagation across HNSW and storage layers.
* **HNSW graph repair on deletion** — Former neighbors whose degree drops too low are automatically reconnected via heuristic candidate selection.
* **HNSW metadata deserialization safety** — Added `decode_metadata` helper; all metadata deserialization paths now guard against short buffers, preventing index-out-of-bounds panics during semantic indexing.

### Performance & Efficiency

* **Parallel query execution** — Parallel iterators for joins, filters, unification, and FTS scoring.
* **Memory Efficiency** — `DataValue` shrinking and `SmallVec`-backed `Tuple` implementation to reduce heap overhead.
* **Allocation-free storage** — Elimination of `to_vec()` allocations in range scans across `MemStorage`, `TempStorage`, and `sled`.
* **TempStore write-buffer** — Optimized write path for temporary relations.

### Infrastructure & Security

* **Security Guardrails** — Automated `gitleaks`, `semgrep`, and `pre-commit` infrastructure.
* **Modernized Dependencies** — Migrated to `web-time`, `postcard`, and patched `lz4_flex`/`tokio` vulnerabilities.
* **Clean Hygiene** — Removed unmaintained/deprecated crates (`lazy_static`, `adler`, `fxhash`).

### Compatibility

* Preserves all upstream CozoScript syntax.
* Backward-compatible `HnswIndexManifest` loading.
* Full test suite validation (246 tests).
