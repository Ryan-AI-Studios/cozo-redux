/*
 * Copyright 2026, The Cozo Project Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! In-memory build for `::hnsw create`.
//!
//! The row-at-a-time path in [`super::hnsw`] reads every neighbour list back from the store.
//! Here the graph lives in memory with dense ids and is written once, in key order, as the same
//! rows. Vectors are inserted in batches: a batch searches the frozen graph in parallel and is
//! then linked in, so the result does not depend on the number of threads.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use miette::{ensure, Result};
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::SeedableRng;
#[cfg(feature = "rayon")]
use rayon::prelude::*;

use crate::data::expr::{eval_bytecode_pred, Bytecode};
use crate::data::memcmp::MemCmpEncoder;
use crate::data::relation::{ColType, VecElementType};
use crate::data::value::Vector;
use crate::parse::sys::HnswDistance;
use crate::runtime::hnsw::HnswIndexManifest;
use crate::runtime::hnsw_create_stats;
use crate::runtime::relation::RelationHandle;
use crate::runtime::transact::SessionTx;
use crate::utils::simd;
use crate::DataValue;

/// Upper bound on the vectors that are inserted without seeing each other through the graph.
/// Members of a batch are compared with each other directly.
const MAX_BATCH: usize = 256;
/// Nodes whose rows are encoded together before they are written.
const WRITE_CHUNK: usize = 1024;
/// Any fixed value: the same vectors always give the same index.
const SEED: u64 = 0x636f_7a6f;
/// Members of a batch find each other only by direct comparison, which costs a little quality. A
/// wider search than was asked for makes up for that, and is cheap here.
const EF_FACTOR: usize = 2;

macro_rules! par_map {
    ($slice:expr, $f:expr) => {{
        #[cfg(feature = "rayon")]
        {
            $slice.par_iter().map($f).collect::<Vec<_>>()
        }
        #[cfg(not(feature = "rayon"))]
        {
            $slice.iter().map($f).collect::<Vec<_>>()
        }
    }};
}

/// A node and its distance to whatever is being looked at.
#[derive(Clone, Copy, Debug)]
struct Link {
    dist: f64,
    id: u32,
}

impl PartialEq for Link {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Link {}
impl PartialOrd for Link {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Link {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist
            .total_cmp(&other.dist)
            .then_with(|| self.id.cmp(&other.id))
    }
}

struct Vectors {
    dim: usize,
    data: Vec<f32>,
    /// Squared norms, for the cosine distance only.
    norms: Vec<f64>,
    distance: HnswDistance,
}

impl Vectors {
    fn get(&self, id: u32) -> &[f32] {
        let start = id as usize * self.dim;
        &self.data[start..start + self.dim]
    }
    fn dist(&self, a: u32, b: u32) -> f64 {
        let (x, y) = (self.get(a), self.get(b));
        let dist = match self.distance {
            HnswDistance::L2 => simd::l2_squared(x, y) as f64,
            HnswDistance::InnerProduct => 1. - simd::dot(x, y) as f64,
            HnswDistance::Cosine => {
                let norms = self.norms[a as usize] * self.norms[b as usize];
                1. - simd::dot(x, y) as f64 / norms.sqrt()
            }
        };
        // The cosine distance to a zero vector is not a number. It must count as far away.
        if dist.is_nan() {
            f64::INFINITY
        } else {
            dist
        }
    }
}

struct Graph {
    vectors: Vectors,
    /// `links[id][level]`, level 0 being the one with all nodes.
    links: Vec<Vec<Vec<Link>>>,
    entry: u32,
    m_max: usize,
    m_max0: usize,
    ef: usize,
    keep_pruned: bool,
}

/// Marks visited nodes without clearing between searches.
#[derive(Default)]
struct Visited {
    marks: Vec<u32>,
    round: u32,
}

impl Visited {
    fn start(&mut self, n: usize) {
        if self.marks.len() < n || self.round == u32::MAX {
            self.marks = vec![0; n];
            self.round = 0;
        }
        self.round += 1;
    }
    fn insert(&mut self, id: u32) -> bool {
        let mark = &mut self.marks[id as usize];
        let is_new = *mark != self.round;
        *mark = self.round;
        is_new
    }
}

thread_local! {
    static VISITED: std::cell::RefCell<Visited> = std::cell::RefCell::default();
}

impl Graph {
    fn max_links(&self, level: usize) -> usize {
        if level == 0 {
            self.m_max0
        } else {
            self.m_max
        }
    }

    fn top_level(&self) -> usize {
        self.links[self.entry as usize].len() - 1
    }

    /// The `ef` nodes nearest to `q` that are found from `from`, nearest first.
    fn search_level(&self, q: u32, ef: usize, level: usize, from: &[Link]) -> Vec<Link> {
        VISITED.with(|visited| {
            let visited = &mut *visited.borrow_mut();
            visited.start(self.links.len());
            let mut found: BinaryHeap<Link> = BinaryHeap::new();
            let mut candidates = BinaryHeap::new();
            for link in from {
                visited.insert(link.id);
                found.push(*link);
                candidates.push(std::cmp::Reverse(*link));
            }
            while found.len() > ef {
                found.pop();
            }
            while let Some(std::cmp::Reverse(candidate)) = candidates.pop() {
                if found.peek().is_some_and(|f| candidate.dist > f.dist) {
                    break;
                }
                for next in &self.links[candidate.id as usize][level] {
                    if next.id == q || !visited.insert(next.id) {
                        continue;
                    }
                    let link = Link {
                        dist: self.vectors.dist(q, next.id),
                        id: next.id,
                    };
                    if found.len() < ef || found.peek().is_some_and(|f| link.dist < f.dist) {
                        candidates.push(std::cmp::Reverse(link));
                        found.push(link);
                        if found.len() > ef {
                            found.pop();
                        }
                    }
                }
            }
            found.into_sorted_vec()
        })
    }

    /// Same rule as `hnsw_select_neighbours_heuristic`. `candidates` must be sorted.
    fn select(&self, candidates: &[Link], max: usize) -> Vec<Link> {
        let mut selected: Vec<Link> = vec![];
        let mut pruned = vec![];
        for candidate in candidates {
            if selected.len() == max {
                break;
            }
            let diverse = selected
                .iter()
                .all(|s| self.vectors.dist(s.id, candidate.id) >= candidate.dist);
            if diverse {
                selected.push(*candidate);
            } else if self.keep_pruned {
                pruned.push(*candidate);
            }
        }
        let missing = max - selected.len();
        selected.extend(pruned.into_iter().take(missing));
        selected
    }

    /// The links of a new node, for each of its levels.
    fn connect(&self, id: u32, batch: &[u32], is_first: bool) -> Vec<Vec<Link>> {
        let own_levels = self.links[id as usize].len();
        let mates: Vec<Link> = batch
            .iter()
            .filter(|m| **m != id)
            .map(|m| Link {
                dist: self.vectors.dist(id, *m),
                id: *m,
            })
            .collect();
        let mut near = vec![];
        let top = self.top_level();
        if !is_first {
            near.push(Link {
                dist: self.vectors.dist(id, self.entry),
                id: self.entry,
            });
            for level in (own_levels..=top).rev() {
                near = self.search_level(id, 1, level, &near);
            }
        }
        let mut ret = vec![vec![]; own_levels];
        for level in (0..own_levels).rev() {
            if !is_first && level <= top {
                near = self.search_level(id, self.ef, level, &near);
            }
            let on_level = |l: &&Link| self.links[l.id as usize].len() > level;
            let mut candidates: Vec<Link> = if !is_first && level <= top {
                near.clone()
            } else {
                vec![]
            };
            candidates.extend(mates.iter().filter(on_level));
            candidates.sort_unstable();
            candidates.truncate(self.ef.max(1));
            ret[level] = self.select(&candidates, self.max_links(level));
        }
        ret
    }

    /// `order` holds every id once.
    fn build(&mut self, order: &[u32]) {
        let Some(first) = order.first() else {
            return;
        };
        self.entry = *first;
        let mut done = 0;
        while done < order.len() {
            // Never more new nodes than there are old ones to find.
            let size = done.clamp(1, MAX_BATCH).min(order.len() - done);
            let batch = &order[done..done + size];
            let graph = &*self;
            let connected = par_map!(batch, |id| graph.connect(*id, batch, done == 0));

            // Links are made in both directions, then lists that became too long are pruned.
            let mut back: Vec<(usize, u32, Link)> = vec![];
            for (id, levels) in batch.iter().zip(connected) {
                for (level, links) in levels.into_iter().enumerate() {
                    for link in &links {
                        back.push((
                            level,
                            link.id,
                            Link {
                                dist: link.dist,
                                id: *id,
                            },
                        ));
                    }
                    self.links[*id as usize][level] = links;
                }
            }
            back.sort_unstable();
            let groups: Vec<&[(usize, u32, Link)]> =
                back.chunk_by(|a, b| (a.0, a.1) == (b.0, b.1)).collect();
            let graph = &*self;
            let merged = par_map!(groups, |group| {
                let (level, id, _) = group[0];
                let mut links = graph.links[id as usize][level].clone();
                for (_, _, link) in group.iter() {
                    if !links.iter().any(|l| l.id == link.id) {
                        links.push(*link);
                    }
                }
                links.sort_unstable();
                if links.len() > graph.max_links(level) {
                    links = graph.select(&links, graph.max_links(level));
                }
                (level, id, links)
            });
            for (level, id, links) in merged {
                self.links[id as usize][level] = links;
            }
            for id in batch {
                if self.links[*id as usize].len() > self.top_level() + 1 {
                    self.entry = *id;
                }
            }
            done += size;
        }
        self.link_unreachable();
    }

    /// Pruning can leave a node without any way in, and then no search finds it. Link each such
    /// node from the nearest node that a search does find.
    fn link_unreachable(&mut self) {
        fn mark(links: &[Vec<Vec<Link>>], from: u32, reached: &mut [bool]) {
            let mut stack = vec![from];
            while let Some(id) = stack.pop() {
                if !std::mem::replace(&mut reached[id as usize], true) {
                    stack.extend(links[id as usize][0].iter().map(|l| l.id));
                }
            }
        }
        let mut reached = vec![false; self.links.len()];
        mark(&self.links, self.entry, &mut reached);
        for id in 0..self.links.len() as u32 {
            if reached[id as usize] {
                continue;
            }
            let entry = Link {
                dist: self.vectors.dist(id, self.entry),
                id: self.entry,
            };
            if let Some(nearest) = self.search_level(id, self.ef, 0, &[entry]).first() {
                self.links[nearest.id as usize][0].push(Link {
                    dist: nearest.dist,
                    id,
                });
            }
            mark(&self.links, id, &mut reached);
        }
    }

    /// For every link that was pruned on one side only, the row that the other side still needs:
    /// removing a vector finds the links to it through its own rows.
    fn one_way(&self) -> Vec<Vec<Vec<Link>>> {
        let mut ret: Vec<Vec<Vec<Link>>> = self
            .links
            .iter()
            .map(|levels| vec![vec![]; levels.len()])
            .collect();
        for (id, levels) in self.links.iter().enumerate() {
            for (level, links) in levels.iter().enumerate() {
                for link in links {
                    let other = link.id as usize;
                    if !self.links[other][level].iter().any(|l| l.id == id as u32) {
                        ret[other][level].push(Link {
                            dist: link.dist,
                            id: id as u32,
                        });
                    }
                }
            }
        }
        ret
    }
}

/// What a node needs besides its vector to write its rows.
struct Node {
    /// Encoded key columns, field and sub-index. Occurs twice in the key of an index row.
    key: Vec<u8>,
    hash: Vec<u8>,
}

impl SessionTx<'_> {
    /// Fill the new, empty index `idx_table`. Returns `false` without writing anything if the
    /// index has options that only the row-at-a-time path supports.
    pub(crate) fn hnsw_bulk_create(
        &mut self,
        manifest: &HnswIndexManifest,
        orig_table: &RelationHandle,
        idx_table: &RelationHandle,
        filter: Option<&Vec<Bytecode>>,
        stack: &mut Vec<DataValue>,
    ) -> Result<bool> {
        let &[field] = manifest.vec_fields.as_slice() else {
            return Ok(false);
        };
        let columns = &orig_table.metadata;
        let is_single_vector = columns
            .keys
            .iter()
            .chain(&columns.non_keys)
            .nth(field)
            .is_some_and(|c| matches!(c.typing.coltype, ColType::Vec { .. }));
        if !is_single_vector
            || manifest.dtype != VecElementType::F32
            || manifest.extend_candidates
            || manifest.pq.is_some()
        {
            return Ok(false);
        }

        let scan_start = hnsw_create_stats::is_active().then(web_time::Instant::now);
        let key_len = columns.keys.len();
        let mut nodes = vec![];
        let mut vectors = Vectors {
            dim: manifest.vec_dim,
            data: vec![],
            norms: vec![],
            distance: manifest.distance,
        };
        for tuple in orig_table.scan_all(self) {
            let tuple = tuple?;
            if let Some(code) = filter {
                if !eval_bytecode_pred(code, &tuple, stack, Default::default())? {
                    continue;
                }
            }
            let Some(DataValue::Vec(vector)) = tuple.get(field) else {
                continue;
            };
            let Vector::F32(array) = vector.as_ref() else {
                bail!("Expected an F32 vector to index, got {:?}", vector);
            };
            ensure!(
                array.len() == manifest.vec_dim,
                "Expected a vector of dimension {} to index, got {}",
                manifest.vec_dim,
                array.len()
            );
            let start = vectors.data.len();
            vectors.data.extend(array.iter());
            if manifest.distance == HnswDistance::Cosine {
                let v = &vectors.data[start..];
                vectors.norms.push(simd::dot(v, v) as f64);
            }
            let mut key = vec![];
            for column in &tuple[..key_len] {
                key.encode_datavalue(column);
            }
            key.encode_datavalue(&DataValue::from(field as i64));
            key.encode_datavalue(&DataValue::from(-1i64));
            nodes.push(Node {
                key,
                hash: vector.get_hash().as_ref().to_vec(),
            });
        }
        if let Some(start) = scan_start {
            hnsw_create_stats::record_scan(start.elapsed());
        }
        if nodes.is_empty() {
            return Ok(true);
        }
        ensure!(
            nodes.len() < u32::MAX as usize,
            "Too many vectors for one HNSW index"
        );

        let mut rng = StdRng::seed_from_u64(SEED);
        let links = nodes
            .iter()
            .map(|_| vec![vec![]; manifest.random_level(&mut rng) + 1])
            .collect();
        // Rows next to each other are often alike, and a graph grown from one corner is worse.
        let mut order: Vec<u32> = (0..nodes.len() as u32).collect();
        order.shuffle(&mut rng);
        let mut graph = Graph {
            vectors,
            links,
            entry: 0,
            m_max: manifest.m_max,
            m_max0: manifest.m_max0,
            ef: manifest.ef_construction.saturating_mul(EF_FACTOR),
            keep_pruned: manifest.keep_pruned_connections,
        };
        hnsw_create_stats::time_dist_batch(|| {
            graph.build(&order);
            Ok(())
        })?;
        self.hnsw_bulk_write(&graph, &nodes, idx_table, key_len)?;
        Ok(true)
    }

    fn hnsw_bulk_write(
        &mut self,
        graph: &Graph,
        nodes: &[Node],
        idx_table: &RelationHandle,
        key_len: usize,
    ) -> Result<()> {
        let prefix = |level: usize| -> Result<Vec<u8>> {
            let mut ret = idx_table.id.raw_encode().to_vec();
            ret.encode_datavalue(&DataValue::from(-(level as i64)));
            Ok(ret)
        };
        let row_key = |prefix: &[u8], from: usize, to: usize| {
            [prefix, &nodes[from].key, &nodes[to].key].concat()
        };
        let one_way = graph.one_way();
        let top = graph.top_level();
        let mut entry_key = None;
        // The scan returned the nodes in key order, so all of this is in key order too, and the
        // store only has to append.
        for level in (0..=top).rev() {
            let prefix = prefix(level)?;
            let ids: Vec<usize> = (0..nodes.len())
                .filter(|id| graph.links[*id].len() > level)
                .collect();
            if entry_key.is_none() {
                entry_key = ids.first().map(|id| row_key(&prefix, *id, *id));
            }
            for chunk in ids.chunks(WRITE_CHUNK) {
                let encoded = par_map!(chunk, |id| {
                    let id = *id;
                    let links = &graph.links[id][level];
                    let mut rows = vec![(
                        id,
                        [
                            DataValue::from(links.len() as f64),
                            DataValue::Bytes(nodes[id].hash.clone()),
                            DataValue::from(false),
                        ],
                    )];
                    for (links, is_ignored) in [(links, false), (&one_way[id][level], true)] {
                        rows.extend(links.iter().map(|l| {
                            (
                                l.id as usize,
                                [
                                    DataValue::from(l.dist),
                                    DataValue::Null,
                                    DataValue::from(is_ignored),
                                ],
                            )
                        }));
                    }
                    rows.sort_unstable_by_key(|(to, _)| *to);
                    rows.into_iter()
                        .map(|(to, val)| {
                            let val =
                                idx_table.encode_val_only_for_store(&val, Default::default())?;
                            Ok((row_key(&prefix, id, to), val))
                        })
                        .collect::<Result<Vec<_>>>()
                });
                for rows in encoded {
                    for (key, val) in rows? {
                        self.hnsw_store_put(&key, &val)?;
                    }
                }
            }
        }

        // The canary, which makes concurrent changes of the entry point conflict.
        let mut canary_key = vec![DataValue::from(1)];
        canary_key.resize(1 + 2 * (key_len + 2), DataValue::Null);
        let canary_value = [
            DataValue::from(-(top as i64)),
            DataValue::Bytes(entry_key.unwrap_or_default()),
            DataValue::from(false),
        ];
        let key = idx_table.encode_key_for_store(&canary_key, Default::default())?;
        let val = idx_table.encode_val_only_for_store(&canary_value, Default::default())?;
        self.hnsw_store_put(&key, &val)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::Rng;

    /// Clusters with exact duplicates, like embeddings of code.
    pub(crate) fn clustered(n: usize, dim: usize) -> Vec<f32> {
        let mut rng = StdRng::seed_from_u64(7);
        let mut point = |around: Option<&[f32]>, spread: f32| -> Vec<f32> {
            (0..dim)
                .map(|i| around.map_or(0., |a| a[i]) + rng.gen_range(-spread..spread))
                .collect()
        };
        let centers: Vec<Vec<f32>> = (0..n.div_ceil(40)).map(|_| point(None, 1.)).collect();
        let mut data: Vec<f32> = vec![];
        for i in 0..n {
            if i % 10 == 9 {
                data.extend_from_within((i - 5) * dim..(i - 4) * dim);
            } else {
                data.extend(point(Some(&centers[i % centers.len()]), 0.3));
            }
        }
        data
    }

    fn build(n: usize, dim: usize, distance: HnswDistance) -> Graph {
        let data = clustered(n, dim);
        let norms = data.chunks(dim).map(|v| simd::dot(v, v) as f64).collect();
        let mut rng = StdRng::seed_from_u64(1);
        let mut graph = Graph {
            vectors: Vectors {
                dim,
                data,
                norms,
                distance,
            },
            links: (0..n)
                .map(|_| vec![vec![]; (-rng.gen_range(0.001f64..1.).ln() / 2.) as usize + 1])
                .collect(),
            entry: 0,
            m_max: 8,
            m_max0: 16,
            ef: 40,
            keep_pruned: false,
        };
        graph.build(&(0..n as u32).collect::<Vec<_>>());
        graph
    }

    #[test]
    fn search_in_built_graph_finds_the_nearest() {
        for distance in [
            HnswDistance::L2,
            HnswDistance::Cosine,
            HnswDistance::InnerProduct,
        ] {
            let graph = build(1000, 16, distance);
            let mut missed = 0;
            for q in (0..1000).step_by(20) {
                let mut exact: Vec<f64> = (0..1000)
                    .filter(|id| *id != q)
                    .map(|id| graph.vectors.dist(q, id))
                    .collect();
                exact.sort_by(f64::total_cmp);
                let entry = Link {
                    dist: graph.vectors.dist(q, graph.entry),
                    id: graph.entry,
                };
                let found = graph.search_level(q, 100, 0, &[entry]);
                missed += found[..10].iter().filter(|l| l.dist > exact[9]).count();
            }
            assert!(missed <= 15, "{distance:?}: missed {missed} of 500");
        }
    }

    #[test]
    fn every_node_can_be_reached_and_no_list_is_too_long() {
        let graph = build(1000, 4, HnswDistance::L2);
        let mut reached = vec![false; 1000];
        let mut stack = vec![graph.entry];
        while let Some(id) = stack.pop() {
            if !std::mem::replace(&mut reached[id as usize], true) {
                stack.extend(graph.links[id as usize][0].iter().map(|l| l.id));
            }
        }
        assert!(reached.iter().all(|r| *r));
        for levels in &graph.links {
            // One more than the limit only where a node had no other way in.
            assert!(levels[0].len() <= 20);
            assert!(levels[1..].iter().all(|l| l.len() <= 8));
        }
    }

    #[test]
    fn same_input_gives_the_same_graph() {
        let ids = |g: Graph| -> Vec<Vec<Vec<u32>>> {
            let ids = |l: &Vec<Link>| l.iter().map(|l| l.id).collect();
            g.links
                .iter()
                .map(|levels| levels.iter().map(ids).collect())
                .collect()
        };
        let build = || ids(build(600, 8, HnswDistance::L2));
        assert_eq!(build(), build());
    }

    use crate::data::tuple::Tuple;
    use crate::{Db, MemStorage, ScriptMutability};
    use std::collections::{BTreeMap, BTreeSet};

    const DIM: usize = 8;

    fn vector_text(v: &[f32]) -> String {
        format!("vec({v:?})")
    }

    fn put(db: &Db<MemStorage>, rows: impl Iterator<Item = (usize, Vec<f32>)>) {
        let rows: Vec<String> = rows
            .map(|(k, v)| format!("['k{k:04}', {}]", vector_text(&v)))
            .collect();
        run(
            db,
            &format!("?[k, v] <- [{}] :put t {{k => v}}", rows.join(",")),
        );
    }

    fn run(db: &Db<MemStorage>, script: &str) -> Vec<Tuple> {
        db.run_script(script, BTreeMap::new(), ScriptMutability::Mutable)
            .unwrap()
            .rows
    }

    /// The degree in each self row is the number of live links, and every link has its
    /// counterpart.
    fn check_rows(db: &Db<MemStorage>) -> usize {
        let rows = run(
            db,
            "?[layer, fr_k, to_k, dist, ignore_link] := \
             *t:i{layer, fr_k, to_k, dist, ignore_link}, layer < 1",
        );
        let mut degrees = BTreeMap::new();
        let mut live: BTreeMap<_, usize> = BTreeMap::new();
        let mut links = BTreeSet::new();
        for row in &rows {
            let node = (row[0].clone(), row[1].clone());
            if row[1] == row[2] {
                degrees.insert(node, row[3].get_float().unwrap() as usize);
            } else {
                links.insert((row[0].clone(), row[1].clone(), row[2].clone()));
                if row[4] == DataValue::from(false) {
                    *live.entry(node).or_default() += 1;
                }
            }
        }
        for (node, degree) in &degrees {
            assert_eq!(live.get(node).copied().unwrap_or(0), *degree, "{node:?}");
        }
        for (layer, from, to) in &links {
            assert!(links.contains(&(layer.clone(), to.clone(), from.clone())));
            assert!(degrees.contains_key(&(layer.clone(), to.clone())));
        }
        degrees
            .keys()
            .filter(|(layer, _)| *layer == DataValue::from(0))
            .count()
    }

    fn indexed_db(n: usize, options: &str) -> (Db<MemStorage>, Vec<Vec<f32>>) {
        let db = crate::new_cozo_mem().unwrap();
        run(&db, &format!(":create t {{k: String => v: <F32; {DIM}>?}}"));
        let data: Vec<Vec<f32>> = clustered(n, DIM).chunks(DIM).map(<[f32]>::to_vec).collect();
        put(&db, data.iter().cloned().enumerate());
        run(
            &db,
            &format!(
                "::hnsw create t:i {{fields: [v], dim: {DIM}, m: 8, ef_construction: 40{options}}}"
            ),
        );
        (db, data)
    }

    #[test]
    fn rows_stay_consistent_through_changes_and_removals() {
        for options in [
            "",
            ", distance: Cosine",
            ", distance: IP",
            ", keep_pruned_connections: true",
            ", extend_candidates: true",
        ] {
            let (db, data) = indexed_db(300, options);
            assert_eq!(check_rows(&db), 300, "{options}");
            // Changed, new and removed rows go through the row-at-a-time path.
            put(
                &db,
                (0..40).map(|k| (k * 7, data[(k * 11 + 3) % 300].clone())),
            );
            assert_eq!(check_rows(&db), 300, "{options}");
            put(&db, (300..320).map(|k| (k, data[k - 200].clone())));
            assert_eq!(check_rows(&db), 320, "{options}");
            run(&db, "?[k] := *t{k}, k < 'k0100' :rm t {k}");
            assert_eq!(check_rows(&db), 220, "{options}");
            run(&db, "?[k] := *t{k} :rm t {k}");
            assert_eq!(check_rows(&db), 0, "{options}");
            put(&db, (0..5).map(|k| (k, data[k].clone())));
            assert_eq!(check_rows(&db), 5, "{options}");
        }
    }

    #[test]
    fn empty_and_tiny_relations_can_be_indexed() {
        for n in [0, 1, 2, 3] {
            let (db, data) = indexed_db(n, "");
            assert_eq!(check_rows(&db), n);
            put(&db, (n..n + 3).map(|k| (k, vec![k as f32; DIM])));
            assert_eq!(check_rows(&db), n + 3);
            drop(data);
        }
    }

    #[test]
    fn index_filter_and_missing_vectors_are_left_out() {
        let (db, _) = indexed_db(50, ", filter: k < 'k0020'");
        assert_eq!(check_rows(&db), 20);
        let (db, _) = indexed_db(20, "");
        run(&db, "::hnsw drop t:i");
        run(&db, "?[k, v] <- [['z', null]] :put t {k => v}");
        run(
            &db,
            &format!("::hnsw create t:i {{fields: [v], dim: {DIM}, m: 8, ef_construction: 40}}"),
        );
        assert_eq!(check_rows(&db), 20);
    }

    /// The nearest rows, by search in the index and by comparing with every row.
    fn search_and_scan(db: &Db<MemStorage>, q: &[f32], ef: usize, extra: &str) -> [Vec<f64>; 2] {
        let q = vector_text(q);
        let distances = |script: &str| -> Vec<f64> {
            run(db, script)
                .iter()
                .map(|r| r[0].get_float().unwrap())
                .collect()
        };
        [
            distances(&format!(
                "?[d, k] := ~t:i{{k | query: {q}, k: 10, ef: {ef}, bind_distance: d{extra}}} :order d"
            )),
            distances(&format!(
                "?[d, k] := *t{{k, v}}, d = l2_dist(v, {q}) :order d :limit 10"
            )),
        ]
    }

    fn missed([found, exact]: [Vec<f64>; 2]) -> usize {
        assert_eq!(found.len(), exact.len());
        let bound = exact[exact.len() - 1] * 1.00001;
        found.iter().filter(|d| **d > bound).count()
    }

    #[test]
    fn search_of_a_small_index_is_exact() {
        let (db, data) = indexed_db(400, "");
        for q in data.iter().step_by(9) {
            let q: Vec<f32> = q.iter().map(|x| x + 0.05).collect();
            assert_eq!(missed(search_and_scan(&db, &q, 10, "")), 0);
        }
    }

    #[test]
    fn search_through_the_links_finds_nearly_all() {
        // An index with a filter is always searched through its links.
        let (db, data) = indexed_db(1000, ", filter: k >= 'k'");
        let mut total = 0;
        for q in data.iter().step_by(20) {
            let q: Vec<f32> = q.iter().map(|x| x + 0.05).collect();
            total += missed(search_and_scan(&db, &q, 40, ""));
        }
        assert!(total <= 25, "missed {total} of 500");
    }

    #[test]
    fn zero_vectors_do_not_harm_a_cosine_index() {
        let (db, data) = indexed_db(600, "");
        run(&db, "::hnsw drop t:i");
        put(&db, (0..600).step_by(50).map(|k| (k, vec![0.; DIM])));
        run(
            &db,
            &format!(
                "::hnsw create t:i {{fields: [v], dim: {DIM}, m: 8, ef_construction: 40, \
                 distance: Cosine, filter: k >= 'k'}}"
            ),
        );
        assert_eq!(check_rows(&db), 600);
        let mut total = 0;
        for q in data.iter().skip(1).step_by(12) {
            let q = vector_text(q);
            let distances = |script: &str| -> Vec<f64> {
                run(&db, script)
                    .iter()
                    .map(|r| r[0].get_float().unwrap())
                    .collect()
            };
            total += missed([
                distances(&format!(
                    "?[d, k] := ~t:i{{k | query: {q}, k: 10, ef: 40, bind_distance: d}} :order d"
                )),
                distances(&format!(
                    "?[d, k] := *t{{k, v}}, d = cos_dist(v, {q}), is_finite(d) :order d :limit 10"
                )),
            ]);
        }
        assert!(total <= 25, "missed {total} of 500");
    }

    #[test]
    fn extreme_options_are_harmless() {
        let (db, data) = indexed_db(30, "");
        let q = vector_text(&data[0]);
        let all = format!("?[k] := ~t:i{{k | query: {q}, k: {}, ef: 50}}", i64::MAX);
        assert_eq!(run(&db, &all).len(), 30);
        // With `m: 1` the formula for the levels gives infinity.
        run(&db, "::hnsw drop t:i");
        run(
            &db,
            &format!("::hnsw create t:i {{fields: [v], dim: {DIM}, m: 1, ef_construction: 5}}"),
        );
        put(&db, std::iter::once((30, data[3].clone())));
        assert_eq!(check_rows(&db), 31);
    }

    #[test]
    fn exact_search_honours_radius_and_filter() {
        let (db, data) = indexed_db(200, "");
        let q = vector_text(&data[5]);
        let search = |extra: &str| {
            let rows = run(
                &db,
                &format!("?[k, d] := ~t:i{{k | query: {q}, k: 7, ef: 20, bind_distance: d{extra}}} :order d"),
            );
            rows.into_iter()
                .map(|r| {
                    (
                        r[0].get_str().unwrap().to_string(),
                        r[1].get_float().unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(search("").len(), 7);
        assert!(search(", radius: 0.2").iter().all(|(_, d)| *d <= 0.2));
        let filtered = search(", filter: k >= 'k0100'");
        assert_eq!(filtered.len(), 7);
        assert!(filtered.iter().all(|(k, _)| k.as_str() >= "k0100"));
    }
}
