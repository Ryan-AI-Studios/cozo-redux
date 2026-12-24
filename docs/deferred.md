# Deferred items (CozoDB-redux)

Track-scoped findings and intentional deferrals that are **not** blocking completion, but must
not be lost. Update when fixed or when a track owns the work.

Med/high never belong here — they block the owning track.

## From Track 009 (search performance)

| ID | Severity | Item | Notes | Owner |
|---|---|---|---|---|
| D-009-01 | — | Outer-loop parallel KNN (`StoreTx: is_concurrent_read_safe()`) | **Closed.** **029** KEEP landed `d624d1de` (#6): trait default false; SQLite explicit false; mem Reader / RocksDB / fjall true; chunked lazy rayon (threshold 8, `map_init` stacks). Ledgerful still single `$query_vec`. | **029** |

## From Track 012 (PQ)

| ID | Severity | Item | Notes | Owner |
|---|---|---|---|---|
| D-012-01 | — | PQ on construction; re-rank; cosine; `hnsw_convert_to_pq` | **027** killed construction-PQ (14k dist 14.55% of create). Landed: `train_pq` L2 guard, `num_centroids` 1..=256, exact `v_dist` re-rank. Convert documented **won’t do**. Cosine ADC still absent (L2 LUT still L2-only). **Do not close** this row. | **027** residual |

## From Track 021 (HNSW create baseline)

| ID | Severity | Item | Notes | Owner |
|---|---|---|---|---|
| D-021-01 | — | Graph/heaps remainder of `::hnsw create` (82.5% after **023**) | **Closed.** **030** builds the graph in memory with dense ids: 346.8 s to 2.8 s on a real Ledgerful store. | **030** |
| D-021-02 | low | `COZO_HNSW_CREATE_STATS` is process-global | Tests use a Drop guard plus `with_exclusive`. Default off in production. Isolation is test-only. | 021 residual |

## From Track 023 (HNSW prefetch)

| ID | Severity | Item | Notes | Owner |
|---|---|---|---|---|
| D-023-01 | low | Create-wide VectorCache has no RAM cap | Default create path retains all vectors (14k×768 peak WS ~119 MiB). Spec allowed documenting RSS on the spike; hard cap / SwapVec-aware bound for large/WASM tables is follow-up. | future (WASM / large N) |

## Hygiene (not a track)

None open. D-HYG-01 (uncommitted post-Codex remediations) closed when those changes landed on `main`.

## From Track 030 (Ledgerful speed and accuracy)

| ID | Severity | Item | Notes | Owner |
|---|---|---|---|---|
| D-030-01 | low | Row-at-a-time changes can leave a vector without a way in | 3 of 12,548 after 50 replaced rows. The exact search finds them anyway; the link search (large or filtered indexes) does not. `::hnsw create` links all of them. | future |
| D-030-02 | low | A whole-relation read that needs all columns costs two lookups per row on SQLite | Mostly hidden by track 031 (several connections, key-only reads from the index). A `WITHOUT ROWID` table would avoid the second lookup but changes the on-disk format, which is not worth the risk to existing files. | — |
| D-030-03 | low | `x in [...]` and constants on later columns still read the whole relation | Only `=` with a string on the first column is moved forward. Since track 031 the read runs on several connections (all links to one target: 1,039 ms to 49 ms). `*rel{col: $x}` with an `::index` on `col` is faster still. | future |
| D-031-01 | — | Row-by-row joins run on one connection | **Closed** by **032**: the lookups run on several connections (496 ms to 82 ms on the Ledgerful store). | **032** |
| D-031-02 | — | A filter on the first key column can miss rows with unusual numbers | **Closed** in 0.9.1. The bounds of a filter now contain every number that the filter treats as equal (`with_equal_numbers` in `data/expr.rs`). | — |
| D-031-03 | low | Order filters on lists that contain vectors, JSON or validities | `a >= [vec([1])]` on a key column: those types have a different place in the order of the keys than in the order of values, so rows can be missed. Found by reading the code, not seen in use. | future |
| D-032-01 | low | Rows that a join gives several times are only removed at the end | The risk query makes 341,000 rows out of which 23,000 are different, and collecting them takes most of its 387 ms. The file is not locked meanwhile. | future |

## From the Ledgerful handoff (2026-12-23)

| ID | Severity | Item | Notes | Owner |
|---|---|---|---|---|
| D-CI-01 | low | RocksDB does not compile on Ubuntu 26.04 | Its headers use `uint64_t` without `<cstdint>`, in both `cozorocks/rocksdb` and `librocksdb-sys` 0.16. CI is pinned to `ubuntu-24.04`. Needs newer RocksDB versions. The SQLite backend is unaffected. | future |
| D-CI-02 | — | `clippy -D warnings` fails on Rust 1.99+ | **Closed.** `cozo-core` has its own `bail!` without the trailing semicolon that newer compilers warn about. miette 5 stays the public error type. CI uses Rust 1.100.1. | — |
| D-DEP-01 | — | `cargo audit` findings in this repository's own `Cargo.lock` | **Closed.** 25 vulnerabilities to 0. The flagged packages were updated and the unused `eventsource-client` (rustls 0.21, h2 0.3) was removed from `cozo-bin`. `.github/workflows/audit.yml` checks weekly. | — |
| D-DEP-03 | low | Unmaintained packages without a drop-in successor | `chrono` (RUSTSEC-2026-0543; also reaches downstream), `chrono-tz` and `chrono-tz-build` (only with the `timezone` feature), `rustls-pemfile` 2.2 (TiKV only). No known vulnerability. | future |
| D-DEP-04 | — | Dependabot alerts in `cozo-lib-nodejs/yarn.lock` | **Closed.** The Node.js binding was removed: nothing uses it, this fork never published it, and its installer downloaded upstream 0.7.6 binaries. The last commit with it is `c762e717`. | — |
| D-DEP-02 | — | `memmap2` 0.5.10 (RUSTSEC-2026-0186) reaches downstream | **Closed.** Vendored `graph_builder` requires 0.9.11 or later. | — |
