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
| D-021-01 | low | Graph/heaps remainder is 54.6% of create at ef100 14k×768 SQLite Windows | After **023**, ensure_key is 0.58%; graph/heaps is **82.5%** of the shorter create (~623 s, similar absolute). Neighbor walk, heaps, key encode, shrink. No 022–028 spike owns it. | future (not 022–028) |
| D-021-02 | low | `COZO_HNSW_CREATE_STATS` is process-global | Tests use a Drop guard plus `with_exclusive`. Default off in production. Isolation is test-only. | 021 residual |

## From Track 023 (HNSW prefetch)

| ID | Severity | Item | Notes | Owner |
|---|---|---|---|---|
| D-023-01 | low | Create-wide VectorCache has no RAM cap | Default create path retains all vectors (14k×768 peak WS ~119 MiB). Spec allowed documenting RSS on the spike; hard cap / SwapVec-aware bound for large/WASM tables is follow-up. | future (WASM / large N) |

## Hygiene (not a track)

None open. D-HYG-01 (uncommitted post-Codex remediations) closed when those changes landed on `main`.

## From the Ledgerful handoff (2026-12-23)

| ID | Severity | Item | Notes | Owner |
|---|---|---|---|---|
| D-CI-01 | low | RocksDB does not compile on Ubuntu 26.04 | Its headers use `uint64_t` without `<cstdint>`, in both `cozorocks/rocksdb` and `librocksdb-sys` 0.16. CI is pinned to `ubuntu-24.04`. Needs newer RocksDB versions. The SQLite backend is unaffected. | future |
| D-CI-02 | — | `clippy -D warnings` fails on Rust 1.99+ | **Closed.** `cozo-core` has its own `bail!` without the trailing semicolon that newer compilers warn about. miette 5 stays the public error type. CI uses Rust 1.100.1. | — |
| D-DEP-01 | — | `cargo audit` findings in this repository's own `Cargo.lock` | **Closed.** 25 vulnerabilities to 0. The flagged packages were updated and the unused `eventsource-client` (rustls 0.21, h2 0.3) was removed from `cozo-bin`. `.github/workflows/audit.yml` checks weekly. | — |
| D-DEP-03 | low | Unmaintained packages without a drop-in successor | `chrono` (RUSTSEC-2026-0543; also reaches downstream), `chrono-tz` and `chrono-tz-build` (only with the `timezone` feature), `rustls-pemfile` 2.2 (TiKV only). No known vulnerability. | future |
| D-DEP-04 | low | Dependabot alerts in `cozo-lib-nodejs/yarn.lock` | `tar` (one critical), `brace-expansion`, `minimatch`, `semver`, all through the install-time tool `@mapbox/node-pre-gyp`. The latest release (2.0.3) wants `tar` 7, and the alerts need 8. This fork does not publish the Node package, whose install step still downloads upstream 0.7.6 binaries. Ledgerful does not use it. Replace the installer before publishing it. | future |
| D-DEP-02 | — | `memmap2` 0.5.10 (RUSTSEC-2026-0186) reaches downstream | **Closed.** Vendored `graph_builder` requires 0.9.11 or later. | — |
