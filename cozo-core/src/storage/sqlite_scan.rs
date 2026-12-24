/*
 * Copyright 2022, The Cozo Project Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Long scans of the Sqlite storage, read by several connections at once.
//!
//! A scan starts on the connection of its transaction. If it turns out to be long, the rest of
//! the range is cut into parts, and helper threads read them, each through a connection of its
//! own. The rows come out in key order, as from a single connection.
//!
//! All of them see the same data: the statement that began the scan stays open until the scan
//! ends, so its connection keeps its shared lock on the file, and nobody can commit meanwhile.
//! That holds for a rollback journal only, and not for changes of the transaction itself, so
//! write transactions and files in WAL mode are read by one connection.
//!
//! A helper never waits for a lock. Another process that is about to commit lets no new reader
//! in, but it also waits for this scan to end, so waiting would stop both. If no helper gets a
//! lock, then the transaction's own connection reads all parts.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use miette::{miette, IntoDiagnostic, Report, Result};
use sqlite::{ConnectionThreadSafe, State, Statement};

use crate::data::tuple::Tuple;
use crate::data::value::DataValue;
use crate::storage::sqlite::{
    RangeStmt, SqliteStorage, SqliteTx, BUSY_TIMEOUT_MS, COUNT_RANGE_QUERY, KEY_RANGE_QUERY,
    QUERIES,
};
use crate::storage::{RowMapper, RowMapperFactory};

/// A scan gets help after it has read this much.
const SOLO_BYTES: usize = 1 << 20;
const MAX_HELPERS: usize = 8;
/// It takes at least this many parts to make helpers worthwhile, and more only cost time.
const MIN_PARTS: usize = 8;
const MAX_PARTS: usize = 256;
/// How many parts per helper may be read ahead of the one that is being consumed.
const PARTS_AHEAD: usize = 3;
pub(super) const BATCH_ROWS: usize = 256;

/// Rows in a key range, each passed through a [`RowMapper`].
pub(super) struct MappedScan<'l, 's> {
    // Dropped first: the helpers must stop while `rows` still holds the shared lock.
    helped: Option<HelpedScan>,
    /// The part that no helper could read.
    unread: Option<(RangeStmt<'l, 's>, RowMapper)>,
    rows: RangeStmt<'l, 's>,
    map: RowMapper,
    solo_bytes: Option<usize>,
    tx: &'l SqliteTx<'s>,
    upper: Vec<u8>,
    query: usize,
    mappers: RowMapperFactory,
}

impl<'l, 's: 'l> MappedScan<'l, 's> {
    pub(super) fn new(
        tx: &'l SqliteTx<'s>,
        lower: &[u8],
        upper: &[u8],
        query: usize,
        mappers: RowMapperFactory,
    ) -> Result<Self> {
        Ok(Self {
            helped: None,
            unread: None,
            rows: tx.range_stmt(query, lower, upper)?,
            map: mappers(),
            solo_bytes: (cfg!(feature = "rayon") && !tx.is_write()).then_some(0),
            tx,
            upper: upper.to_vec(),
            query,
            mappers,
        })
    }

    fn next_tuple(&mut self) -> Result<Option<Tuple>> {
        loop {
            if let Some((rows, map)) = &mut self.unread {
                match rows.next_row(|k, v| map(k, v))? {
                    None => self.unread = None,
                    Some(None) => {}
                    Some(tuple) => return Ok(tuple),
                }
                continue;
            }
            if let Some(helped) = &mut self.helped {
                match helped.next_tuple()? {
                    Next::Tuple(tuple) => return Ok(Some(tuple)),
                    Next::Unread(lower, upper) => {
                        let rows = self.tx.range_stmt(self.query, &lower, &upper)?;
                        self.unread = Some((rows, (self.mappers)()));
                        continue;
                    }
                    Next::Done => return Ok(None),
                }
            }

            let map = &mut self.map;
            let solo_bytes = &mut self.solo_bytes;
            let mut last_key = None;
            let row = self.rows.next_row(|k, v| {
                if let Some(bytes) = solo_bytes {
                    *bytes += k.len() + v.len();
                    if *bytes >= SOLO_BYTES {
                        *solo_bytes = None;
                        last_key = Some(k.to_vec());
                    }
                }
                map(k, v)
            })?;
            if let Some(mut next_key) = last_key {
                next_key.push(0);
                self.helped = get_help(
                    self.tx,
                    next_key,
                    &self.upper,
                    self.query,
                    self.mappers.clone(),
                );
            }
            match row {
                None => return Ok(None),
                Some(None) => {}
                Some(tuple) => return Ok(tuple),
            }
        }
    }
}

impl Iterator for MappedScan<'_, '_> {
    type Item = Result<Tuple>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_tuple().transpose()
    }
}

/// The number of rows in the range.
pub(super) fn count(tx: &SqliteTx<'_>, lower: &[u8], upper: &[u8]) -> Result<usize> {
    let count_alone = |query: &str, lower: &[u8], upper: &[u8]| -> Result<usize> {
        let mut stmt = tx.prepare(query)?;
        stmt.bind((1, lower)).into_diagnostic()?;
        stmt.bind((2, upper)).into_diagnostic()?;
        match stmt.next().into_diagnostic()? {
            State::Row => Ok(stmt.read::<i64, _>(0).into_diagnostic()? as usize),
            State::Done => bail!("range count query returned no rows"),
        }
    };
    if cfg!(feature = "rayon") && !tx.is_write() {
        let few = count_alone(COUNT_FEW, lower, upper)?;
        if few < COUNT_FEW_LIMIT {
            return Ok(few);
        }
        // Keeps the shared lock, like the first statement of a scan.
        let mut lock = tx.range_stmt(KEY_RANGE_QUERY, lower, upper)?;
        if lock.next_row(|_, _| Ok(()))?.is_none() {
            return Ok(0);
        }
        if let Some(mut helped) = get_help(
            tx,
            lower.to_vec(),
            upper,
            COUNT_RANGE_QUERY,
            Arc::new(|| Box::new(|_, _| Ok(None))),
        ) {
            let mut total = 0;
            loop {
                total += match helped.next_tuple()? {
                    Next::Tuple(count) => count[0].get_int().unwrap_or_default() as usize,
                    Next::Unread(lower, upper) => {
                        count_alone(QUERIES[COUNT_RANGE_QUERY], &lower, &upper)?
                    }
                    Next::Done => return Ok(total),
                }
            }
        }
    }
    count_alone(QUERIES[COUNT_RANGE_QUERY], lower, upper)
}

const COUNT_FEW_LIMIT: usize = 10_000;
const COUNT_FEW: &str =
    "select count(*) from (select 1 from cozo where k >= ? and k < ? limit 10000);";

pub(super) fn helper_count() -> usize {
    std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(MAX_HELPERS)
}

/// In WAL mode, others can commit during a scan, so several connections could see different data.
pub(super) fn is_wal(tx: &SqliteTx<'_>) -> Result<bool> {
    let mut mode = tx.prepare("pragma journal_mode;")?;
    Ok(mode.next().into_diagnostic()? != State::Row
        || mode.read::<String, _>(0).into_diagnostic()? == "wal")
}

/// Runs `read` with a connection that holds the shared lock on the file, if it can get one at
/// once.
///
/// `locking` is held while taking the lock. On Windows, Sqlite takes an exclusive lock for a
/// moment to get there, and sleeps if somebody else has it.
pub(super) fn with_helper_connection(
    storage: &SqliteStorage,
    locking: &Mutex<()>,
    read: impl FnOnce(&ConnectionThreadSafe) -> sqlite::Result<()>,
) {
    let Ok(mut conn) = storage.take_connection() else {
        return;
    };
    if conn.set_busy_timeout(0).is_err() {
        return;
    }
    {
        let _one_at_a_time = locking.lock().unwrap_or_else(PoisonError::into_inner);
        if conn.execute("begin; select 1 from cozo limit 1;").is_err() {
            return;
        }
    }
    // An error has gone to the one who gets the rows, or nobody wants them any more.
    let _ = read(&conn);
    // A connection that is not as it was gets closed instead.
    if conn.execute("rollback;").is_ok() && conn.set_busy_timeout(BUSY_TIMEOUT_MS).is_ok() {
        storage.return_connection(conn);
    }
}

/// `None` if one connection should go on alone.
fn get_help(
    tx: &SqliteTx<'_>,
    lower: Vec<u8>,
    upper: &[u8],
    query: usize,
    mappers: RowMapperFactory,
) -> Option<HelpedScan> {
    let helpers = helper_count();
    if helpers < 2 {
        return None;
    }
    // Help is optional, so whatever fails here is left for the scan itself to report.
    let parts = split(tx, lower, upper).ok()?;
    if parts.len() < MIN_PARTS {
        return None;
    }
    HelpedScan::start(tx.storage(), parts, query, mappers, helpers)
}

type Part = (Vec<u8>, Vec<u8>);

/// Cut the range into parts of roughly the same number of rows.
fn split(tx: &SqliteTx<'_>, lower: Vec<u8>, upper: &[u8]) -> Result<Vec<Part>> {
    if is_wal(tx)? {
        return Ok(vec![]);
    }
    let mut keys = sample_keys(tx, &lower, upper)?;
    if keys.len() < FEW_SAMPLES {
        keys = step_through_keys(tx, &lower, upper)?;
    }
    let every = keys.len().div_ceil(MAX_PARTS).max(1);
    let mut parts = vec![];
    let mut lower = lower;
    for key in keys.into_iter().step_by(every) {
        parts.push((std::mem::replace(&mut lower, key.clone()), key));
    }
    parts.push((lower, upper.to_vec()));
    Ok(parts)
}

/// Keys inside the range, in order, that divide it well enough if it is a large part of the table.
///
/// Sqlite cannot tell the key in the middle of a range, but the rows also have numbers, and any of
/// them is found at once. So these are the keys of evenly spaced rows.
fn sample_keys(tx: &SqliteTx<'_>, lower: &[u8], upper: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut last = tx.prepare("select max(rowid) from cozo;")?;
    if last.next().into_diagnostic()? != State::Row {
        return Ok(vec![]);
    }
    let last = last.read::<i64, _>(0).into_diagnostic()?;
    let step = (last / (last / 2048).clamp(64, 4096)).max(1);
    let mut row =
        tx.prepare("select rowid, k from cozo where rowid >= ? order by rowid limit 1;")?;
    let mut keys = vec![];
    let mut at = 1;
    while at <= last {
        row.reset().into_diagnostic()?;
        row.bind((1, at)).into_diagnostic()?;
        if row.next().into_diagnostic()? != State::Row {
            break;
        }
        let id = row.read::<i64, _>(0).into_diagnostic()?;
        let key = row.read::<Vec<u8>, _>(1).into_diagnostic()?;
        if key.as_slice() > lower && key.as_slice() < upper {
            keys.push(key);
        }
        at = at.saturating_add(step).max(id.saturating_add(1));
    }
    keys.sort_unstable();
    Ok(keys)
}

/// Fewer sampled keys than this do not divide a range well.
const FEW_SAMPLES: usize = 64;

/// Every so-manieth key of the range. This goes through the whole range, but only in the index,
/// and without handing out the keys in between.
fn step_through_keys(tx: &SqliteTx<'_>, lower: &[u8], upper: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut next =
        tx.prepare("select k from cozo where k >= ? and k < ? order by k limit 1 offset ?;")?;
    let mut keys: Vec<Vec<u8>> = vec![];
    let mut step = 32;
    loop {
        next.reset().into_diagnostic()?;
        next.bind((1, keys.last().map_or(lower, |key| key.as_slice())))
            .into_diagnostic()?;
        next.bind((2, upper)).into_diagnostic()?;
        next.bind((3, step)).into_diagnostic()?;
        if next.next().into_diagnostic()? != State::Row {
            return Ok(keys);
        }
        keys.push(next.read::<Vec<u8>, _>(0).into_diagnostic()?);
        if keys.len() == MAX_PARTS {
            // Go on with every other key and steps of twice the length.
            let mut nth = 0;
            keys.retain(|_| {
                nth += 1;
                nth % 2 == 0
            });
            step *= 2;
        }
    }
}

pub(super) enum Message {
    Tuples(Vec<Tuple>),
    Failed(Report),
    Done,
}

enum Next {
    Tuple(Tuple),
    Unread(Vec<u8>, Vec<u8>),
    Done,
}

struct Shared {
    parts: Vec<Part>,
    query: usize,
    mappers: RowMapperFactory,
    stop: AtomicBool,
    /// See [`with_helper_connection`].
    locking: Mutex<()>,
    queue: Mutex<Queue>,
    moved: Condvar,
}

struct Queue {
    /// The parts that nobody has taken, from `next` on.
    senders: VecDeque<Sender<Message>>,
    next: usize,
    /// Parts from here on must wait.
    limit: usize,
    helpers: usize,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait for a part to read. Parts are taken in order, so the one being consumed always has
    /// a helper.
    fn take(&self) -> Option<(usize, Sender<Message>)> {
        let mut queue = self.queue();
        loop {
            if self.stop.load(Ordering::Relaxed) || queue.senders.is_empty() {
                return None;
            }
            if queue.next < queue.limit {
                let part = queue.next;
                queue.next += 1;
                return queue.senders.pop_front().map(|sender| (part, sender));
            }
            queue = self
                .moved
                .wait(queue)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

struct HelpedScan {
    shared: Arc<Shared>,
    receivers: VecDeque<Receiver<Message>>,
    threads: Vec<JoinHandle<()>>,
    part: usize,
    batch: std::vec::IntoIter<Tuple>,
}

impl HelpedScan {
    fn start(
        storage: &SqliteStorage,
        parts: Vec<Part>,
        query: usize,
        mappers: RowMapperFactory,
        helpers: usize,
    ) -> Option<Self> {
        let (senders, receivers) = parts.iter().map(|_| channel()).unzip();
        let shared = Arc::new(Shared {
            parts,
            query,
            mappers,
            stop: AtomicBool::new(false),
            locking: Mutex::new(()),
            queue: Mutex::new(Queue {
                senders,
                next: 0,
                limit: helpers * PARTS_AHEAD,
                helpers: 0,
            }),
            moved: Condvar::new(),
        });
        let mut ret = Self {
            shared,
            receivers,
            threads: vec![],
            part: 0,
            batch: vec![].into_iter(),
        };
        for _ in 0..helpers {
            ret.shared.queue().helpers += 1;
            let helper = Helper(ret.shared.clone());
            let storage = storage.clone();
            // If this fails, the closure is dropped, and `helper` with it.
            if let Ok(thread) = std::thread::Builder::new()
                .name("cozo-scan".to_string())
                .spawn(move || helper.run(&storage))
            {
                ret.threads.push(thread);
            }
        }
        (!ret.threads.is_empty()).then_some(ret)
    }

    fn next_tuple(&mut self) -> Result<Next> {
        loop {
            if let Some(tuple) = self.batch.next() {
                return Ok(Next::Tuple(tuple));
            }
            let Some(receiver) = self.receivers.front() else {
                return Ok(Next::Done);
            };
            match receiver.recv() {
                Ok(Message::Tuples(tuples)) => self.batch = tuples.into_iter(),
                Ok(Message::Failed(err)) => {
                    self.receivers.clear();
                    return Err(err);
                }
                Ok(Message::Done) => self.next_part(),
                // Somebody took this part and has not finished it. The mapper has seen some of its
                // rows, so do not read it again.
                Err(_) if self.part < self.shared.queue().next => {
                    self.receivers.clear();
                    return Err(miette!(
                        "a thread that was reading the database has stopped"
                    ));
                }
                Err(_) => {
                    let (lower, upper) = self.shared.parts[self.part].clone();
                    self.next_part();
                    return Ok(Next::Unread(lower, upper));
                }
            }
        }
    }

    fn next_part(&mut self) {
        self.receivers.pop_front();
        self.part += 1;
        self.shared.queue().limit += 1;
        self.shared.moved.notify_one();
    }
}

impl Drop for HelpedScan {
    fn drop(&mut self) {
        {
            // Under the lock, so that no helper is between its check and its wait.
            let _queue = self.shared.queue();
            self.shared.stop.store(true, Ordering::Relaxed);
        }
        self.shared.moved.notify_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

struct Helper(Arc<Shared>);

impl Drop for Helper {
    fn drop(&mut self) {
        let mut queue = self.0.queue();
        queue.helpers -= 1;
        if queue.helpers == 0 {
            // Nobody is left to read these. Without a sender, the scan reads them itself.
            queue.senders.clear();
        }
    }
}

impl Helper {
    fn run(self, storage: &SqliteStorage) {
        with_helper_connection(storage, &self.0.locking, |conn| self.read_parts(conn));
    }

    fn read_parts(&self, conn: &ConnectionThreadSafe) -> sqlite::Result<()> {
        // Before taking a part, so that others can have it if this fails.
        let mut stmt = conn.prepare(QUERIES[self.0.query])?;
        while let Some((part, sender)) = self.0.take() {
            let last = match self.read_part(&mut stmt, part, &sender) {
                Ok(()) => Message::Done,
                Err(err) => Message::Failed(err),
            };
            // The scan may have ended meanwhile, and then it does not matter.
            let _ = sender.send(last);
            stmt.reset()?;
        }
        Ok(())
    }

    fn read_part(
        &self,
        stmt: &mut Statement<'_>,
        part: usize,
        sender: &Sender<Message>,
    ) -> Result<()> {
        let shared = &*self.0;
        let (lower, upper) = &shared.parts[part];
        stmt.bind((1, lower.as_slice())).into_diagnostic()?;
        stmt.bind((2, upper.as_slice())).into_diagnostic()?;
        let mut state = stmt.next().into_diagnostic()?;
        if shared.query == COUNT_RANGE_QUERY {
            let count = DataValue::from(stmt.read::<i64, _>(0).into_diagnostic()?);
            let _ = sender.send(Message::Tuples(vec![Tuple::from_iter([count])]));
            return Ok(());
        }
        let mut map = (shared.mappers)();
        let mut tuples = Vec::with_capacity(BATCH_ROWS);
        let mut rows = 0;
        while state == State::Row {
            let row = RangeStmt::read_row(stmt, shared.query).and_then(|(k, v)| map(&k, &v));
            match row {
                Ok(tuple) => tuples.extend(tuple),
                Err(err) => {
                    let _ = sender.send(Message::Tuples(tuples));
                    return Err(err);
                }
            }
            rows += 1;
            if rows % BATCH_ROWS == 0 {
                if shared.stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                if !tuples.is_empty() {
                    let full = std::mem::replace(&mut tuples, Vec::with_capacity(BATCH_ROWS));
                    let _ = sender.send(Message::Tuples(full));
                }
            }
            state = stmt.next().into_diagnostic()?;
        }
        if !tuples.is_empty() {
            let _ = sender.send(Message::Tuples(tuples));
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
    use crate::runtime::relation::{decode_tuple_from_kv, RelationId};
    use crate::storage::{Storage, StoreTx};
    use crate::{new_cozo_sqlite, Db, ScriptMutability};

    const ROWS: i64 = 30_000;
    const RELATION: RelationId = RelationId(77);

    fn key(i: i64) -> Vec<u8> {
        [DataValue::from(i)].encode_as_key(RELATION)
    }

    fn range() -> (Vec<u8>, Vec<u8>) {
        let start = |id: RelationId| Tuple::default().encode_as_key(id);
        (start(RELATION), start(RELATION.next()))
    }

    /// A file with rows of other relations around those in [`range`], in shuffled order.
    fn storage() -> (tempfile::TempDir, PathBuf, Db<SqliteStorage>) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("scan.sqlite");
        let db = new_cozo_sqlite(&path).unwrap();
        let mut tx = db.db.transact(true).unwrap();
        for i in 0..ROWS {
            let i = i * 7919 % ROWS;
            tx.put(&key(i), &[7; 100]).unwrap();
            if i % 3 == 0 {
                for id in [RelationId(76), RelationId(78)] {
                    tx.put(&[DataValue::from(i)].encode_as_key(id), &[1; 9])
                        .unwrap();
                }
            }
        }
        tx.commit().unwrap();
        drop(tx);
        (tmp, path, db)
    }

    fn keys_only(needs: fn(i64) -> Result<bool>) -> RowMapperFactory {
        Arc::new(move || {
            Box::new(move |k, _| {
                let tuple = decode_tuple_from_kv(k, &[], None)?;
                let keep = needs(tuple[0].get_int().unwrap())?;
                Ok(keep.then_some(tuple))
            })
        })
    }

    fn scan<'l, 's>(tx: &'l SqliteTx<'s>, needs: fn(i64) -> Result<bool>) -> MappedScan<'l, 's> {
        let (lower, upper) = range();
        MappedScan::new(tx, &lower, &upper, 4, keys_only(needs)).unwrap()
    }

    fn all(_: i64) -> Result<bool> {
        Ok(true)
    }

    /// Read until helpers are at work.
    fn until_helped(scan: &mut MappedScan<'_, '_>) -> Vec<i64> {
        let mut ids = vec![];
        while scan.helped.is_none() {
            ids.push(id(scan.next().expect("the scan got no help")));
        }
        ids
    }

    fn id(row: Result<Tuple>) -> i64 {
        row.unwrap()[0].get_int().unwrap()
    }

    #[test]
    fn helped_scan_gives_every_row_in_order() {
        let (_tmp, _path, db) = storage();
        let tx = db.db.transact(false).unwrap();
        let mut rows = scan(&tx, all);
        let mut ids = until_helped(&mut rows);
        assert!(ids.len() < ROWS as usize / 2);
        ids.extend(rows.by_ref().map(id));
        assert_eq!(ids, (0..ROWS).collect::<Vec<_>>());
        assert!(rows.next().is_none());

        let some = scan(&tx, |i| Ok(i % 1000 == 5));
        let ids: Vec<_> = some.map(id).collect();
        assert_eq!(
            ids,
            (0..ROWS / 1000).map(|i| i * 1000 + 5).collect::<Vec<_>>()
        );
    }

    #[test]
    fn parts_cover_the_range_without_overlap() {
        let (_tmp, _path, db) = storage();
        let tx = db.db.transact(false).unwrap();
        // The first one is most of the table and gets sampled, the other is a small part of it.
        for (id, max_rows) in [(RELATION, ROWS as usize / 8), (RelationId(76), 64)] {
            let lower = Tuple::default().encode_as_key(id);
            let upper = Tuple::default().encode_as_key(id.next());
            let parts = split(&tx, lower.clone(), &upper).unwrap();
            assert!((MIN_PARTS..=MAX_PARTS + 1).contains(&parts.len()));
            assert_eq!(parts[0].0, lower);
            assert_eq!(parts[parts.len() - 1].1, upper);
            assert!(parts.windows(2).all(|p| p[0].1 == p[1].0));
            assert!(parts.iter().all(|(from, to)| from < to));
            let largest = parts
                .iter()
                .map(|(from, to)| tx.range_count(from, to).unwrap())
                .max();
            assert!(largest.unwrap() <= max_rows);
        }
    }

    #[test]
    fn counts_are_exact() {
        let (_tmp, _path, db) = storage();
        let (lower, upper) = range();
        let tx = db.db.transact(false).unwrap();
        assert_eq!(count(&tx, &lower, &upper).unwrap(), ROWS as usize);
        assert_eq!(count(&tx, &key(3), &key(12_345)).unwrap(), 12_342);
        assert_eq!(count(&tx, &key(3), &key(5)).unwrap(), 2);
        assert_eq!(count(&tx, &key(3), &key(3)).unwrap(), 0);
        drop(tx);
        let mut tx = db.db.transact(true).unwrap();
        tx.del(&key(4)).unwrap();
        assert_eq!(count(&tx, &lower, &upper).unwrap(), ROWS as usize - 1);
    }

    #[test]
    fn a_plain_count_does_not_read_the_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let db = new_cozo_sqlite(tmp.path().join("count.sqlite")).unwrap();
        let run = |script: &str| {
            db.run_script(script, Default::default(), ScriptMutability::Mutable)
                .unwrap()
        };
        run("?[a, b] <- [[1, 1]] :create t {a => b}");
        // A second key, which nothing can decode.
        let mut tx = db.db.transact(true).unwrap();
        let (mut key, val) = tx.total_scan().last().unwrap().unwrap();
        key.push(0xEE);
        tx.put(&key, &val).unwrap();
        tx.commit().unwrap();
        drop(tx);
        let count = run("?[count(a)] := *t{a}");
        assert_eq!(count.rows[0][0].get_int(), Some(2));
    }

    #[test]
    fn a_read_lock_ends_when_it_is_dropped() {
        let (_tmp, path, db) = storage();
        let tx = db.db.transact(false).unwrap();
        let other = Connection::open(&path).unwrap();
        let lock = tx.read_lock().unwrap();
        assert!(other.execute("delete from cozo where rowid = 1;").is_err());
        drop(lock);
        other.execute("delete from cozo where rowid = 1;").unwrap();
    }

    #[test]
    fn a_scan_can_be_dropped_early() {
        let (_tmp, _path, db) = storage();
        let tx = db.db.transact(false).unwrap();
        for more in [0, 1, 1000] {
            let mut rows = scan(&tx, all);
            let read = until_helped(&mut rows).len();
            assert_eq!(rows.by_ref().take(more).count(), more);
            assert!(read + more < ROWS as usize);
        }
        drop(tx);
        // No lock is left behind.
        let mut tx = db.db.transact(true).unwrap();
        tx.put(&key(-1), &[]).unwrap();
        tx.commit().unwrap();
    }

    #[test]
    fn an_error_comes_after_the_rows_before_it() {
        let (_tmp, _path, db) = storage();
        let tx = db.db.transact(false).unwrap();
        let mut rows = scan(&tx, |i| match i {
            25_000 => bail!("bad row"),
            _ => Ok(true),
        });
        let good = rows.by_ref().take_while(Result::is_ok).count();
        assert_eq!(good, 25_000);
    }

    #[test]
    fn a_write_transaction_reads_its_own_changes() {
        let (_tmp, _path, db) = storage();
        let mut tx = db.db.transact(true).unwrap();
        tx.put(&key(ROWS), &[]).unwrap();
        tx.del(&key(0)).unwrap();
        let mut rows = scan(&tx, all);
        let ids: Vec<_> = rows.by_ref().map(id).collect();
        assert!(rows.helped.is_none());
        assert_eq!(ids, (1..=ROWS).collect::<Vec<_>>());
    }

    #[test]
    fn a_wal_file_is_read_by_one_connection() {
        let (_tmp, path, db) = storage();
        drop(db);
        let conn = Connection::open(&path).unwrap();
        conn.execute("pragma journal_mode=wal;").unwrap();
        let db = new_cozo_sqlite(&path).unwrap();
        let tx = db.db.transact(false).unwrap();
        let mut rows = scan(&tx, all);
        assert_eq!(rows.by_ref().count(), ROWS as usize);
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
    fn a_waiting_writer_neither_blocks_nor_changes_the_scan() {
        let (_tmp, path, db) = storage();
        for helped_first in [false, true] {
            let tx = db.db.transact(false).unwrap();
            let mut rows = scan(&tx, all);
            let mut ids = if helped_first {
                until_helped(&mut rows)
            } else {
                vec![id(rows.next().unwrap())]
            };
            let start = Instant::now();
            let writer = commit_elsewhere(&path);
            let waited = start.elapsed();
            ids.extend(rows.by_ref().map(id));
            assert!(start.elapsed() - waited < Duration::from_secs(4));
            assert_eq!(ids, (0..ROWS).collect::<Vec<_>>());
            assert!(!writer.is_finished());
            let (lower, upper) = range();
            assert_eq!(count(&tx, &lower, &upper).unwrap(), ROWS as usize);
            drop(rows);
            writer.join().unwrap();
            assert_eq!(scan(&tx, all).count(), 0);
            drop(tx);

            let mut tx = db.db.transact(true).unwrap();
            for i in 0..ROWS {
                tx.put(&key(i), &[7; 100]).unwrap();
            }
            tx.commit().unwrap();
        }
    }

    #[test]
    fn queries_give_the_same_on_sqlite_as_in_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let sqlite = new_cozo_sqlite(tmp.path().join("same.sqlite")).unwrap();
        let mem = crate::new_cozo_mem().unwrap();
        for script in [
            ":create edge {source: String, target: String, relation: String => weight: Float, note: String}",
            "?[source, target, relation, weight, note] := i in int_range(20000), a = mod(i * 7, 300), b = mod(i * 13, 311),
                source = concat('module::with::a::long::name::', to_string(a)), target = concat('module::with::a::long::name::', to_string(b)),
                relation = if(mod(i, 5) == 0, 'uses', 'calls'), weight = i / 2, note = concat('note ', to_string(i))
                :put edge {source, target, relation => weight, note}",
            ":create num {a: Float, b: String}",
            "?[a, b] <- [[-1e200, 'x'], [-0.0, 'x'], [5.0, 'x'], [6.0, 'y']] :put num {a, b}",
            ":create node {id: String => size: Int}",
            "?[id, size] := *edge{source: id}, size = length(id) :put node {id => size}",
            "?[id, size] <- [['nothing links here', 0]] :put node {id => size}",
        ] {
            sqlite.run_script(script, Default::default(), ScriptMutability::Mutable).unwrap();
            mem.run_script(script, Default::default(), ScriptMutability::Mutable).unwrap();
        }
        for query in [
            "?[count(s)] := *edge{source: s}",
            "?[count(s), count(t)] := *edge{source: s, target: t}",
            "?[count(s)] := *edge{source: s, relation: 'uses'}",
            "?[count(w), sum(w)] := *edge{weight: w}",
            "?[count(s)] := *edge{source: s} ?[count(s)] := *node{id: s}",
            "?[r, count(s)] := *edge{source: s, relation: r}",
            "?[n] := *edge{note: n, relation: 'uses'}",
            "?[t, w] := *edge{target: t, weight: w}, w > 9000.5",
            "?[s, t, r, w, n] := *edge{source: s, target: t, relation: r, weight: w, note: n}",
            "?[s, t] := *edge{source: s, target: t}, *node{id: s}, *node{id: t}",
            "?[count(s)] := *edge{source: s, target: t}, *node{id: t}",
            // Joins on a column that is not the first go through a different path.
            "?[count(s)] := *node{id: s}, *edge{target: s}",
            "?[count(s)] := *node{id: s, size: z}, *edge{source: s, target: t}, *node{id: t, size: z}",
            "?[s, count(n)] := *node{id: s}, *edge{source: s, note: n}",
            "?[count(s)] := *edge{source: s, relation: 'uses', note: n}, n != 'note 5'",
            "?[s, z] := *edge{source: s, target: t, relation: 'uses'}, *node{id: t, size: z}",
            "?[s] := *node{id: s}, not *edge{target: s}",
            "a[x] <- [['module::with::a::long::name::1'], ['module::with::a::long::name::2']] ?[s, t] := *edge{source: s, target: t}, a[s], a[t]",
            "s[x] <- [['module::with::a::long::name::1']] a[x] := s[x] a[y] := a[x], *edge{source: x, target: y, relation: 'uses'} ?[x] := a[x]",
            "?[s, t] := *edge{source: s, target: t} :limit 5 :offset 7000",
            "?[t, s] := *edge{source: s, target: t, relation: 'uses'} :limit 5",
            "?[a] := *num{a, b: 'x'}, a > -1e300",
            "?[a] := *num{a, b: 'x'}, a >= 0",
            // Conditions on the first key column narrow the range.
            "?[s, t] := *edge{source: s, target: t}, s > 'module::with::a::long::name::4', s <= 'module::with::a::long::name::50'",
            "?[count(t)] := *edge{source: s, target: t, relation: 'uses'}, s >= 'module::with::a::long::name::4'",
        ] {
            let run = |res: Result<crate::NamedRows>| res.map(|r| r.rows).unwrap_or_else(|e| panic!("{query}: {e:?}"));
            let expected = run(mem.run_script(query, Default::default(), ScriptMutability::Immutable));
            assert!(!expected.is_empty(), "{query}");
            for mutability in [ScriptMutability::Immutable, ScriptMutability::Mutable] {
                assert_eq!(run(sqlite.run_script(query, Default::default(), mutability)), expected, "{query}");
            }
        }
    }

    #[test]
    fn exact_vector_search_gives_the_same_on_sqlite_as_in_memory() {
        const DIM: usize = 768;
        let tmp = tempfile::tempdir().unwrap();
        let sqlite = new_cozo_sqlite(tmp.path().join("vec.sqlite")).unwrap();
        let mem = crate::new_cozo_mem().unwrap();
        // Each vector comes ten times, so that many rows are at the same distance.
        let vector = |i: usize| {
            let at = |d: usize| DataValue::from(((i % 70 * 31 + d * 17) % 101) as f64 / 101.);
            DataValue::List(Box::new((0..DIM).map(at).collect()))
        };
        let rows = (0..700)
            .map(|i| DataValue::List(Box::new(vec![DataValue::from(i as i64), vector(i)])))
            .collect();
        let rows = DataValue::List(Box::new(rows));
        let rows = std::collections::BTreeMap::from([("rows".to_string(), rows)]);
        for (script, params) in [
            (format!(":create v {{id: Int => e: <F32; {DIM}>}}"), Default::default()),
            ("?[id, e] <- $rows :put v {id => e}".to_string(), rows),
            (format!("::hnsw create v:i {{dim: {DIM}, fields: [e], distance: L2, m: 4, ef_construction: 8}}"), Default::default()),
        ] {
            sqlite.run_script(&script, params.clone(), ScriptMutability::Mutable).unwrap();
            mem.run_script(&script, params, ScriptMutability::Mutable).unwrap();
        }
        for options in [
            "k: 1",
            "k: 25",
            "k: 25, filter: id > 300 && mod(id, 3) == 0",
            "k: 700, radius: 80.0",
            "k: 700",
        ] {
            for of in [0, 33] {
                let query = format!("q[q] := q = vec($of) ?[d, id] := q[q], ~v:i{{id | query: q, {options}, ef: 100, bind_distance: d}}");
                let run = |res: Result<crate::NamedRows>| {
                    res.map(|r| r.rows)
                        .unwrap_or_else(|e| panic!("{query}: {e:?}"))
                };
                let params = std::collections::BTreeMap::from([("of".to_string(), vector(of))]);
                let expected =
                    run(mem.run_script(&query, params.clone(), ScriptMutability::Immutable));
                assert!(!expected.is_empty(), "{query}");
                let found = run(sqlite.run_script(&query, params, ScriptMutability::Immutable));
                assert_eq!(found, expected, "{query}");
            }
        }
    }
}
