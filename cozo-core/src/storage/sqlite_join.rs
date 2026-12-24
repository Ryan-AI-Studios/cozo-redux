/*
 * Copyright 2026, The CozoDB-redux Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Joins that look up rows of the Sqlite storage for one row after another, by several
//! connections at once.
//!
//! A join starts on the connection of its transaction. If it turns out to be long, the rest of the
//! rows on its left side are handed out in chunks to helper threads, each with a connection of
//! its own. The results come out in the same order as from a single connection.
//!
//! The rules for the locks are those of [`super::sqlite_scan`]: the transaction's connection holds
//! the shared lock from before the first helper starts until after the last one has stopped, and a
//! helper never waits for a lock.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use miette::{miette, IntoDiagnostic, Report, Result};
use sqlite::{State, Statement};

use crate::data::tuple::{Tuple, TupleIter};
use crate::storage::sqlite::{RangeStmt, SqliteStorage, SqliteTx, QUERIES};
use crate::storage::sqlite_scan::{
    helper_count, is_wal, with_helper_connection, MappedScan, Message, BATCH_ROWS,
};
use crate::storage::{ReadLock, RowLookup, RowLookupFactory, RowMapperFactory, StoreTx};

/// A join gets help after this much work, in rows read.
const SOLO_WORK: usize = 4096;
/// Finding the first row takes about as long as reading this many.
const LOOKUP_WORK: usize = 4;
/// If the rows on the left side match more rows than this on average, then the join goes on alone:
/// each scan gets its own help, which divides the work better.
const MAX_MATCHES: usize = 4096;
/// A helper takes as many rows of the left side at once as match about this many rows.
const CHUNK_WORK: usize = 2048;
const MAX_CHUNK_ROWS: usize = 64;
/// How many chunks per helper may be handed out before their results are consumed.
const CHUNKS_AHEAD: usize = 4;
/// How many batches of results a chunk may have waiting. A few rows can match very many.
const BATCHES_AHEAD: usize = 16;
/// Batches of large rows are shorter.
const BATCH_BYTES: usize = 1 << 18;

pub(super) struct LookupJoin<'l, 's> {
    // Dropped first: the helpers must stop while `lock` still holds the shared lock.
    helped: Option<HelpedJoin<'l>>,
    /// The rows for one row of the left side, read by this connection.
    rows: Option<MappedScan<'l, 's>>,
    /// Rows of the left side that no helper could take.
    unread: std::vec::IntoIter<Tuple>,
    left: Option<TupleIter<'l>>,
    /// Without it, Sqlite locks the file for each lookup. It is only worth it for more than one.
    lock: Option<Box<dyn ReadLock + 'l>>,
    left_rows: usize,
    may_get_help: bool,
    /// Rows that this connection and the helpers of its scans have read.
    rows_read: Arc<AtomicUsize>,
    lookup: Box<dyn RowLookup>,
    lookups: RowLookupFactory,
    query: usize,
    tx: &'l SqliteTx<'s>,
}

impl<'l, 's: 'l> LookupJoin<'l, 's> {
    pub(super) fn new(
        tx: &'l SqliteTx<'s>,
        left: TupleIter<'l>,
        query: usize,
        lookups: RowLookupFactory,
    ) -> Self {
        Self {
            helped: None,
            rows: None,
            unread: vec![].into_iter(),
            left: Some(left),
            lock: None,
            left_rows: 0,
            may_get_help: cfg!(feature = "rayon") && !tx.is_write(),
            rows_read: Default::default(),
            lookup: lookups(),
            lookups,
            query,
            tx,
        }
    }

    fn next_tuple(&mut self) -> Result<Option<Tuple>> {
        loop {
            if let Some(rows) = &mut self.rows {
                match rows.next().transpose()? {
                    None => self.rows = None,
                    Some(tuple) => return Ok(Some(tuple)),
                }
                continue;
            }
            if let Some(left) = self.unread.next() {
                self.look_up(left)?;
                continue;
            }
            if let Some(helped) = &mut self.helped {
                match helped.next_tuple(&mut self.left)? {
                    Next::Tuple(tuple) => return Ok(Some(tuple)),
                    Next::Unread(left) => self.unread = left.into_iter(),
                    Next::Done => {
                        self.helped = None;
                        self.lock = None;
                        return Ok(None);
                    }
                }
                continue;
            }
            if self.may_get_help && self.lock.is_some() {
                let read = self.rows_read.load(Ordering::Relaxed);
                let matches = read / self.left_rows;
                if read + self.left_rows * LOOKUP_WORK >= SOLO_WORK && matches <= MAX_MATCHES {
                    self.may_get_help = false;
                    let chunk_rows = (CHUNK_WORK / matches.max(1)).clamp(1, MAX_CHUNK_ROWS);
                    self.helped = HelpedJoin::start(self.tx, self.query, &self.lookups, chunk_rows);
                    continue;
                }
            }
            let Some(left) = &mut self.left else {
                return Ok(None);
            };
            match left.next().transpose()? {
                None => {
                    self.left = None;
                    self.lock = None;
                }
                Some(row) => {
                    self.left_rows += 1;
                    if self.left_rows == 2 {
                        self.lock = self.tx.read_lock();
                    }
                    self.look_up(row)?;
                }
            }
        }
    }

    fn look_up(&mut self, left: Tuple) -> Result<()> {
        let (lower, upper) = self.lookup.range(&left);
        let lookups = self.lookups.clone();
        let left = Arc::new(left);
        let total = self.rows_read.clone();
        let mappers: RowMapperFactory = Arc::new(move || {
            let (mut lookup, left) = (lookups(), left.clone());
            let mut read = RowsRead {
                rows: 0,
                total: total.clone(),
            };
            Box::new(move |key, val| {
                read.count();
                lookup.join(&left, key, val)
            })
        });
        self.rows = Some(MappedScan::new(
            self.tx, &lower, &upper, self.query, mappers,
        )?);
        Ok(())
    }
}

impl Iterator for LookupJoin<'_, '_> {
    type Item = Result<Tuple>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_tuple().transpose()
    }
}

/// Adds to the total at the end of a scan, as several threads may be reading.
struct RowsRead {
    rows: usize,
    total: Arc<AtomicUsize>,
}

impl RowsRead {
    // A closure that uses the field instead would capture a copy of just that.
    fn count(&mut self) {
        self.rows += 1;
    }
}

impl Drop for RowsRead {
    fn drop(&mut self) {
        self.total.fetch_add(self.rows, Ordering::Relaxed);
    }
}

enum Next {
    Tuple(Tuple),
    Unread(Vec<Tuple>),
    Done,
}

struct Chunk {
    left: Arc<Vec<Tuple>>,
    sender: SyncSender<Message>,
    is_taken: Arc<AtomicBool>,
}

/// A chunk whose results are still to come.
struct Sent {
    left: Arc<Vec<Tuple>>,
    receiver: Receiver<Message>,
    is_taken: Arc<AtomicBool>,
}

struct Queue {
    chunks: VecDeque<Chunk>,
    /// No more chunks will come.
    is_closed: bool,
    helpers: usize,
}

struct Shared {
    query: usize,
    lookups: RowLookupFactory,
    stop: AtomicBool,
    /// See [`with_helper_connection`].
    locking: Mutex<()>,
    queue: Mutex<Queue>,
    changed: Condvar,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait for a chunk. They are taken in order, so the one being consumed always has a helper.
    fn take(&self) -> Option<Chunk> {
        let mut queue = self.queue();
        loop {
            if let Some(chunk) = queue.chunks.pop_front() {
                chunk.is_taken.store(true, Ordering::Relaxed);
                return Some(chunk);
            }
            if queue.is_closed {
                return None;
            }
            queue = self
                .changed
                .wait(queue)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

struct HelpedJoin<'l> {
    shared: Arc<Shared>,
    /// In order. An error of the left side comes after the results for the rows before it.
    sent: VecDeque<Result<Sent, Report>>,
    batch: std::vec::IntoIter<Tuple>,
    max_sent: usize,
    chunk_rows: usize,
    threads: Vec<JoinHandle<()>>,
    has_helped_join: &'l AtomicBool,
}

impl<'l> HelpedJoin<'l> {
    /// `None` if the connection of the transaction should go on alone.
    fn start(
        tx: &'l SqliteTx<'_>,
        query: usize,
        lookups: &RowLookupFactory,
        chunk_rows: usize,
    ) -> Option<Self> {
        let helpers = helper_count();
        if helpers < 2 || is_wal(tx).unwrap_or(true) {
            return None;
        }
        // A join can be the left side of another one, and each would open connections.
        let has_helped_join = tx.has_helped_join();
        if has_helped_join.swap(true, Ordering::AcqRel) {
            return None;
        }
        let mut ret = Self {
            shared: Arc::new(Shared {
                query,
                lookups: lookups.clone(),
                stop: AtomicBool::new(false),
                locking: Mutex::new(()),
                queue: Mutex::new(Queue {
                    chunks: VecDeque::new(),
                    is_closed: false,
                    helpers: 0,
                }),
                changed: Condvar::new(),
            }),
            sent: VecDeque::new(),
            batch: vec![].into_iter(),
            max_sent: helpers * CHUNKS_AHEAD,
            chunk_rows,
            threads: vec![],
            has_helped_join,
        };
        for _ in 0..helpers {
            ret.shared.queue().helpers += 1;
            let helper = Helper(ret.shared.clone());
            let storage = tx.storage().clone();
            // If this fails, the closure is dropped, and `helper` with it.
            if let Ok(thread) = std::thread::Builder::new()
                .name("cozo-join".to_string())
                .spawn(move || helper.run(&storage))
            {
                ret.threads.push(thread);
            }
        }
        (!ret.threads.is_empty()).then_some(ret)
    }

    fn next_tuple(&mut self, left: &mut Option<TupleIter<'_>>) -> Result<Next> {
        loop {
            if let Some(tuple) = self.batch.next() {
                return Ok(Next::Tuple(tuple));
            }
            self.hand_out(left);
            let received = match self.sent.front() {
                None => return Ok(Next::Done),
                Some(Ok(sent)) => sent.receiver.recv(),
                Some(Err(_)) => Ok(Message::Done),
            };
            match received {
                Ok(Message::Tuples(tuples)) => self.batch = tuples.into_iter(),
                Ok(Message::Done) => {
                    if let Some(Err(err)) = self.sent.pop_front() {
                        return Err(err);
                    }
                }
                Ok(Message::Failed(err)) => {
                    *left = None;
                    self.sent.clear();
                    return Err(err);
                }
                Err(_) => {
                    let Some(Ok(sent)) = self.sent.pop_front() else {
                        continue;
                    };
                    if sent.is_taken.load(Ordering::Relaxed) {
                        // Some of its results may have come already, so do not read it again.
                        *left = None;
                        self.sent.clear();
                        return Err(miette!(
                            "a thread that was reading the database has stopped"
                        ));
                    }
                    let rows = Arc::try_unwrap(sent.left).unwrap_or_else(|rows| (*rows).clone());
                    return Ok(Next::Unread(rows));
                }
            }
        }
    }

    /// Keep the helpers busy with chunks of the left side.
    fn hand_out(&mut self, left: &mut Option<TupleIter<'_>>) {
        while self.sent.len() < self.max_sent {
            let Some(rows) = left else {
                return;
            };
            let mut chunk = Vec::with_capacity(self.chunk_rows);
            let mut failed = None;
            let mut is_last = false;
            while chunk.len() < self.chunk_rows {
                match rows.next() {
                    Some(Ok(row)) => chunk.push(row),
                    Some(Err(err)) => {
                        failed = Some(err);
                        is_last = true;
                        break;
                    }
                    None => {
                        is_last = true;
                        break;
                    }
                }
            }
            if !chunk.is_empty() {
                self.send(chunk);
            }
            self.sent.extend(failed.map(Err));
            if is_last {
                *left = None;
                // Helpers that find nothing more to do give up their lock.
                self.shared.queue().is_closed = true;
                self.shared.changed.notify_all();
            }
        }
    }

    fn send(&mut self, left: Vec<Tuple>) {
        let left = Arc::new(left);
        let is_taken = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = sync_channel(BATCHES_AHEAD);
        let chunk = Chunk {
            left: left.clone(),
            sender,
            is_taken: is_taken.clone(),
        };
        {
            let mut queue = self.shared.queue();
            // Without a helper, the sender is dropped here, and the join does it itself.
            if queue.helpers > 0 {
                queue.chunks.push_back(chunk);
            }
        }
        self.shared.changed.notify_one();
        self.sent.push_back(Ok(Sent {
            left,
            receiver,
            is_taken,
        }));
    }
}

impl Drop for HelpedJoin<'_> {
    fn drop(&mut self) {
        {
            let mut queue = self.shared.queue();
            self.shared.stop.store(true, Ordering::Relaxed);
            queue.is_closed = true;
            queue.chunks.clear();
        }
        self.shared.changed.notify_all();
        // Nobody can be left waiting to send a result.
        self.sent.clear();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        self.has_helped_join.store(false, Ordering::Release);
    }
}

struct Helper(Arc<Shared>);

impl Drop for Helper {
    fn drop(&mut self) {
        let mut queue = self.0.queue();
        queue.helpers -= 1;
        if queue.helpers == 0 {
            // Nobody is left to take these. Without a sender, the join does them itself.
            queue.chunks.clear();
        }
    }
}

impl Helper {
    fn run(self, storage: &SqliteStorage) {
        let shared = &*self.0;
        with_helper_connection(storage, &shared.locking, |conn| {
            // Before taking a chunk, so that others can have it if this fails.
            let mut stmt = conn.prepare(QUERIES[shared.query])?;
            let mut lookup = (shared.lookups)();
            while let Some(chunk) = shared.take() {
                let last = match self.read_chunk(&mut stmt, &mut *lookup, &chunk) {
                    Ok(()) => Message::Done,
                    Err(err) => Message::Failed(err),
                };
                // The join may have ended meanwhile, and then it does not matter.
                let _ = chunk.sender.send(last);
                stmt.reset()?;
            }
            Ok(())
        });
    }

    fn read_chunk(
        &self,
        stmt: &mut Statement<'_>,
        lookup: &mut dyn RowLookup,
        chunk: &Chunk,
    ) -> Result<()> {
        let mut tuples = Vec::with_capacity(BATCH_ROWS);
        let mut bytes = 0;
        let mut rows = 0;
        for left in chunk.left.iter() {
            if self.0.stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            let (lower, upper) = lookup.range(left);
            stmt.reset().into_diagnostic()?;
            stmt.bind((1, lower.as_slice())).into_diagnostic()?;
            stmt.bind((2, upper.as_slice())).into_diagnostic()?;
            loop {
                // A filter may let nothing through for a long time.
                rows += 1;
                if rows % BATCH_ROWS == 0 && self.0.stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let row = match stmt.next().into_diagnostic() {
                    Ok(State::Done) => break,
                    Ok(State::Row) => RangeStmt::read_row(stmt, self.0.query).and_then(|(k, v)| {
                        let tuple = lookup.join(left, &k, &v)?;
                        if tuple.is_some() {
                            bytes += k.len() + v.len();
                        }
                        Ok(tuple)
                    }),
                    Err(err) => Err(err),
                };
                match row {
                    Ok(tuple) => tuples.extend(tuple),
                    Err(err) => {
                        let _ = chunk.sender.send(Message::Tuples(tuples));
                        return Err(err);
                    }
                }
                if tuples.len() == BATCH_ROWS || bytes >= BATCH_BYTES {
                    bytes = 0;
                    let full = std::mem::replace(&mut tuples, Vec::with_capacity(BATCH_ROWS));
                    if chunk.sender.send(Message::Tuples(full)).is_err() {
                        return Ok(());
                    }
                }
            }
        }
        if !tuples.is_empty() {
            let _ = chunk.sender.send(Message::Tuples(tuples));
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "rayon"))]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use sqlite::Connection;

    use super::*;
    use crate::data::tuple::TupleT;
    use crate::data::value::DataValue;
    use crate::runtime::relation::{decode_tuple_from_kv, RelationId};
    use crate::storage::Storage;
    use crate::{new_cozo_sqlite, Db, ScriptMutability};

    const ROWS: i64 = 5_000;
    /// How many rows are found for each row of the left side.
    const FOUND: i64 = 3;

    fn key(i: i64) -> Vec<u8> {
        [DataValue::from(i)].encode_as_key(RelationId(77))
    }

    fn storage() -> (tempfile::TempDir, PathBuf, Db<SqliteStorage>) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("join.sqlite");
        let db = new_cozo_sqlite(&path).unwrap();
        let mut tx = db.db.transact(true).unwrap();
        for i in 0..ROWS + FOUND {
            tx.put(&key(i), &[]).unwrap();
        }
        tx.commit().unwrap();
        drop(tx);
        (tmp, path, db)
    }

    /// Finds the `found` rows from the one with the number on the left side.
    #[derive(Clone, Copy, Default)]
    struct Following {
        found: i64,
        /// From this number on, the left side matches every row.
        all_from: Option<i64>,
        bad: Option<i64>,
        panics: bool,
        /// Pass no row on, and take a while for each.
        is_slow: bool,
    }

    impl RowLookup for Following {
        fn range(&mut self, left: &[DataValue]) -> (Vec<u8>, Vec<u8>) {
            let i = left[0].get_int().unwrap();
            if self.all_from.is_some_and(|from| i >= from) {
                return (key(0), key(ROWS + FOUND));
            }
            (key(i), key(i + self.found))
        }

        fn join(&mut self, left: &[DataValue], key: &[u8], _: &[u8]) -> Result<Option<Tuple>> {
            let mut row = decode_tuple_from_kv(key, &[], None)?;
            if row[0].get_int() == self.bad {
                assert!(!self.panics, "a test of what happens after a panic");
                bail!("bad row");
            }
            if self.is_slow && left[0].get_int() >= self.all_from {
                std::thread::sleep(Duration::from_millis(1));
                return Ok(None);
            }
            row.insert(0, left[0].clone());
            Ok(Some(row))
        }
    }

    fn join<'l, 's>(
        tx: &'l SqliteTx<'s>,
        left: impl Iterator<Item = Result<Tuple>> + 'l,
        found: i64,
        bad: Option<i64>,
    ) -> LookupJoin<'l, 's> {
        let lookup = Following {
            found,
            bad,
            ..Default::default()
        };
        join_with(tx, left, lookup)
    }

    fn join_with<'l, 's>(
        tx: &'l SqliteTx<'s>,
        left: impl Iterator<Item = Result<Tuple>> + 'l,
        lookup: Following,
    ) -> LookupJoin<'l, 's> {
        LookupJoin::new(tx, Box::new(left), 4, Arc::new(move || Box::new(lookup)))
    }

    fn in_order() -> impl Iterator<Item = Result<Tuple>> {
        (0..ROWS).map(|i| Ok(Tuple::from_iter([DataValue::from(i)])))
    }

    /// Not in the order of the keys.
    fn left() -> impl Iterator<Item = Result<Tuple>> {
        (0..ROWS).map(|i| Ok(Tuple::from_iter([DataValue::from(i * 1009 % ROWS)])))
    }

    fn expected() -> Vec<(i64, i64)> {
        let left = (0..ROWS).map(|i| i * 1009 % ROWS);
        left.flat_map(|i| (i..i + FOUND).map(move |j| (i, j)))
            .collect()
    }

    fn pair(row: Result<Tuple>) -> (i64, i64) {
        let row = row.unwrap();
        (row[0].get_int().unwrap(), row[1].get_int().unwrap())
    }

    fn until_helped(rows: &mut LookupJoin<'_, '_>) -> Vec<(i64, i64)> {
        let mut pairs = vec![];
        while rows.helped.is_none() {
            pairs.push(pair(rows.next().expect("the join got no help")));
        }
        pairs
    }

    #[test]
    fn a_helped_join_keeps_the_order() {
        let (_tmp, _path, db) = storage();
        let tx = db.db.transact(false).unwrap();
        let mut rows = join(&tx, left(), FOUND, None);
        let mut pairs = until_helped(&mut rows);
        assert!(pairs.len() < expected().len() / 2);
        pairs.extend(rows.by_ref().map(pair));
        assert_eq!(pairs, expected());
        assert!(rows.next().is_none());
    }

    #[test]
    fn a_join_gives_up_its_locks() {
        let (_tmp, path, db) = storage();
        let tx = db.db.transact(false).unwrap();
        let other = Connection::open(&path).unwrap();
        let write = "delete from cozo where rowid = 1;";
        // At its end, even if it is not dropped.
        let mut rows = join(&tx, left(), FOUND, None);
        until_helped(&mut rows);
        assert!(other.execute(write).is_err());
        assert!(rows.by_ref().count() > 0);
        other.execute(write).unwrap();
        // And when it is dropped, although helpers are waiting to send a great many rows.
        for more in [0, 1, 20_000] {
            let lookup = Following {
                found: 1,
                all_from: Some(1_500),
                ..Default::default()
            };
            let mut rows = join_with(&tx, in_order(), lookup);
            until_helped(&mut rows);
            assert_eq!(rows.by_ref().take(more).count(), more);
            assert!(other.execute(write).is_err());
            drop(rows);
            other.execute(write).unwrap();
        }
    }

    #[test]
    fn an_error_comes_after_the_rows_before_it() {
        let (_tmp, _path, db) = storage();
        let tx = db.db.transact(false).unwrap();
        // From a lookup.
        let mut rows = join(&tx, in_order(), 1, Some(4_321));
        assert_eq!(rows.by_ref().take_while(Result::is_ok).count(), 4_321);
        assert!(rows.next().is_none());
        // From the left side.
        let left = in_order()
            .take(4_321)
            .chain([Err(miette!("bad left row"))])
            .chain(in_order());
        let mut rows = join(&tx, left, 1, None);
        assert_eq!(rows.by_ref().take_while(Result::is_ok).count(), 4_321);
    }

    #[test]
    fn helpers_stop_soon_when_nothing_passes_the_filter() {
        let (_tmp, _path, db) = storage();
        let tx = db.db.transact(false).unwrap();
        let lookup = Following {
            found: 1,
            all_from: Some(1_000),
            is_slow: true,
            ..Default::default()
        };
        let mut rows = join_with(&tx, in_order(), lookup);
        until_helped(&mut rows);
        std::thread::sleep(Duration::from_millis(200));
        let start = Instant::now();
        drop(rows);
        // Each range alone would take five seconds.
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn a_panic_in_a_helper_becomes_an_error() {
        let (_tmp, _path, db) = storage();
        let tx = db.db.transact(false).unwrap();
        let lookup = Following {
            found: 1,
            bad: Some(4_000),
            panics: true,
            ..Default::default()
        };
        let mut rows = join_with(&tx, in_order(), lookup);
        until_helped(&mut rows);
        let err = rows.by_ref().find_map(Result::err).unwrap();
        assert!(err.to_string().contains("has stopped"));
        assert!(rows.next().is_none());
    }

    #[test]
    fn many_matches_for_each_row_are_left_to_the_scans() {
        let (_tmp, _path, db) = storage();
        let tx = db.db.transact(false).unwrap();
        let all = |all_from| Following {
            found: MAX_MATCHES as i64 / 2,
            all_from,
            ..Default::default()
        };
        let mut rows = join_with(&tx, in_order().take(5), all(Some(0)));
        assert_eq!(rows.by_ref().count(), 5 * (ROWS + FOUND) as usize);
        assert!(rows.may_get_help);
        // With fewer, each helper takes one row at a time.
        let mut rows = join_with(&tx, in_order().take(20), all(None));
        until_helped(&mut rows);
        assert_eq!(
            rows.helped.as_ref().map(|helped| helped.chunk_rows),
            Some(1)
        );
    }

    #[test]
    fn only_one_join_at_a_time_gets_help() {
        let (_tmp, _path, db) = storage();
        let tx = db.db.transact(false).unwrap();
        let mut first = join(&tx, left(), FOUND, None);
        let mut pairs = until_helped(&mut first);
        let mut second = join(&tx, left(), FOUND, None);
        assert_eq!(second.by_ref().map(pair).collect::<Vec<_>>(), expected());
        assert!(!second.may_get_help && second.helped.is_none());
        pairs.extend(first.by_ref().map(pair));
        assert_eq!(pairs, expected());
        drop(first);
        until_helped(&mut join(&tx, left(), FOUND, None));
    }

    #[test]
    fn write_transactions_and_wal_files_use_one_connection() {
        let (_tmp, path, db) = storage();
        let mut tx = db.db.transact(true).unwrap();
        tx.del(&key(0)).unwrap();
        let mut rows = join(&tx, left(), FOUND, None);
        assert_eq!(rows.by_ref().count(), expected().len() - 1);
        assert!(!rows.may_get_help && rows.helped.is_none());
        drop(rows);
        drop(tx);
        drop(db);
        let conn = Connection::open(&path).unwrap();
        conn.execute("pragma journal_mode=wal;").unwrap();
        let db = new_cozo_sqlite(&path).unwrap();
        let tx = db.db.transact(false).unwrap();
        let mut rows = join(&tx, left(), FOUND, None);
        while rows.may_get_help {
            assert!(rows.next().is_some());
        }
        assert!(rows.helped.is_none());
    }

    /// Starts a commit that has to wait for the readers, and lets no new ones in.
    fn commit_elsewhere(path: &Path) -> JoinHandle<()> {
        let path = path.to_path_buf();
        let thread = std::thread::spawn({
            let path = path.clone();
            move || {
                let mut conn = Connection::open(path).unwrap();
                conn.set_busy_timeout(60_000).unwrap();
                conn.execute("begin immediate; delete from cozo; commit;")
                    .unwrap();
            }
        });
        let probe = Connection::open(path).unwrap();
        let start = Instant::now();
        while probe.execute("select count(*) from cozo;").is_ok() {
            assert!(start.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(5));
        }
        thread
    }

    #[test]
    fn a_waiting_writer_neither_blocks_nor_changes_the_join() {
        for helped_first in [false, true] {
            let (_tmp, path, db) = storage();
            let tx = db.db.transact(false).unwrap();
            let mut rows = join(&tx, left(), FOUND, None);
            let mut pairs = if helped_first {
                until_helped(&mut rows)
            } else {
                // The lock is held from the second row of the left side on.
                rows.by_ref().take(FOUND as usize + 1).map(pair).collect()
            };
            let writer = commit_elsewhere(&path);
            let start = Instant::now();
            pairs.extend(rows.by_ref().map(pair));
            assert!(start.elapsed() < Duration::from_secs(4));
            assert_eq!(pairs, expected());
            // The commit goes through although the join still exists.
            writer.join().unwrap();
            drop(rows);
            assert_eq!(join(&tx, left(), FOUND, None).count(), 0);
        }
    }

    #[test]
    fn joins_give_the_same_on_sqlite_as_in_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let sqlite = new_cozo_sqlite(tmp.path().join("same.sqlite")).unwrap();
        let mem = crate::new_cozo_mem().unwrap();
        for script in [
            "?[id, risk, note] := i in int_range(6000), id = concat('node ', to_string(i)), risk = mod(i, 17) / 4, note = mod(i, 5)
                :create node {id: String => risk: Float, note: Int}",
            "?[source, target, kind, weight] := i in int_range(20000), source = concat('node ', to_string(mod(i * 7, 6100))),
                target = concat('node ', to_string(mod(i * 13, 5900))), kind = mod(i, 3), weight = mod(i, 11)
                :create edge {source: String, target: String, kind: Int => weight: Int}",
            "?[a, b, c] := i in int_range(9000), a = mod(i, 3000), b = i, c = mod(i, 7) :create num {a: Int, b: Int => c: Int}",
        ] {
            sqlite.run_script(script, Default::default(), ScriptMutability::Mutable).unwrap();
            mem.run_script(script, Default::default(), ScriptMutability::Mutable).unwrap();
        }
        for query in [
            "?[id, s] := *node{id: src, risk: r}, *edge{source: src, target: id}, s = r * 0.5",
            "?[id, w, r] := *node{id: src, risk: r}, *edge{source: src, target: id, weight: w}, w > 4",
            "?[src, count(id)] := *node{id: src}, *edge{source: src, target: id, kind: 1}",
            "?[count(id)] := *node{id: src}, *edge{source: src, target: id}",
            // Whole keys.
            "?[s, r] := *edge{source: s, target: t}, *node{id: t, risk: r}, r >= 2",
            "?[s, t, n] := *edge{source: s, target: t, kind: n}, *node{id: t, note: n}",
            "?[a, b] := *num{a, b}, *num{a, b, c: 3}",
            // One join is the left side of the next.
            "?[a, c, r] := *edge{source: a, target: b}, *edge{source: b, target: c}, *node{id: c, risk: r}",
            // Bounds on the key column after the joined one.
            "?[a, b] := *num{a, c: 2}, *num{a, b}, b > 3000, b <= 7000",
            "?[a, b, c] := *num{a}, *num{a, b, c}, b >= 6000, c != 1",
            "s[x] <- [['node 1'], ['node 7']] a[x] := s[x] a[y] := a[x], *edge{source: x, target: y} ?[x] := a[x]",
            "?[id, r] := *node{id: src, risk: r}, *edge{source: src, target: id} :limit 9000 :offset 20",
        ] {
            let run = |res: Result<crate::NamedRows>| {
                res.map(|r| r.rows).unwrap_or_else(|e| panic!("{query}: {e:?}"))
            };
            let expected = run(mem.run_script(query, Default::default(), ScriptMutability::Immutable));
            assert!(!expected.is_empty(), "{query}");
            let found = run(sqlite.run_script(query, Default::default(), ScriptMutability::Immutable));
            assert_eq!(found, expected, "{query}");
            if !query.contains(":limit") && !query.contains("count(") {
                // The same join in a write transaction.
                let (_, head) = query.rsplit_once("?[").unwrap();
                let (columns, _) = head.split_once(']').unwrap();
                let write = format!("{query} :replace found {{{columns}}}");
                run(sqlite.run_script(&write, Default::default(), ScriptMutability::Mutable));
                let read = format!("?[{columns}] := *found{{{columns}}}");
                let found = run(sqlite.run_script(&read, Default::default(), ScriptMutability::Immutable));
                assert_eq!(found, expected, "{query}");
            }
        }
        let bad = "?[a, b] := *num{a}, *num{a, b, c}, b > 5000, c > 'text'";
        for db_result in [
            sqlite.run_script(bad, Default::default(), ScriptMutability::Immutable),
            mem.run_script(bad, Default::default(), ScriptMutability::Immutable),
        ] {
            let err = db_result.unwrap_err();
            assert_eq!(err.to_string(), "Evaluation of expression failed");
        }
    }

    #[test]
    fn a_single_query_gives_up_the_lock_after_its_last_read() {
        use crate::data::functions::current_validity;
        use crate::parse::{parse_script, CozoScript};

        let (_tmp, path, db) = storage();
        db.run_script(
            "?[a, b] := a in int_range(3000), b = a + 1 :create next {a, b}",
            Default::default(),
            ScriptMutability::Mutable,
        )
        .unwrap();
        let other = Connection::open(&path).unwrap();
        for (query, is_simple) in [
            ("?[a, c] := *next{a, b}, *next{a: b, b: c}", true),
            (
                "?[a, d] := *next{a, b}, *next{a: b, b: c}, d = c / 2, d > 7",
                true,
            ),
            ("?[count(a)] := *next{a, b}, b > 5", true),
            // It is not clear which of these reads last.
            ("?[a] := *next{a, b: 5} ?[a] := *next{a, b: 6}", false),
        ] {
            for is_single in [true, false] {
                let vld = current_validity();
                let script =
                    parse_script(query, &Default::default(), &db.get_fixed_rules(), vld).unwrap();
                let CozoScript::Single(program) = script else {
                    panic!("{query}");
                };
                let mut tx = db.transact().unwrap();
                tx.is_single_read = is_single;
                let (none, mut changes) = (Default::default(), Default::default());
                let (rows, _) = db
                    .run_query(&mut tx, program, vld, &none, &mut changes, true)
                    .unwrap();
                assert!(!rows.rows.is_empty(), "{query}");
                let is_free = other.execute("begin exclusive; rollback;").is_ok();
                assert_eq!(is_free, is_single && is_simple, "{query}");
            }
        }
    }

    #[test]
    fn a_query_sees_one_state_while_others_commit() {
        let (_tmp, path, db) = storage();
        let write = |db: &Db<SqliteStorage>, script: &str| {
            db.run_script(script, Default::default(), ScriptMutability::Mutable)
                .unwrap()
        };
        write(
            &db,
            "?[k, v] := k in int_range(4000), v = 0 :create state {k => v}",
        );
        let stop = Arc::new(AtomicBool::new(false));
        let writer = std::thread::spawn({
            let stop = stop.clone();
            move || {
                // Shares nothing with the other one but the file.
                let db = new_cozo_sqlite(path).unwrap();
                let mut commits = 0;
                while !stop.load(Ordering::Relaxed) {
                    write(
                        &db,
                        "?[k, v] := *state{k, v: old}, v = old + 1 :put state {k => v}",
                    );
                    commits += 1;
                    std::thread::sleep(Duration::from_millis(5));
                }
                commits
            }
        });
        let start = Instant::now();
        let mut seen = std::collections::BTreeSet::new();
        while start.elapsed() < Duration::from_secs(5) {
            let rows = db
                .run_script(
                    "?[a, b, count(k)] := *state{k, v: a}, *state{k, v: b}",
                    Default::default(),
                    ScriptMutability::Immutable,
                )
                .unwrap()
                .rows;
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0][0], rows[0][1]);
            assert_eq!(rows[0][2], DataValue::from(4000));
            seen.insert(rows[0][0].get_int());
        }
        stop.store(true, Ordering::Relaxed);
        assert!(writer.join().unwrap() > 1);
        assert!(seen.len() > 1);
    }
}
