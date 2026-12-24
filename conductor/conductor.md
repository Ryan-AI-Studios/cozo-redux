# Conductor: CozoDB-redux

Master registry for development tracks. **This file is the live track list.** Do not treat `docs/status.md` (May 2026, still lists Track 012 as in progress) as current.

Consumer of this fork: **Ledgerful** (`C:\dev\ledgerful`) git-deps CozoDB-redux and rebuilds HNSW with `::hnsw drop` + `::hnsw create` on large batches (~14k F32 × dim 768, `m: 16`, `ef_construction: 100`, L2, SQLite).

## Active Tracks

HNSW / create-speed **spikes**. **021 keep/kill is the authority** for 022–028. **023** KEEP (create-wide cache; 14k create 19.9→12.6 min). **025** measured skip-drop: **KILL** (B2 recall@10 vs A = 0.54; 16.0 min > A 11.9 min). **026** measured knobs: **KILL** a faster Ledgerful preset (stay `m:16`, `ef_construction:100`). **027** **KILL** construction-PQ (dist 14.55% of create; `train_pq` 20 s post-hoc). **029** KEEP chunked parent-tuple k-NN (SQLite sequential). Spikes **021–029** complete. **030** builds the index in memory (create 346.8 s→2.8 s on a real store) and searches small indexes exactly. **031** reads long SQLite ranges on several connections, counts without reading rows and decodes only the needed columns. **032** does the same for row-by-row joins and gives up the shared lock after the last read. Next free ID: **033**. Do not implement 022 / 024 / 028.

| Track ID | Status | Objective | Folder |
| :--- | :--- | :--- | :--- |
| **021** | Completed | Baseline: split `::hnsw create` wall clock. ef100: graph/heaps 54.6%, ensure_key 34.2%, dist 10.3%, put 0.94%, ~20 min | [track021-hnsw-create-baseline](track021-hnsw-create-baseline/) |
| **022** | Killed (021) | SIMD / wide CPU L2. Dist **10.3%** < 25%; ensure_key+put ≫ dist | [track022-simd-cpu-l2](track022-simd-cpu-l2/) |
| **023** | Completed | Prefetch / cache-fill. **KEEP** — 14k create 19.9→12.6 min; `store_get_count=0` | [track023-hnsw-prefetch](track023-hnsw-prefetch/) |
| **024** | Killed (021) | Bulk create / put batching. Put **0.94%** ≪ 30% (count is high; wall is not) | [track024-hnsw-bulk-create](track024-hnsw-bulk-create/) |
| **025** | Completed | Incremental index / `::hnsw optimize`. **KILL** skip-drop — B2 recall 0.54, 16.0 min > A 11.9 min | [track025-hnsw-incremental-optimize](track025-hnsw-incremental-optimize/) |
| **026** | Completed | Fast-build presets. **KILL** faster Ledgerful knobs; stay `m:16`, `ef_construction:100` | [track026-hnsw-fast-build-presets](track026-hnsw-fast-build-presets/) |
| **027** | Completed | PQ on construction (`::hnsw train_pq`). **KILL** construction-PQ; L2 guard + centroid bound + re-rank | [track027-pq-on-construction](track027-pq-on-construction/) |
| **028** | Killed (021) | GPU distance oracle. Dist does not dominate; mean batch ~20.8, not ≫ m | [track028-gpu-distance-oracle](track028-gpu-distance-oracle/) |
| **029** | Completed | Track 009 Phase 3: parallel KNN across parent tuples (`SessionTx::hnsw_knn`; **D-009-01**) | [track029-parallel-knn-parent-tuples](track029-parallel-knn-parent-tuples/) |
| **030** | Completed | Speed and accuracy of what Ledgerful runs: in-memory create, exact search, Louvain totals, leading-key binding, index bookkeeping fixes | [track030-ledgerful-speed-accuracy](track030-ledgerful-speed-accuracy/) |
| **031** | Completed | Whole-relation reads on SQLite: parallel scans, count without reading, needed columns only, shared search bound, sorted-list intermediate results | [track031-parallel-scans](track031-parallel-scans/) |
| **032** | Completed | Row-by-row joins on SQLite: lookups on several connections, shared lock given up after the last read | [track032-parallel-joins](track032-parallel-joins/) |

Engine files: `cozo-core/src/runtime/hnsw.rs` and `hnsw_bulk.rs`. Create path: `create_hnsw_index` → `hnsw_bulk_create`, or per-tuple `hnsw_put` for indexes it does not cover.

## Follow-ups (do not reopen as missing)

| Item | Notes |
| :--- | :--- |
| Post-Codex remediations | Landed on `main` (`128012d4`): fjall feature/API rename, pyo3, vendor graph. Working tree is clean. Not a new track. |
| Ledgerful handoff (2026-12-23) | Not a track. Vendored crates are path deps (`scripts/check-downstream.sh` + CI job `downstream`); SQLite 5 s busy wait + `begin immediate`; relation ids re-read when creating a relation; `:timeout` threads end with the query; `timezone` feature. |
| Track 012 PQ gaps | In-tree: `::hnsw train_pq`, encode, approx L2, exact re-rank, L2 `train_pq` guard, centroid `1..=256`. Construction-PQ **killed**. Convert won’t-do. D-012-01 remains open (cosine ADC). |

## Completed Tracks

| Track ID | Objective | Landed |
| :--- | :--- | :--- |
| **029** | Parallel parent-tuple k-NN; KEEP concurrent-read gate; SQLite sequential | `d624d1de` (#6) |
| **027** | PQ construction kill; L2 train_pq guard; centroid 1..=256; exact re-rank | `0e4f3e11` (#5) |
| **025** | Incremental HNSW vs rebuild; KILL skip-drop; B2 recall 0.54, 16.0 min > A 11.9 min | `0899e084` (#4) |
| **023** | Prefetch / cache-fill; KEEP create-wide VectorCache; 19.9→12.6 min | `056d189a` (#3) |
| **026** | Fast-build presets; KILL faster Ledgerful knobs; stay m:16 ef_construction:100 | `0447d02a` (#2) |
| **021** | HNSW create baseline (cost model); keep/kill for 022–028 | `2710891b` (#1) |
| **020** | tikv-client Remediation — 0.3→0.4 + vendor + tonic 0.11 | `ddf8138d` |
| **019** | sled → fjall Storage Migration — unmaintained sled backend replaced; public feature is `storage-fjall` (`128012d4`) | `39d56a2e` |
| **018** | graph/graph_builder fxhash Elimination — vendor + rustc-hash swap | `788a47c2` |
| **017** | Serialization Dep Modernization — swapvec + fast2s | `bd01e83d` |
| **016** | jieba Dict Decoupling — remove include-flate / proc-macro-error2 build dep | `39f35ba5` |
| **015** | Quick Security Wins — pyo3 CVE, wee_alloc removal, cbindgen/atty | `04e47c4a` |
| **014** | HNSW Engine Hardening — Two-phase removal + Miette error propagation | `ca806062` |
| **013** | Dependency Transitivity — swapvec path dependency for downstream lz4_flex fix | `6690fdac` |
| **012** | Storage Scale — Vector quantization (Product Quantization). Search/create still exact L2 unless `train_pq` is used. | `c191691e` |
| **011** | HNSW Precision — In-loop predicate filtering with ef expansion. Construction still passes `filter: None`. | `2919397a` |
| **010** | HNSW Durability — Graph repair on deletion (re-link neighbors) | `897dddb5` |
| **009** | Search Performance — Parallel FTS sort + HNSW **batched** `v_dist` (threshold 8). Sequential `ensure_key` still runs first. Phase 3 → **029**. | `a262357c` |
| **008** | Storage Layer — TempStore write-buffer, ByteRange alloc elimination, sled/fjall range bounds |  |
| **007** | Query Execution — parallel joins, filter, unification (nested rayon accepted) |  |
| **006** | Memory Efficiency — DataValue shrinking + SmallVec Tuple |  |
| **005** | Security Infrastructure (Semgrep, Gitleaks, Pre-commit) |  |
| **004** | Serialization Overhaul (`bincode` -> `postcard`) |  |
| **003** | Platform Modernization (`instant` -> `web-time`) |  |
| **002** | Unmaintained Hygiene (`lazy_static`, `adler`, `fxhash`) |  |
| **001** | Infrastructure & Security Patches (`lz4_flex`, `tokio`) — *partial: patch not transitive* |  |

---
*Updated: 2026-12-23*
