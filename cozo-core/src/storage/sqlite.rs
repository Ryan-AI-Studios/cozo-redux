/*
 * Copyright 2022, The Cozo Project Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

use std::iter;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use ::sqlite::Connection;
use crossbeam::sync::{ShardedLock, ShardedLockReadGuard, ShardedLockWriteGuard};
use either::{Either, Left, Right};
use miette::{miette, IntoDiagnostic, Result};
use sqlite::{ConnectionThreadSafe, State, Statement};

use crate::data::tuple::{check_key_for_validity, Tuple, TupleIter};
use crate::data::value::ValidityTs;
use crate::runtime::relation::{decode_tuple_from_kv, extend_tuple_from_v};
use crate::storage::sqlite_join::LookupJoin;
use crate::storage::sqlite_scan::{self, MappedScan};
use crate::storage::{ReadLock, RowLookupFactory, RowMapperFactory, Storage, StoreTx};
use crate::utils::swap_option_result;

/// How long a connection waits for a lock held by another process (or by another `Db` on the
/// same file) before the operation fails with "database is locked".
pub(super) const BUSY_TIMEOUT_MS: usize = 5_000;

/// How much of the file is read through a memory map instead of one system call per page. SQLite
/// lowers this to its own limit, and reads anything beyond as usual. Writes, locks and the
/// journal are not affected.
#[cfg(target_pointer_width = "64")]
const MMAP_BYTES: u64 = 2 << 30;

/// Every connection must be opened here, so that none is left without the busy timeout.
fn open_connection(path: &Path) -> Result<ConnectionThreadSafe> {
    let mut conn = Connection::open_thread_safe(path).into_diagnostic()?;
    conn.set_busy_timeout(BUSY_TIMEOUT_MS).into_diagnostic()?;
    #[cfg(target_pointer_width = "64")]
    conn.execute(format!("pragma mmap_size={MMAP_BYTES};"))
        .into_diagnostic()?;
    Ok(conn)
}

/// The Sqlite storage engine
#[derive(Clone)]
pub struct SqliteStorage {
    lock: Arc<ShardedLock<()>>,
    name: PathBuf,
    pool: Arc<Mutex<Vec<ConnectionThreadSafe>>>,
}

impl SqliteStorage {
    pub(super) fn take_connection(&self) -> Result<ConnectionThreadSafe> {
        let idle = self.pool.lock().unwrap().pop();
        match idle {
            None => open_connection(&self.name),
            Some(conn) => Ok(conn),
        }
    }

    pub(super) fn return_connection(&self, conn: ConnectionThreadSafe) {
        self.pool.lock().unwrap().push(conn);
    }
}

/// Create a sqlite backed database.
/// Supports concurrent readers but only a single writer.
///
/// You must provide a disk-based path: `:memory:` is not OK.
/// If you want a pure memory storage, use [`new_cozo_mem`](crate::new_cozo_mem).
///
/// If another process holds a conflicting lock on the file, operations wait for up to five
/// seconds and then return an error.
pub fn new_cozo_sqlite(path: impl AsRef<Path>) -> Result<crate::Db<SqliteStorage>> {
    if path.as_ref().to_str() == Some("") {
        bail!("empty path for sqlite storage")
    }
    let conn = open_connection(path.as_ref())?;
    let query = r#"
        create table if not exists cozo
        (
            k BLOB primary key,
            v BLOB
        );
    "#;
    let mut statement = conn.prepare(query).into_diagnostic()?;
    while statement.next().into_diagnostic()? != State::Done {}

    let ret = crate::Db::new(SqliteStorage {
        lock: Default::default(),
        name: PathBuf::from(path.as_ref()),
        pool: Default::default(),
    })?;

    ret.initialize()?;
    Ok(ret)
}

impl<'s> Storage<'s> for SqliteStorage {
    type Tx = SqliteTx<'s>;

    fn transact(&'s self, write: bool) -> Result<Self::Tx> {
        let conn = self.take_connection()?;
        let lock = if write {
            Right(self.lock.write().unwrap())
        } else {
            Left(self.lock.read().unwrap())
        };
        if write {
            // Take the write lock up front. With a deferred `begin`, a transaction that reads
            // before it writes has to upgrade its lock, and SQLite fails such an upgrade
            // at once instead of honouring the busy timeout.
            let mut stmt = conn.prepare("begin immediate;").into_diagnostic()?;
            while stmt.next().into_diagnostic()? != State::Done {}
        }
        Ok(SqliteTx {
            lock,
            storage: self,
            conn: Some(conn),
            stmts: [
                Mutex::new(None),
                Mutex::new(None),
                Mutex::new(None),
                Mutex::new(None),
            ],
            range_stmts: Default::default(),
            has_helped_join: AtomicBool::new(false),
            committed: false,
        })
    }

    fn batch_put<'a>(
        &'a self,
        data: Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + 'a>,
    ) -> Result<()> {
        let mut tx = self.transact(true)?;
        for result in data {
            let (key, val) = result?;
            tx.put(&key, &val)?;
        }
        tx.commit()?;
        Ok(())
    }

    fn range_compact(&'_ self, _lower: &[u8], _upper: &[u8]) -> Result<()> {
        let mut pool = self.pool.lock().unwrap();
        while pool.pop().is_some() {}
        Ok(())
    }

    fn storage_kind(&self) -> &'static str {
        "sqlite"
    }
}

pub struct SqliteTx<'a> {
    lock: Either<ShardedLockReadGuard<'a, ()>, ShardedLockWriteGuard<'a, ()>>,
    storage: &'a SqliteStorage,
    conn: Option<ConnectionThreadSafe>,
    stmts: [Mutex<Option<Statement<'a>>>; N_CACHED_QUERIES],
    /// Prepared `RANGE_QUERY` and `KEY_RANGE_QUERY` statements that no scan is using at the
    /// moment.
    range_stmts: [Mutex<Vec<Statement<'a>>>; 2],
    /// Only one join at a time is read by several connections.
    has_helped_join: AtomicBool,
    committed: bool,
}

unsafe impl Sync for SqliteTx<'_> {}

const N_QUERIES: usize = 8;
const N_CACHED_QUERIES: usize = 4;
pub(super) const QUERIES: [&str; N_QUERIES] = [
    "select v from cozo where k = ?;",
    "insert into cozo(k, v) values (?, ?) on conflict(k) do update set v=excluded.v;",
    "delete from cozo where k = ?;",
    "select 1 from cozo where k = ?;",
    "select k, v from cozo where k >= ? and k < ? order by k;",
    "select k, v from cozo where k >= ? and k < ? order by k limit 1;",
    "select count(*) from cozo where k >= ? and k < ?;",
    // The index on `k` alone answers this, so it does not touch the rows.
    "select k from cozo where k >= ? and k < ? order by k;",
];

const GET_QUERY: usize = 0;
const PUT_QUERY: usize = 1;
const DEL_QUERY: usize = 2;
const EXISTS_QUERY: usize = 3;
const RANGE_QUERY: usize = 4;
const SKIP_RANGE_QUERY: usize = 5;
pub(super) const COUNT_RANGE_QUERY: usize = 6;
pub(super) const KEY_RANGE_QUERY: usize = 7;

impl Drop for SqliteTx<'_> {
    fn drop(&mut self) {
        if let Right(ShardedLockWriteGuard { .. }) = self.lock {
            if !self.committed {
                let query = r#"rollback;"#;
                let _ = self.conn.as_ref().unwrap().execute(query);
            }
        }
        let conn = self.conn.take().unwrap();
        self.storage.return_connection(conn);
    }
}

impl<'s> SqliteTx<'s> {
    pub(super) fn storage(&self) -> &SqliteStorage {
        self.storage
    }

    pub(super) fn has_helped_join(&self) -> &AtomicBool {
        &self.has_helped_join
    }

    pub(super) fn is_write(&self) -> bool {
        self.lock.is_right()
    }

    pub(super) fn prepare(&self, query: &str) -> Result<Statement<'_>> {
        self.conn.as_ref().unwrap().prepare(query).into_diagnostic()
    }

    fn prepare_range(&self, query: &str, lower: &[u8], upper: &[u8]) -> Result<Statement<'_>> {
        let mut statement = self.prepare(query)?;
        statement.bind((1, lower)).into_diagnostic()?;
        statement.bind((2, upper)).into_diagnostic()?;
        Ok(statement)
    }

    fn range_iter<'a>(&'a self, lower: &[u8], upper: &[u8]) -> Result<RangeStmt<'a, 's>>
    where
        's: 'a,
    {
        self.range_stmt(RANGE_QUERY, lower, upper)
    }

    /// `query` is `RANGE_QUERY` or `KEY_RANGE_QUERY`.
    pub(super) fn range_stmt<'a>(
        &'a self,
        query: usize,
        lower: &[u8],
        upper: &[u8],
    ) -> Result<RangeStmt<'a, 's>>
    where
        's: 'a,
    {
        // Several scans can be open at the same time, so each one takes a statement for itself.
        let pool = &self.range_stmts[(query == KEY_RANGE_QUERY) as usize];
        let idle = pool.lock().unwrap().pop();
        let stmt = match idle {
            Some(stmt) => stmt,
            None => {
                let stmt = self.prepare(QUERIES[query])?;
                // SAFETY: as in `ensure_stmt`.
                unsafe { std::mem::transmute::<Statement<'_>, Statement<'_>>(stmt) }
            }
        };
        let mut ret = RangeStmt {
            stmt: Some(stmt),
            query,
            idle: pool,
        };
        let stmt = ret.stmt()?;
        stmt.bind((1, lower)).into_diagnostic()?;
        stmt.bind((2, upper)).into_diagnostic()?;
        Ok(ret)
    }

    fn ensure_stmt(&self, idx: usize) -> Result<()> {
        let mut stmt = self.stmts[idx].lock().unwrap();
        if stmt.is_none() {
            let prepared = self.prepare(QUERIES[idx])?;

            // Casting away the lifetime!
            // This is OK because we are abiding by the contract of the underlying C pointer,
            // as required by Sqlite's implementation
            let prepared = unsafe {
                std::mem::transmute::<sqlite::Statement<'_>, sqlite::Statement<'_>>(prepared)
            };

            *stmt = Some(prepared)
        }
        Ok(())
    }
}

impl<'s> StoreTx<'s> for SqliteTx<'s> {
    fn get(&self, key: &[u8], _for_update: bool) -> Result<Option<Vec<u8>>> {
        self.ensure_stmt(GET_QUERY)?;
        let mut statement = self.stmts[GET_QUERY].lock().unwrap();
        let statement = statement.as_mut().unwrap();
        statement.reset().into_diagnostic()?;

        statement.bind((1, key)).into_diagnostic()?;
        Ok(match statement.next().into_diagnostic()? {
            State::Row => {
                let res = statement.read::<Vec<u8>, _>(0).into_diagnostic()?;
                Some(res)
            }
            State::Done => None,
        })
    }

    fn put(&mut self, key: &[u8], val: &[u8]) -> Result<()> {
        self.par_put(key, val)
    }

    fn supports_par_put(&self) -> bool {
        true
    }

    fn is_concurrent_read_safe(&self) -> bool {
        false
    }

    fn par_put(&self, key: &[u8], val: &[u8]) -> Result<()> {
        self.ensure_stmt(PUT_QUERY)?;
        let mut statement = self.stmts[PUT_QUERY].lock().unwrap();
        let statement = statement.as_mut().unwrap();
        statement.reset().into_diagnostic()?;

        statement.bind((1, key)).into_diagnostic()?;
        statement.bind((2, val)).into_diagnostic()?;
        while statement.next().into_diagnostic()? != State::Done {}
        Ok(())
    }

    fn del(&mut self, key: &[u8]) -> Result<()> {
        self.par_del(key)
    }

    fn par_del(&self, key: &[u8]) -> Result<()> {
        self.ensure_stmt(DEL_QUERY)?;
        let mut statement = self.stmts[DEL_QUERY].lock().unwrap();
        let statement = statement.as_mut().unwrap();
        statement.reset().into_diagnostic()?;

        statement.bind((1, key)).into_diagnostic()?;
        while statement.next().into_diagnostic()? != State::Done {}

        Ok(())
    }

    fn del_range_from_persisted(&mut self, lower: &[u8], upper: &[u8]) -> Result<()> {
        let query = r#"
                delete from cozo where k >= ? and k < ?;
            "#;
        let mut statement = self.prepare_range(query, lower, upper)?;
        while statement.next().into_diagnostic()? != State::Done {}
        Ok(())
    }

    fn exists(&self, key: &[u8], _for_update: bool) -> Result<bool> {
        self.ensure_stmt(EXISTS_QUERY)?;
        let mut statement = self.stmts[EXISTS_QUERY].lock().unwrap();
        let statement = statement.as_mut().unwrap();
        statement.reset().into_diagnostic()?;

        statement.bind((1, key)).into_diagnostic()?;
        Ok(match statement.next().into_diagnostic()? {
            State::Row => true,
            State::Done => false,
        })
    }

    fn commit(&mut self) -> Result<()> {
        if let Right(ShardedLockWriteGuard { .. }) = self.lock {
            if !self.committed {
                let query = r#"commit;"#;
                let mut statement = self.prepare(query)?;
                while statement.next().into_diagnostic()? != State::Done {}
                drop(statement);
                self.committed = true;
            } else {
                bail!("multiple commits")
            }
        }
        Ok(())
    }

    fn range_scan_tuple<'a>(
        &'a self,
        lower: &[u8],
        upper: &[u8],
    ) -> Box<dyn Iterator<Item = Result<Tuple>> + 'a>
    where
        's: 'a,
    {
        match self.range_iter(lower, upper) {
            Ok(statement) => Box::new(RangeIter(statement)),
            Err(err) => Box::new(iter::once(Err(err))),
        }
    }

    fn range_scan_map<'a>(
        &'a self,
        lower: &[u8],
        upper: &[u8],
        needs_values: bool,
        mappers: RowMapperFactory,
    ) -> Option<Box<dyn Iterator<Item = Result<Tuple>> + 'a>>
    where
        's: 'a,
    {
        let query = if needs_values {
            RANGE_QUERY
        } else {
            KEY_RANGE_QUERY
        };
        Some(match MappedScan::new(self, lower, upper, query, mappers) {
            Ok(scan) => Box::new(scan),
            Err(err) => Box::new(iter::once(Err(err))),
        })
    }

    fn lookup_join<'a>(
        &'a self,
        left: TupleIter<'a>,
        needs_values: bool,
        lookups: RowLookupFactory,
    ) -> std::result::Result<TupleIter<'a>, TupleIter<'a>>
    where
        's: 'a,
    {
        let query = if needs_values {
            RANGE_QUERY
        } else {
            KEY_RANGE_QUERY
        };
        Ok(Box::new(LookupJoin::new(self, left, query, lookups)))
    }

    fn read_lock<'a>(&'a self) -> Option<Box<dyn ReadLock + 'a>>
    where
        's: 'a,
    {
        // Without it, Sqlite locks the file and looks for a journal at each read, which takes far
        // longer than finding a row. An open statement holds the lock, whatever it reads.
        let mut stmt = self.range_stmt(KEY_RANGE_QUERY, &[], &[u8::MAX]).ok()?;
        stmt.next_row(|_, _| Ok(())).ok()??;
        Some(Box::new(stmt))
    }

    fn end_reads(&self) {
        if self.is_write() {
            return;
        }
        // A statement that has found a row keeps the shared lock until its next use, and the
        // lookup of a relation at the start of a query is one.
        for idx in [GET_QUERY, EXISTS_QUERY] {
            if let Some(stmt) = self.stmts[idx].lock().unwrap().as_mut() {
                // Fails only with the error of its last step, which has been reported.
                let _ = stmt.reset();
            }
        }
    }

    fn range_skip_scan_tuple<'a>(
        &'a self,
        lower: &[u8],
        upper: &[u8],
        valid_at: ValidityTs,
    ) -> Box<dyn Iterator<Item = Result<Tuple>> + 'a> {
        match self.prepare(QUERIES[SKIP_RANGE_QUERY]) {
            Ok(stmt) => Box::new(SkipIter {
                stmt,
                valid_at,
                next_bound: lower.to_vec(),
                upper_bound: upper.to_vec(),
            }),
            Err(err) => Box::new(iter::once(Err(err))),
        }
    }

    fn range_scan<'a>(
        &'a self,
        lower: &[u8],
        upper: &[u8],
    ) -> Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + 'a>
    where
        's: 'a,
    {
        match self.range_iter(lower, upper) {
            Ok(statement) => Box::new(RawRangeIter(statement)),
            Err(err) => Box::new(iter::once(Err(err))),
        }
    }

    fn range_count<'a>(&'a self, lower: &[u8], upper: &[u8]) -> Result<usize>
    where
        's: 'a,
    {
        sqlite_scan::count(self, lower, upper)
    }

    fn total_scan<'a>(&'a self) -> Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + 'a>
    where
        's: 'a,
    {
        match self.prepare("select k, v from cozo order by k;") {
            Ok(statement) => Box::new(RawIter(statement)),
            Err(err) => Box::new(iter::once(Err(err))),
        }
    }
}

impl ReadLock for RangeStmt<'_, '_> {}

/// A range statement on loan from [`SqliteTx::range_stmts`].
pub(super) struct RangeStmt<'l, 's> {
    stmt: Option<Statement<'s>>,
    query: usize,
    idle: &'l Mutex<Vec<Statement<'s>>>,
}

impl<'s> RangeStmt<'_, 's> {
    fn stmt(&mut self) -> Result<&mut Statement<'s>> {
        self.stmt
            .as_mut()
            .ok_or_else(|| miette!("range statement was already returned"))
    }

    /// The key and the value of the current row. The value is empty if `query` does not read it.
    pub(super) fn read_row(stmt: &Statement<'_>, query: usize) -> Result<(Vec<u8>, Vec<u8>)> {
        let k = stmt.read::<Vec<u8>, _>(0).into_diagnostic()?;
        let v = if query == KEY_RANGE_QUERY {
            vec![]
        } else {
            stmt.read::<Vec<u8>, _>(1).into_diagnostic()?
        };
        Ok((k, v))
    }

    fn next_raw(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        let query = self.query;
        let stmt = self.stmt()?;
        match stmt.next().into_diagnostic()? {
            State::Done => Ok(None),
            State::Row => Self::read_row(stmt, query).map(Some),
        }
    }

    /// Calls `f` with the key and the value of the next row.
    pub(super) fn next_row<T>(
        &mut self,
        f: impl FnOnce(&[u8], &[u8]) -> Result<T>,
    ) -> Result<Option<T>> {
        self.next_raw()?.map(|(k, v)| f(&k, &v)).transpose()
    }
}

impl Drop for RangeStmt<'_, '_> {
    fn drop(&mut self) {
        if let Some(mut stmt) = self.stmt.take() {
            // The reset also ends the read that the statement had open.
            if stmt.reset().is_ok() {
                if let Ok(mut idle) = self.idle.lock() {
                    idle.push(stmt);
                }
            }
        }
    }
}

struct RangeIter<'l, 's>(RangeStmt<'l, 's>);

impl Iterator for RangeIter<'_, '_> {
    type Item = Result<Tuple>;

    fn next(&mut self) -> Option<Self::Item> {
        swap_option_result(self.0.next_row(|k, v| decode_tuple_from_kv(k, v, None)))
    }
}

struct RawRangeIter<'l, 's>(RangeStmt<'l, 's>);

impl Iterator for RawRangeIter<'_, '_> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        swap_option_result(self.0.next_raw())
    }
}

struct RawIter<'l>(Statement<'l>);

impl<'l> Iterator for RawIter<'l> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.0.next() {
            Ok(State::Done) => None,
            Ok(State::Row) => {
                let k = self.0.read::<Vec<u8>, _>(0).unwrap();
                let v = self.0.read::<Vec<u8>, _>(1).unwrap();
                Some(Ok((k, v)))
            }
            Err(err) => Some(Err(miette!(err))),
        }
    }
}

struct SkipIter<'l> {
    stmt: Statement<'l>,
    valid_at: ValidityTs,
    next_bound: Vec<u8>,
    upper_bound: Vec<u8>,
}

impl<'l> SkipIter<'l> {
    fn next_inner(&mut self) -> Result<Option<Tuple>> {
        loop {
            self.stmt.reset().into_diagnostic()?;
            self.stmt.bind((1, &self.next_bound as &[u8])).unwrap();
            self.stmt.bind((2, &self.upper_bound as &[u8])).unwrap();

            match self.stmt.next().into_diagnostic()? {
                State::Done => return Ok(None),
                State::Row => {
                    let k = self.stmt.read::<Vec<u8>, _>(0).unwrap();
                    let (ret, nxt_bound) = check_key_for_validity(&k, self.valid_at, None);
                    self.next_bound = nxt_bound;
                    if let Some(mut tup) = ret {
                        let v = self.stmt.read::<Vec<u8>, _>(1).unwrap();
                        extend_tuple_from_v(&mut tup, &v)?;
                        return Ok(Some(tup));
                    }
                }
            }
        }
    }
}

impl<'l> Iterator for SkipIter<'l> {
    type Item = Result<Tuple>;

    fn next(&mut self) -> Option<Self::Item> {
        swap_option_result(self.next_inner())
    }
}

#[cfg(test)]
mod concurrent_read_flag_tests {
    use super::*;

    #[test]
    fn sqlite_is_not_concurrent_read_safe() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("concurrent-read-flag.sqlite");
        let db = new_cozo_sqlite(&path).unwrap();
        let reader = db.db.transact(false).unwrap();
        assert!(!reader.is_concurrent_read_safe());
        drop(reader);
        let writer = db.db.transact(true).unwrap();
        assert!(!writer.is_concurrent_read_safe());
    }
}

#[cfg(test)]
mod busy_tests {
    use std::path::PathBuf;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::{DataValue, ScriptMutability};

    /// Two `Db` instances on one file share no in-process lock, so they contend through
    /// SQLite's file locks exactly as two processes do.
    fn db_with_rows() -> (tempfile::TempDir, PathBuf, crate::Db<SqliteStorage>) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("busy.sqlite");
        let db = new_cozo_sqlite(&path).unwrap();
        run(&db, ":create t {k: Int}").unwrap();
        run(&db, "?[k] <- [[1]] :put t {k}").unwrap();
        (tmp, path, db)
    }

    fn run(db: &crate::Db<SqliteStorage>, script: &str) -> Result<crate::NamedRows> {
        db.run_script(script, Default::default(), ScriptMutability::Mutable)
    }

    fn lock(path: &Path, begin: &str) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute(begin).unwrap();
        conn
    }

    fn assert_locked<T>(res: Result<T>) {
        let msg = match res {
            Ok(_) => panic!("expected a busy error"),
            Err(err) => format!("{err:?}"),
        };
        assert!(msg.contains("locked"), "unexpected error: {msg}");
    }

    #[test]
    fn write_waits_for_lock_released_in_time() {
        let (_tmp, path, db) = db_with_rows();
        let other = lock(&path, "begin immediate;");
        let holder = thread::spawn(move || {
            thread::sleep(Duration::from_millis(500));
            other.execute("commit;").unwrap();
        });
        run(&db, "?[k] <- [[2]] :put t {k}").unwrap();
        holder.join().unwrap();
        let rows = run(&db, "?[count(k)] := *t{k}").unwrap().rows;
        assert_eq!(rows[0][0], DataValue::from(2));
    }

    #[test]
    fn concurrent_read_modify_write_loses_nothing() {
        let (_tmp, path, db) = db_with_rows();
        run(&db, ":create c {id: Int => n: Int}").unwrap();
        run(&db, "?[id, n] <- [[0, 0]] :put c {id => n}").unwrap();
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let db = new_cozo_sqlite(&path).unwrap();
                thread::spawn(move || {
                    for _ in 0..10 {
                        run(&db, "?[id, n] := *c{id, n: m}, n = m + 1 :put c {id => n}").unwrap();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        let rows = run(&db, "?[n] := *c{n}").unwrap().rows;
        assert_eq!(rows[0][0], DataValue::from(20));
    }

    /// Relation ids prefix the keys of a relation, so two relations with one id share rows.
    #[test]
    fn relations_created_by_two_instances_stay_separate() {
        let (_tmp, path, a) = db_with_rows();
        let b = new_cozo_sqlite(&path).unwrap();
        run(&a, ":create from_a {k: Int}").unwrap();
        run(&b, ":create from_b {k: Int}").unwrap();
        run(&a, "?[k] <- [[10]] :put from_a {k}").unwrap();
        run(&b, "?[k] <- [[20]] :put from_b {k}").unwrap();
        let rows = run(&a, "?[k] := *from_a{k}").unwrap().rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0], DataValue::from(10));
    }

    #[test]
    fn write_gives_up_with_an_error_when_lock_is_held() {
        let (_tmp, path, db) = db_with_rows();
        let other = lock(&path, "begin immediate;");
        let start = Instant::now();
        assert_locked(run(&db, "?[k] <- [[2]] :put t {k}"));
        assert!(start.elapsed() >= Duration::from_secs(4));
        assert!(start.elapsed() < Duration::from_secs(30));

        // The failed write must leave the instance usable.
        other.execute("rollback;").unwrap();
        run(&db, "?[k] <- [[2]] :put t {k}").unwrap();
    }

    #[test]
    fn read_and_open_error_instead_of_panicking_under_exclusive_lock() {
        let (_tmp, path, db) = db_with_rows();
        let _other = lock(&path, "begin exclusive;");
        let open = thread::spawn(move || new_cozo_sqlite(path).map(|_| ()));
        assert_locked(db.run_script(
            "?[k] := *t{k}",
            Default::default(),
            ScriptMutability::Immutable,
        ));
        assert_locked(open.join().unwrap());
    }

    #[test]
    fn open_and_read_do_not_wait_for_another_writer() {
        let (_tmp, path, _db) = db_with_rows();
        let _other = lock(&path, "begin immediate;");
        let start = Instant::now();
        let db = new_cozo_sqlite(&path).unwrap();
        let rows = run(&db, "?[k] := *t{k}").unwrap().rows;
        assert_eq!(rows.len(), 1);
        assert!(start.elapsed() < Duration::from_secs(4));
    }
}
