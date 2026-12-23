/*
 * Copyright 2022, The Cozo Project Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

use std::collections::BTreeMap;

use graph::prelude::{
    CsrLayout, DirectedCsrGraph, DirectedNeighborsWithValues, Graph, GraphBuilder,
};
use itertools::Itertools;
use log::debug;
use miette::Result;
use smartstring::{LazyCompact, SmartString};

use crate::data::expr::Expr;
use crate::data::symb::Symbol;
use crate::data::value::DataValue;
use crate::fixed_rule::{FixedRule, FixedRulePayload};
use crate::parse::SourceSpan;
use crate::runtime::db::Poison;
use crate::runtime::temp_store::RegularTempStore;

pub(crate) struct CommunityDetectionLouvain;

impl FixedRule for CommunityDetectionLouvain {
    fn run(
        &self,
        payload: FixedRulePayload<'_, '_>,
        out: &mut RegularTempStore,
        poison: Poison,
    ) -> Result<()> {
        let edges = payload.get_input(0)?;
        let undirected = payload.bool_option("undirected", Some(false))?;
        let max_iter = payload.pos_integer_option("max_iter", Some(10))?;
        let delta = payload.unit_interval_option("delta", Some(0.0001))? as f32;
        let keep_depth = payload.non_neg_integer_option("keep_depth", None).ok();

        let (graph, indices, _inv_indices) = edges.as_directed_weighted_graph(undirected, false)?;
        let result = louvain(&graph, delta, max_iter, poison)?;
        for (idx, node) in indices.into_iter().enumerate() {
            let mut labels = vec![];
            let mut cur_idx = idx as u32;
            for hierarchy in &result {
                let nxt_idx = hierarchy[cur_idx as usize];
                labels.push(DataValue::from(nxt_idx as i64));
                cur_idx = nxt_idx;
            }
            labels.reverse();
            if let Some(l) = keep_depth {
                labels.truncate(l);
            }
            out.put(vec![DataValue::list(labels), node]);
        }

        Ok(())
    }

    fn arity(
        &self,
        _options: &BTreeMap<SmartString<LazyCompact>, Expr>,
        _rule_head: &[Symbol],
        _span: SourceSpan,
    ) -> Result<usize> {
        Ok(2)
    }
}

fn louvain(
    graph: &DirectedCsrGraph<u32, (), f32>,
    delta: f32,
    max_iter: usize,
    poison: Poison,
) -> Result<Vec<Vec<u32>>> {
    let mut current = graph;
    let mut collected = vec![];
    while current.node_count() > 2 {
        let (node2comm, new_graph) = louvain_step(current, delta, max_iter, poison.clone())?;
        debug!(
            "before size: {}, after size: {}",
            current.node_count(),
            new_graph.node_count()
        );
        if new_graph.node_count() == current.node_count() {
            break;
        }
        collected.push((node2comm, new_graph));
        current = &collected.last().unwrap().1;
    }
    Ok(collected.into_iter().map(|(a, _)| a).collect_vec())
}

/// For every node, the nodes it has a link to or from (without itself) and the weight of the
/// first such link in either direction, added up.
fn link_weights(graph: &DirectedCsrGraph<u32, (), f32>) -> Vec<Vec<(u32, f32)>> {
    let mut ret: Vec<Vec<(u32, f32)>> = vec![vec![]; graph.node_count() as usize];
    for from in 0..graph.node_count() {
        // The neighbours are sorted, so parallel links are next to each other.
        let mut last = None;
        for link in graph.out_neighbors_with_values(from) {
            if last.replace(link.target) != Some(link.target) && link.target != from {
                ret[from as usize].push((link.target, link.value));
                ret[link.target as usize].push((from, link.value));
            }
        }
    }
    ret
}

/// Nodes grouped into communities, with the total weights of each group.
struct Communities {
    of_node: Vec<u32>,
    // Wide enough to add and remove members any number of times without drifting.
    out_totals: Vec<f64>,
    in_totals: Vec<f64>,
}

impl Communities {
    fn move_node(&mut self, node: u32, to: u32, out_weight: f32, in_weight: f32) {
        let from = std::mem::replace(&mut self.of_node[node as usize], to);
        self.out_totals[from as usize] -= out_weight as f64;
        self.in_totals[from as usize] -= in_weight as f64;
        self.out_totals[to as usize] += out_weight as f64;
        self.in_totals[to as usize] += in_weight as f64;
    }
}

fn louvain_step(
    graph: &DirectedCsrGraph<u32, (), f32>,
    delta: f32,
    max_iter: usize,
    poison: Poison,
) -> Result<(Vec<u32>, DirectedCsrGraph<u32, (), f32>)> {
    let n_nodes = graph.node_count();
    let mut total_weight = 0f32;
    let mut out_weights = vec![0f32; n_nodes as usize];
    let mut in_weights = vec![0f32; n_nodes as usize];

    for from in 0..n_nodes {
        for target in graph.out_neighbors_with_values(from) {
            let to = target.target;
            let weight = target.value;

            total_weight += weight;
            out_weights[from as usize] += weight;
            in_weights[to as usize] += weight;
        }
    }

    let links = link_weights(graph);
    let mut communities = Communities {
        of_node: (0..n_nodes).collect(),
        out_totals: out_weights.iter().map(|w| *w as f64).collect(),
        in_totals: in_weights.iter().map(|w| *w as f64).collect(),
    };
    // Weight of the links between the current node and each community, valid where the second
    // number is the current round.
    let mut to_community = vec![(0f32, 0u64); n_nodes as usize];
    let mut considered = vec![0u64; n_nodes as usize];
    let mut round = 0u64;

    let mut last_modurality = f64::NEG_INFINITY;

    for _ in 0..max_iter {
        let modularity = {
            let mut inside = 0f64;
            let mut expected = 0f64;
            for from in 0..n_nodes {
                let community = communities.of_node[from as usize];
                for target in graph.out_neighbors_with_values(from) {
                    if communities.of_node[target.target as usize] == community {
                        inside += target.value as f64;
                    }
                }
                expected +=
                    in_weights[from as usize] as f64 * communities.out_totals[community as usize];
            }
            let total_weight = total_weight as f64;
            let modularity = (inside - expected / total_weight) / total_weight;
            debug!("modurality {}", modularity);
            modularity
        };
        if modularity <= last_modurality + delta as f64 {
            break;
        } else {
            last_modurality = modularity;
        }

        let mut moved = false;
        for node in 0..n_nodes {
            round += 1;
            for (other, weight) in &links[node as usize] {
                let entry = &mut to_community[communities.of_node[*other as usize] as usize];
                if entry.1 != round {
                    *entry = (0., round);
                }
                entry.0 += weight;
            }
            let own_out = out_weights[node as usize];
            let own_in = in_weights[node as usize];
            let current = communities.of_node[node as usize];
            // What `node` adds to the modularity as a member of `community`.
            let gain = |community: u32| -> f32 {
                let mut out_total = communities.out_totals[community as usize];
                let mut in_total = communities.in_totals[community as usize];
                if community == current {
                    out_total -= own_out as f64;
                    in_total -= own_in as f64;
                }
                let (weight, seen_in) = to_community[community as usize];
                let weight = if seen_in == round { weight } else { 0. };
                weight - (out_total as f32 * own_in + in_total as f32 * own_out) / total_weight
            };

            let original_gain = gain(current);
            let mut candidate_community = current;
            let mut best_improvement = 0.;
            considered[current as usize] = round;
            for target in graph.out_neighbors_with_values(node) {
                let community = communities.of_node[target.target as usize];
                if std::mem::replace(&mut considered[community as usize], round) == round {
                    continue;
                }
                let improvement = gain(community) - original_gain;
                if improvement > best_improvement {
                    best_improvement = improvement;
                    candidate_community = community;
                }
            }
            if best_improvement > 0. {
                moved = true;
                communities.move_node(node, candidate_community, own_out, own_in);
            }
            poison.check()?;
        }
        if !moved {
            break;
        }
    }
    let mut node2comm = communities.of_node;
    let mut new_comm_indices: BTreeMap<u32, u32> = Default::default();
    let mut new_comm_count: u32 = 0;

    for temp_comm_idx in node2comm.iter_mut() {
        if let Some(new_comm_idx) = new_comm_indices.get(temp_comm_idx) {
            *temp_comm_idx = *new_comm_idx;
        } else {
            new_comm_indices.insert(*temp_comm_idx, new_comm_count);
            *temp_comm_idx = new_comm_count;
            new_comm_count += 1;
        }
    }

    let mut new_graph_list: Vec<BTreeMap<u32, f32>> =
        vec![BTreeMap::new(); new_comm_count as usize];
    for (node, comm) in node2comm.iter().enumerate() {
        let target = &mut new_graph_list[*comm as usize];
        for t in graph.out_neighbors_with_values(node as u32) {
            let to_node = t.target;
            let weight = t.value;
            let to_comm = node2comm[to_node as usize];
            *target.entry(to_comm).or_default() += weight;
        }
    }

    let new_graph: DirectedCsrGraph<u32, (), f32> = GraphBuilder::new()
        .csr_layout(CsrLayout::Sorted)
        .edges_with_values(
            new_graph_list
                .into_iter()
                .enumerate()
                .flat_map(move |(fr, nds)| {
                    nds.into_iter()
                        .map(move |(to, weight)| (fr as u32, to, weight))
                }),
        )
        .build();

    Ok((node2comm, new_graph))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    use super::*;

    #[test]
    fn sample() {
        let graph: Vec<Vec<u32>> = vec![
            vec![2, 3, 5],           // 0
            vec![2, 4, 7],           // 1
            vec![0, 1, 4, 5, 6],     // 2
            vec![0, 7],              // 3
            vec![1, 2, 10],          // 4
            vec![0, 2, 7, 11],       // 5
            vec![2, 7, 11],          // 6
            vec![1, 3, 5, 6],        // 7
            vec![9, 10, 11, 12, 15], // 8
            vec![8, 12, 14],         // 9
            vec![4, 8, 12, 13, 14],  // 10
            vec![5, 6, 8, 13],       // 11
            vec![9, 10],             // 12
            vec![10, 11],            // 13
            vec![8, 9, 10],          // 14
            vec![8],                 // 15
        ];
        let graph = GraphBuilder::new()
            .csr_layout(CsrLayout::Sorted)
            .edges_with_values(
                graph
                    .into_iter()
                    .enumerate()
                    .flat_map(|(fr, tos)| tos.into_iter().map(move |to| (fr as u32, to, 1.))),
            )
            .build();
        louvain(&graph, 0., 100, Poison::default()).unwrap();
    }

    /// The direct way to do a step: every total is added up again each time.
    fn calculate_delta(
        node: u32,
        target_community: u32,
        graph: &DirectedCsrGraph<u32, (), f32>,
        comm2nodes: &[BTreeSet<u32>],
        out_weights: &[f32],
        in_weights: &[f32],
        total_weight: f32,
    ) -> f32 {
        let mut sigma_out_total = 0.;
        let mut sigma_in_total = 0.;
        let mut d2comm = 0.;
        let target_community_members = &comm2nodes[target_community as usize];
        for member in target_community_members.iter() {
            if *member == node {
                continue;
            }
            sigma_out_total += out_weights[*member as usize];
            sigma_in_total += in_weights[*member as usize];
            for target in graph.out_neighbors_with_values(node) {
                if target.target == *member {
                    d2comm += target.value;
                    break;
                }
            }
            for target in graph.out_neighbors_with_values(*member) {
                if target.target == node {
                    d2comm += target.value;
                    break;
                }
            }
        }
        d2comm
            - (sigma_out_total * in_weights[node as usize]
                + sigma_in_total * out_weights[node as usize])
                / total_weight
    }

    fn reference_step(
        graph: &DirectedCsrGraph<u32, (), f32>,
        delta: f32,
        max_iter: usize,
        poison: Poison,
    ) -> Result<(Vec<u32>, DirectedCsrGraph<u32, (), f32>)> {
        let n_nodes = graph.node_count();
        let mut total_weight = 0.;
        let mut out_weights = vec![0.; n_nodes as usize];
        let mut in_weights = vec![0.; n_nodes as usize];

        for from in 0..n_nodes {
            for target in graph.out_neighbors_with_values(from) {
                let to = target.target;
                let weight = target.value;

                total_weight += weight;
                out_weights[from as usize] += weight;
                in_weights[to as usize] += weight;
            }
        }

        let mut node2comm = (0..n_nodes).collect_vec();
        let mut comm2nodes = (0..n_nodes).map(|i| BTreeSet::from([i])).collect_vec();

        let mut last_modurality = f32::NEG_INFINITY;

        for _ in 0..max_iter {
            let modularity = {
                let mut modularity = 0.;
                for from in 0..n_nodes {
                    for to in &comm2nodes[node2comm[from as usize] as usize] {
                        for target in graph.out_neighbors_with_values(from) {
                            if target.target == *to {
                                modularity += target.value;
                            }
                        }
                        modularity -=
                            in_weights[from as usize] * out_weights[*to as usize] / total_weight;
                    }
                }
                modularity /= total_weight;
                debug!("modurality {}", modularity);
                modularity
            };
            if modularity <= last_modurality + delta {
                break;
            } else {
                last_modurality = modularity;
            }

            let mut moved = false;
            for node in 0..n_nodes {
                let community_for_node = node2comm[node as usize];

                let original_delta_q = calculate_delta(
                    node,
                    community_for_node,
                    graph,
                    &comm2nodes,
                    &out_weights,
                    &in_weights,
                    total_weight,
                );
                let mut candidate_community = community_for_node;
                let mut best_improvement = 0.;

                let mut considered_communities = BTreeSet::from([community_for_node]);
                for target in graph.out_neighbors_with_values(node) {
                    let to_node = target.target;

                    let target_community = node2comm[to_node as usize];
                    if target_community == community_for_node
                        || considered_communities.contains(&target_community)
                    {
                        continue;
                    }
                    considered_communities.insert(target_community);

                    let delta_q = calculate_delta(
                        node,
                        target_community,
                        graph,
                        &comm2nodes,
                        &out_weights,
                        &in_weights,
                        total_weight,
                    );
                    if delta_q - original_delta_q > best_improvement {
                        best_improvement = delta_q - original_delta_q;
                        candidate_community = target_community;
                    }
                }
                if best_improvement > 0. {
                    moved = true;
                    node2comm[node as usize] = candidate_community;
                    comm2nodes[community_for_node as usize].remove(&node);
                    comm2nodes[candidate_community as usize].insert(node);
                }
                poison.check()?;
            }
            if !moved {
                break;
            }
        }
        let mut new_comm_indices: BTreeMap<u32, u32> = Default::default();
        let mut new_comm_count: u32 = 0;

        for temp_comm_idx in node2comm.iter_mut() {
            if let Some(new_comm_idx) = new_comm_indices.get(temp_comm_idx) {
                *temp_comm_idx = *new_comm_idx;
            } else {
                new_comm_indices.insert(*temp_comm_idx, new_comm_count);
                *temp_comm_idx = new_comm_count;
                new_comm_count += 1;
            }
        }

        let mut new_graph_list: Vec<BTreeMap<u32, f32>> =
            vec![BTreeMap::new(); new_comm_count as usize];
        for (node, comm) in node2comm.iter().enumerate() {
            let target = &mut new_graph_list[*comm as usize];
            for t in graph.out_neighbors_with_values(node as u32) {
                let to_node = t.target;
                let weight = t.value;
                let to_comm = node2comm[to_node as usize];
                *target.entry(to_comm).or_default() += weight;
            }
        }

        let new_graph: DirectedCsrGraph<u32, (), f32> =
            GraphBuilder::new()
                .csr_layout(CsrLayout::Sorted)
                .edges_with_values(new_graph_list.into_iter().enumerate().flat_map(
                    move |(fr, nds)| {
                        nds.into_iter()
                            .map(move |(to, weight)| (fr as u32, to, weight))
                    },
                ))
                .build();

        Ok((node2comm, new_graph))
    }

    #[test]
    fn step_gives_the_same_communities_as_adding_everything_up() {
        let mut rng = StdRng::seed_from_u64(3);
        for (nodes, links) in [(5u32, 8), (60, 150), (300, 900), (300, 4000)] {
            let mut edges = vec![];
            for _ in 0..links {
                let from = rng.gen_range(0..nodes);
                // Mostly within a group of ten, at times to itself, at times twice.
                let to = if rng.gen_bool(0.8) {
                    (from / 10 * 10 + rng.gen_range(0..10)).min(nodes - 1)
                } else {
                    rng.gen_range(0..nodes)
                };
                edges.push((from, to, 1f32));
                edges.push((to, from, 1f32));
            }
            let graph: DirectedCsrGraph<u32, (), f32> = GraphBuilder::new()
                .csr_layout(CsrLayout::Sorted)
                .edges_with_values(edges)
                .build();
            let (expected, _) = reference_step(&graph, 0.0001, 10, Poison::default()).unwrap();
            let (actual, _) = louvain_step(&graph, 0.0001, 10, Poison::default()).unwrap();
            assert_eq!(actual, expected, "{nodes} nodes, {links} links");
        }
    }

    fn modularity(graph: &DirectedCsrGraph<u32, (), f32>, communities: &[u32]) -> f64 {
        let n = communities.len();
        let (mut out, mut into, mut inside, mut total) = (vec![0.; n], vec![0.; n], 0., 0.);
        for from in 0..graph.node_count() {
            for link in graph.out_neighbors_with_values(from) {
                let (a, b) = (
                    communities[from as usize],
                    communities[link.target as usize],
                );
                let weight = link.value as f64;
                out[a as usize] += weight;
                into[b as usize] += weight;
                total += weight;
                if a == b {
                    inside += weight;
                }
            }
        }
        let expected: f64 = out.iter().zip(&into).map(|(a, b)| a * b).sum();
        (inside - expected / total) / total
    }

    #[test]
    fn step_with_uneven_weights_is_as_good_as_adding_everything_up() {
        let mut rng = StdRng::seed_from_u64(4);
        for _ in 0..5 {
            let edges: Vec<(u32, u32, f32)> = (0..3000)
                .map(|_| {
                    let from = rng.gen_range(0..400);
                    let to = if rng.gen_bool(0.8) {
                        from / 20 * 20 + rng.gen_range(0..20)
                    } else {
                        rng.gen_range(0..400)
                    };
                    (from, to, rng.gen_range(0.01..3.))
                })
                .collect();
            let graph: DirectedCsrGraph<u32, (), f32> = GraphBuilder::new()
                .csr_layout(CsrLayout::Sorted)
                .edges_with_values(edges)
                .build();
            let (expected, _) = reference_step(&graph, 0.0001, 10, Poison::default()).unwrap();
            let (actual, _) = louvain_step(&graph, 0.0001, 10, Poison::default()).unwrap();
            let (expected, actual) = (modularity(&graph, &expected), modularity(&graph, &actual));
            assert!((expected - actual).abs() < 0.005, "{expected} {actual}");
        }
    }
}
