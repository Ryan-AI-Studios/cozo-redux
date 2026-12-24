/*
 * Copyright 2022, The Cozo Project Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

use std::cmp::Ordering;
use std::collections::btree_map::Entry;
use std::collections::BTreeMap;
use std::collections::Bound::Included;
use std::mem;
use std::ops::Bound::Excluded;

use either::{Left, Right};
use itertools::Itertools;
use miette::Result;
#[cfg(feature = "rayon")]
use rayon::prelude::*;

use crate::data::aggr::Aggregation;
use crate::data::tuple::Tuple;
use crate::data::value::DataValue;

/// A store holding temp data during evaluation of queries.
/// The public interface is used in custom implementations of algorithms/utilities.
///
/// Writes accumulate in `pending` (O(1) Vec push). At `wrap()` time, `pending` is
/// sorted and moved into `inner` so range scans see consistent sorted order. After `wrap()`, `pending` is always empty.
#[derive(Default, Debug)]
pub struct RegularTempStore {
    inner: SortedRows,
    pending: Vec<(Tuple, bool)>,
}

/// Rows in ascending order, each with its `skip` flag.
#[derive(Debug)]
pub(crate) enum SortedRows {
    /// Most stores are written once, and then a list is the fastest to build and to read.
    List(Vec<(Tuple, bool)>),
    /// Allows more rows to be added.
    Tree(BTreeMap<Tuple, bool>),
}

impl Default for SortedRows {
    fn default() -> Self {
        SortedRows::List(vec![])
    }
}

impl SortedRows {
    /// Of equal rows, the first one stays, with the last flag, as with inserts into a map.
    fn from_unsorted(mut rows: Vec<(Tuple, bool)>) -> Self {
        if !is_strictly_ascending(&rows) {
            // Must be stable.
            #[cfg(feature = "rayon")]
            rows.par_sort_by(|(a, _), (b, _)| a.cmp(b));
            #[cfg(not(feature = "rayon"))]
            rows.sort_by(|(a, _), (b, _)| a.cmp(b));
            rows.dedup_by(|later, first| {
                let is_same = later.0.cmp(&first.0).is_eq();
                if is_same {
                    first.1 = later.1;
                }
                is_same
            });
        }
        SortedRows::List(rows)
    }

    fn is_empty(&self) -> bool {
        match self {
            SortedRows::List(rows) => rows.is_empty(),
            SortedRows::Tree(rows) => rows.is_empty(),
        }
    }

    #[cfg(feature = "rayon")]
    fn len(&self) -> usize {
        match self {
            SortedRows::List(rows) => rows.len(),
            SortedRows::Tree(rows) => rows.len(),
        }
    }

    pub(crate) fn get(&self, key: &[DataValue]) -> Option<&Tuple> {
        match self {
            SortedRows::List(rows) => {
                let at = rows.binary_search_by(|(row, _)| row.as_slice().cmp(key));
                at.ok().map(|at| &rows[at].0)
            }
            SortedRows::Tree(rows) => rows.get_key_value(key).map(|(row, _)| row),
        }
    }

    fn range(
        &self,
        lower: &Tuple,
        upper: &Tuple,
        upper_inclusive: bool,
    ) -> impl Iterator<Item = (&Tuple, &bool)> {
        match self {
            SortedRows::List(rows) => {
                let start = rows.partition_point(|(row, _)| row < lower);
                let rows = &rows[start..];
                let end = rows
                    .partition_point(|(row, _)| row < upper || (upper_inclusive && row == upper));
                Left(rows[..end].iter().map(|(row, skip)| (row, skip)))
            }
            SortedRows::Tree(rows) => {
                let upper = if upper_inclusive {
                    Included(upper)
                } else {
                    Excluded(upper)
                };
                Right(rows.range::<Tuple, _>((Included(lower), upper)))
            }
        }
    }

    fn tree(&mut self) -> &mut BTreeMap<Tuple, bool> {
        if let SortedRows::List(rows) = self {
            *self = SortedRows::Tree(std::mem::take(rows).into_iter().collect());
        }
        match self {
            SortedRows::Tree(rows) => rows,
            SortedRows::List(_) => unreachable!(),
        }
    }

    fn into_rows(self) -> impl Iterator<Item = (Tuple, bool)> {
        match self {
            SortedRows::List(rows) => Left(rows.into_iter()),
            SortedRows::Tree(rows) => Right(rows.into_iter()),
        }
    }
}

fn is_strictly_ascending(rows: &[(Tuple, bool)]) -> bool {
    let is_ascending = |pair: &[(Tuple, bool)]| pair[0].0.cmp(&pair[1].0).is_lt();
    #[cfg(feature = "rayon")]
    if rows.len() > 4096 {
        return rows.par_windows(2).all(is_ascending);
    }
    rows.windows(2).all(is_ascending)
}

const EMPTY_TUPLE: Tuple = Tuple::new_const();
const EMPTY_TUPLE_REF: &Tuple = &EMPTY_TUPLE;

impl RegularTempStore {
    pub(crate) fn wrap(mut self) -> TempStore {
        self.commit_pending();
        TempStore::Normal(self)
    }

    /// Sorts and drains `pending` into `inner`. Called at the write→read boundary.
    fn commit_pending(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        // Later puts of an equal tuple overwrite earlier ones, so that put_with_skip() after put()
        // has an effect.
        let pending = std::mem::take(&mut self.pending);
        if self.inner.is_empty() {
            self.inner = SortedRows::from_unsorted(pending);
        } else {
            self.inner.tree().extend(pending);
        }
    }

    /// Tests if a key already exists in the store.
    pub fn exists(&self, key: &[DataValue]) -> bool {
        if self.inner.get(key).is_some() {
            return true;
        }
        // During the write phase (before commit_pending), check the buffer.
        // pending is bounded by the LIMIT value on limit-checking paths, so
        // this linear scan is over a small slice in practice.
        self.pending.iter().any(|(t, _)| t.as_slice() == key)
    }

    fn range_iter(
        &self,
        lower: &Tuple,
        upper: &Tuple,
        upper_inclusive: bool,
    ) -> impl Iterator<Item = TupleInIter<'_>> {
        debug_assert!(
            self.pending.is_empty(),
            "range_iter called with uncommitted pending writes"
        );
        self.inner
            .range(lower, upper, upper_inclusive)
            .map(|(t, skip)| TupleInIter(t, EMPTY_TUPLE_REF, *skip))
    }
    /// Add a tuple to the store
    pub fn put<T: Into<Tuple>>(&mut self, tuple: T) {
        self.pending.push((tuple.into(), false));
    }
    pub(crate) fn put_with_skip<T: Into<Tuple>>(&mut self, tuple: T) {
        self.pending.push((tuple.into(), true));
    }
    // returns true if prev is guaranteed to be the same as self after this function call,
    // false if we are not sure.
    pub(crate) fn merge_in(&mut self, prev: &mut Self, mut new: Self) -> bool {
        debug_assert!(
            self.pending.is_empty(),
            "merge_in: self.pending must be empty (commit_pending not called)"
        );
        debug_assert!(
            prev.pending.is_empty(),
            "merge_in: prev.pending must be empty"
        );
        debug_assert!(
            new.pending.is_empty(),
            "merge_in: new.pending must be empty (wrap not called)"
        );
        prev.inner = Default::default();
        if new.inner.is_empty() {
            return false;
        }
        if self.inner.is_empty() {
            mem::swap(&mut new, self);
            return true;
        }
        let total = self.inner.tree();
        let mut added = vec![];
        for (k, v) in new.inner.into_rows() {
            match total.entry(k) {
                Entry::Vacant(ent) => {
                    added.push((ent.key().clone(), v));
                    ent.insert(v);
                }
                Entry::Occupied(mut ent) => {
                    ent.insert(v);
                }
            }
        }
        prev.inner = SortedRows::List(added);
        false
    }
}

#[derive(Debug)]
pub(crate) struct MeetAggrStore {
    inner: BTreeMap<Tuple, Tuple>,
    aggregations: Vec<(Aggregation, Vec<DataValue>)>,
    grouping_len: usize,
}

impl MeetAggrStore {
    pub(crate) fn wrap(self) -> TempStore {
        TempStore::MeetAggr(self)
    }
    pub(crate) fn exists(&self, key: &[DataValue]) -> bool {
        let truncated = &key[0..self.grouping_len];
        self.inner.contains_key(truncated)
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }
    pub(crate) fn new(aggrs: Vec<Option<(Aggregation, Vec<DataValue>)>>) -> Result<Self> {
        let total_key_len = aggrs.len();
        let mut aggregations = aggrs.into_iter().flatten().collect_vec();
        for (aggr, args) in aggregations.iter_mut() {
            aggr.meet_init(args)?;
        }
        let grouping_len = total_key_len - aggregations.len();
        Ok(Self {
            inner: Default::default(),
            aggregations,
            grouping_len,
        })
    }
    // also need to check if value exists beforehand! use the idempotency!
    // need to think this through more carefully.
    pub(crate) fn meet_put<T: Into<Tuple>>(&mut self, tuple: T) -> Result<bool> {
        let tuple = tuple.into();
        let (key_part, val_part) = tuple.split_at(self.grouping_len);
        match self.inner.get_mut(key_part) {
            Some(prev_aggr) => {
                let mut changed = false;
                for (i, (aggr_op, _)) in self.aggregations.iter().enumerate() {
                    let op = aggr_op.meet_op.as_ref().unwrap();
                    changed |= op.update(&mut prev_aggr[i], &val_part[i])?;
                }
                Ok(changed)
            }
            None => {
                self.inner.insert(
                    key_part.iter().cloned().collect(),
                    val_part.iter().cloned().collect(),
                );
                Ok(true)
            }
        }
    }
    fn range_iter(
        &self,
        lower: &Tuple,
        upper: &Tuple,
        upper_inclusive: bool,
    ) -> impl Iterator<Item = TupleInIter<'_>> {
        let lower_key = if lower.len() > self.grouping_len {
            lower[0..self.grouping_len].iter().cloned().collect()
        } else {
            lower.clone()
        };
        let upper_key = if upper.len() > self.grouping_len {
            upper[0..self.grouping_len].iter().cloned().collect()
        } else {
            upper.clone()
        };
        let lower = lower.clone();
        let upper = upper.clone();
        self.inner
            .range(lower_key..=upper_key)
            .filter_map(move |(k, v)| {
                let ret = TupleInIter(k, v, false);
                if ret.partial_cmp(&lower as &[DataValue]) == Some(Ordering::Less) {
                    None
                } else {
                    match ret.partial_cmp(&upper as &[DataValue]).unwrap() {
                        Ordering::Less => Some(ret),
                        Ordering::Equal => {
                            if upper_inclusive {
                                Some(ret)
                            } else {
                                None
                            }
                        }
                        Ordering::Greater => None,
                    }
                }
            })
    }
    /// returns true if prev is guaranteed to be the same as self after this function call,
    /// false if we are not sure.
    pub(crate) fn merge_in(&mut self, prev: &mut Self, mut new: Self) -> Result<bool> {
        prev.inner.clear();
        if new.inner.is_empty() {
            return Ok(false);
        }
        if self.inner.is_empty() {
            mem::swap(self, &mut new);
            return Ok(true);
        }
        for (k, v) in new.inner {
            match self.inner.entry(k) {
                Entry::Vacant(ent) => {
                    prev.inner.insert(ent.key().clone(), v.clone());
                    ent.insert(v);
                }
                Entry::Occupied(mut ent) => {
                    let mut changed = false;
                    {
                        let target = ent.get_mut();
                        for (i, (aggr_op, _)) in self.aggregations.iter().enumerate() {
                            let op = aggr_op.meet_op.as_ref().unwrap();
                            changed |= op.update(&mut target[i], &v[i])?;
                        }
                    }
                    if changed {
                        prev.inner.insert(ent.key().clone(), ent.get().clone());
                    }
                }
            }
        }
        Ok(false)
    }
}

#[derive(Debug)]
pub(crate) enum TempStore {
    Normal(RegularTempStore),
    MeetAggr(MeetAggrStore),
}

impl TempStore {
    fn exists(&self, key: &[DataValue]) -> bool {
        match self {
            TempStore::Normal(n) => n.exists(key),
            TempStore::MeetAggr(m) => m.exists(key),
        }
    }
    fn range_iter(
        &self,
        lower: &Tuple,
        upper: &Tuple,
        upper_inclusive: bool,
    ) -> impl Iterator<Item = TupleInIter<'_>> {
        match self {
            TempStore::Normal(n) => Left(n.range_iter(lower, upper, upper_inclusive)),
            TempStore::MeetAggr(m) => Right(m.range_iter(lower, upper, upper_inclusive)),
        }
    }
    fn is_empty(&self) -> bool {
        match self {
            TempStore::Normal(n) => n.inner.is_empty() && n.pending.is_empty(),
            TempStore::MeetAggr(m) => m.inner.is_empty(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct EpochStore {
    total: TempStore,
    delta: TempStore,
    use_total_for_delta: bool,
    pub(crate) arity: usize,
}

impl EpochStore {
    pub(crate) fn exists(&self, key: &[DataValue]) -> bool {
        self.total.exists(key)
    }
    pub(crate) fn new_normal(arity: usize) -> Self {
        Self {
            total: TempStore::Normal(RegularTempStore::default()),
            delta: TempStore::Normal(RegularTempStore::default()),
            use_total_for_delta: true,
            arity,
        }
    }
    pub(crate) fn new_meet(aggrs: &[Option<(Aggregation, Vec<DataValue>)>]) -> Result<Self> {
        Ok(Self {
            total: TempStore::MeetAggr(MeetAggrStore::new(aggrs.to_vec())?),
            delta: TempStore::MeetAggr(MeetAggrStore::new(aggrs.to_vec())?),
            use_total_for_delta: true,
            arity: aggrs.len(),
        })
    }
    pub(crate) fn merge_in(&mut self, new: TempStore) -> Result<()> {
        match (&mut self.total, &mut self.delta, new) {
            (TempStore::Normal(total), TempStore::Normal(prev), TempStore::Normal(new)) => {
                self.use_total_for_delta = total.merge_in(prev, new);
            }
            (TempStore::MeetAggr(total), TempStore::MeetAggr(prev), TempStore::MeetAggr(new)) => {
                self.use_total_for_delta = total.merge_in(prev, new)?;
            }
            _ => unreachable!(),
        }
        Ok(())
    }
    /// Whether it takes noticeable time to free this.
    #[cfg(feature = "rayon")]
    pub(crate) fn has_many_rows(&self) -> bool {
        let rows = match &self.total {
            TempStore::Normal(total) => total.inner.len(),
            TempStore::MeetAggr(total) => total.inner.len(),
        };
        rows > 10_000
    }
    /// The rows of the store, or of its last step, unless they are kept in parts.
    pub(crate) fn whole_rows(&self, delta: bool) -> Option<&SortedRows> {
        let store = if delta && !self.use_total_for_delta {
            &self.delta
        } else {
            &self.total
        };
        match store {
            TempStore::Normal(rows) => Some(&rows.inner),
            TempStore::MeetAggr(_) => None,
        }
    }
    pub(crate) fn has_delta(&self) -> bool {
        if self.use_total_for_delta {
            !self.total.is_empty()
        } else {
            !self.delta.is_empty()
        }
    }
    pub(crate) fn range_iter(
        &self,
        lower: &[DataValue],
        upper: &[DataValue],
        upper_inclusive: bool,
    ) -> impl Iterator<Item = TupleInIter<'_>> {
        let lower: Tuple = lower.iter().cloned().collect();
        let upper: Tuple = upper.iter().cloned().collect();
        self.total.range_iter(&lower, &upper, upper_inclusive)
    }
    pub(crate) fn delta_range_iter(
        &self,
        lower: &[DataValue],
        upper: &[DataValue],
        upper_inclusive: bool,
    ) -> impl Iterator<Item = TupleInIter<'_>> {
        let lower: Tuple = lower.iter().cloned().collect();
        let upper: Tuple = upper.iter().cloned().collect();
        if self.use_total_for_delta {
            self.total.range_iter(&lower, &upper, upper_inclusive)
        } else {
            self.delta.range_iter(&lower, &upper, upper_inclusive)
        }
    }
    pub(crate) fn prefix_iter(
        &self,
        prefix: &[DataValue],
    ) -> impl Iterator<Item = TupleInIter<'_>> {
        let lower: Tuple = prefix.iter().cloned().collect();
        let mut upper = lower.clone();
        upper.push(DataValue::Bot);
        self.range_iter(&lower, &upper, true)
    }
    pub(crate) fn delta_prefix_iter(
        &self,
        prefix: &[DataValue],
    ) -> impl Iterator<Item = TupleInIter<'_>> {
        let lower: Tuple = prefix.iter().cloned().collect();
        let mut upper = lower.clone();
        upper.push(DataValue::Bot);
        self.delta_range_iter(&lower, &upper, true)
    }
    pub(crate) fn all_iter(&self) -> impl Iterator<Item = TupleInIter<'_>> {
        self.prefix_iter(EMPTY_TUPLE_REF)
    }
    pub(crate) fn delta_all_iter(&self) -> impl Iterator<Item = TupleInIter<'_>> {
        self.delta_prefix_iter(EMPTY_TUPLE_REF)
    }
    pub(crate) fn early_returned_iter(&self) -> impl Iterator<Item = TupleInIter<'_>> {
        self.all_iter().filter(|t| !t.should_skip())
    }
}

#[derive(Copy, Clone)]
pub(crate) struct TupleInIter<'a>(&'a Tuple, &'a Tuple, bool);

impl<'a> TupleInIter<'a> {
    pub(crate) fn get(self, idx: usize) -> &'a DataValue {
        self.0
            .get(idx)
            .unwrap_or_else(|| self.1.get(idx - self.0.len()).unwrap())
    }
    fn should_skip(&self) -> bool {
        self.2
    }
    pub(crate) fn into_tuple(self) -> Tuple {
        self.into_iter().cloned().collect()
    }
}

impl<'a> IntoIterator for TupleInIter<'a> {
    type Item = &'a DataValue;
    type IntoIter = TupleInIterIterator<'a>;

    fn into_iter(self) -> Self::IntoIter {
        TupleInIterIterator {
            inner: self,
            idx: 0,
        }
    }
}

pub(crate) struct TupleInIterIterator<'a> {
    inner: TupleInIter<'a>,
    idx: usize,
}

impl PartialEq for TupleInIter<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.into_iter().eq(*other)
    }
}

impl Eq for TupleInIter<'_> {}

impl Ord for TupleInIter<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.into_iter().cmp(*other)
    }
}

impl PartialOrd for TupleInIter<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq<[DataValue]> for TupleInIter<'_> {
    fn eq(&self, other: &'_ [DataValue]) -> bool {
        self.into_iter().eq(other.iter())
    }
}

impl PartialOrd<[DataValue]> for TupleInIter<'_> {
    fn partial_cmp(&self, other: &'_ [DataValue]) -> Option<Ordering> {
        self.into_iter().partial_cmp(other.iter())
    }
}

impl<'a> Iterator for TupleInIterIterator<'a> {
    type Item = &'a DataValue;

    fn next(&mut self) -> Option<Self::Item> {
        let ret = match self.inner.0.get(self.idx) {
            Some(d) => d,
            None => self.inner.1.get(self.idx - self.inner.0.len())?,
        };
        self.idx += 1;
        Some(ret)
    }
}
