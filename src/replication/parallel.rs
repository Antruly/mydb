//! Conservative conflict-free waves. SQL remains the only reader and
//! scheduler; workers own their transaction through rollback or ordered
//! commit. Never reorder receipts, visible SCNs, GTIDs or relay cursors.
use super::*;
use crate::engine::executor::mem_budget::ControlledMemoryCharge;
use crate::storage::{
    IndexKey, MdlDuration, MdlLockType, MdlObjectKey, MdlRequest, TriggerEventSchema,
};
use std::sync::atomic::AtomicUsize;

const MAX_WORKERS: usize = 16;
const MAX_KEYS: usize = 16384;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

struct Slots(usize);
impl Slots {
    fn reserve(n: usize) -> Option<Self> {
        let limit = thread::available_parallelism()
            .map_or(1, usize::from)
            .min(MAX_WORKERS);
        ACTIVE
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                (cur + n <= limit).then_some(cur + n)
            })
            .ok()
            .map(|_| Self(n))
    }
}
impl Drop for Slots {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(self.0, Ordering::Release);
    }
}
pub(crate) fn configured_workers() -> usize {
    env_parse("WB_REPL_APPLY_WORKERS", 1usize).clamp(1, MAX_WORKERS)
}

struct Locks<'a>(&'a Database, u64);
impl Drop for Locks<'_> {
    fn drop(&mut self) {
        self.0.release_mdl_owner(self.1)
    }
}

type Key = (u64, u64, IndexKey);
fn relation(op: &RelayOp) -> Option<(String, String)> {
    match op {
        RelayOp::RowsWithForeignKeyChecks { op, .. } => relation(op),
        RelayOp::WriteRows {
            database, table, ..
        }
        | RelayOp::UpdateRows {
            database, table, ..
        }
        | RelayOp::DeleteRows {
            database, table, ..
        } => Some((database.clone(), table.clone())),
        RelayOp::RawRows { fde, table_map, .. } => {
            use mysql_common::{
                binlog::{events::*, BinlogCtx, BinlogEvent},
                io::ParseBuf,
                proto::MyDeserialize,
            };
            let default_fde = FormatDescriptionEvent::new(BinlogVersion::Version4);
            let fde = FormatDescriptionEvent::deserialize(
                BinlogCtx::new(
                    fde.len(),
                    &default_fde,
                    FormatDescriptionEvent::EVENT_TYPE as u8,
                ),
                &mut ParseBuf(fde),
            )
            .ok()?;
            let map = TableMapEvent::deserialize(
                BinlogCtx::new(table_map.len(), &fde, TableMapEvent::EVENT_TYPE as u8),
                &mut ParseBuf(table_map),
            )
            .ok()?;
            Some((
                map.database_name().into_owned(),
                map.table_name().into_owned(),
            ))
        }
        _ => None,
    }
}

fn eligible(db: &Database, schema: &TableSchema, name: &str) -> bool {
    !schema.system
        && schema.pending_primary_key.is_none()
        && schema.partitioning.is_none()
        && schema.foreign_keys.is_empty()
        && schema.fk_referenced_by.is_empty()
        && !schema.columns.iter().any(|c| c.generated_expr.is_some())
        && schema.indexes.iter().any(|i| i.primary)
        && !schema.indexes.iter().any(|i| {
            i.predicate.is_some() || i.has_expression_parts() || i.has_multi_valued_parts()
        })
        && ![
            TriggerEventSchema::Insert,
            TriggerEventSchema::Update,
            TriggerEventSchema::Delete,
        ]
        .into_iter()
        .any(|e| db.table_has_trigger_event(name, e))
}

// Use storage's key encoding, including collation, prefix and direction.
// Nulls in a unique index may produce extra conflicts, which are harmless.
fn add_keys(
    op: &RelayOp,
    schemas: &HashMap<String, Arc<TableSchema>>,
    keys: &mut HashMap<Key, usize>,
    index: usize,
    charge: &mut ControlledMemoryCharge,
) -> Result<bool, QueryError> {
    if let RelayOp::RowsWithForeignKeyChecks { op, .. } = op {
        return add_keys(op, schemas, keys, index, charge);
    }
    let Some((database, table)) = relation(op) else {
        return Ok(false);
    };
    let Some(schema) = schemas.get(&crate::storage::table_key(&database, &table)) else {
        return Ok(false);
    };
    let mut add = |row: &[Value]| -> Result<bool, QueryError> {
        if row.len() != schema.columns.len() {
            return Ok(false);
        }
        for ix in schema.indexes.iter().filter(|ix| ix.primary || ix.unique) {
            if keys.len() >= MAX_KEYS {
                return Ok(false);
            }
            let key = schema.stored_index_key(ix, row)?;
            if charge
                .try_grow_recoverable(std::mem::size_of::<Key>() * 2 + key.0.len() * 128)
                .is_err()
            {
                return Ok(false);
            }
            if let Some(other) = keys.insert((schema.id, ix.index_id, key), index) {
                if other != index {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    };
    match op {
        RelayOp::WriteRows { rows, .. } | RelayOp::DeleteRows { rows, .. } => {
            for row in rows {
                if !add(row)? {
                    return Ok(false);
                }
            }
        }
        RelayOp::UpdateRows { rows, .. } => {
            for row in rows {
                if !add(&row.before)? || !add(&row.after)? {
                    return Ok(false);
                }
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}

struct Task {
    boundary: RelayRecord,
    rows: Vec<RelayRecord>,
    end: u64,
    bytes: u64,
    charge: ControlledMemoryCharge,
}
#[derive(Default)]
pub(super) struct Batch {
    tasks: Vec<Task>,
    bytes: u64,
    pool: Option<Pool>,
    width: usize,
}

impl Batch {
    pub(super) fn push(
        &mut self,
        runner: &ChannelRunner,
        path: &Path,
        mut record: RelayRecord,
        txn: &mut Vec<RelayRecord>,
        end: u64,
        bytes: u64,
        memory: &mut ControlledMemoryCharge,
    ) -> Result<(), ApplyFailure> {
        let policy = &runner.runtime.flush_policy;
        if self.width == 0 {
            self.width = policy
                .workers
                .min(policy.apply_batch_txns as usize)
                .min(thread::available_parallelism().map_or(1, usize::from));
        }
        record.gtid = record
            .gtid
            .or_else(|| txn.iter().find_map(|r| r.gtid.clone()));
        if self.bytes.saturating_add(bytes) > policy.apply_batch_bytes
            || self.tasks.iter().any(|t| t.boundary.gtid == record.gtid)
        {
            self.flush(runner, path)?;
        }
        self.tasks.push(Task {
            boundary: record,
            rows: std::mem::take(txn),
            end,
            bytes,
            charge: std::mem::replace(memory, relay_frame::memory()?),
        });
        self.bytes = self.bytes.saturating_add(bytes);
        if self.tasks.len() >= self.width || self.bytes >= policy.apply_batch_bytes {
            self.flush(runner, path)?;
        }
        Ok(())
    }

    fn serial(tasks: Vec<Task>, runner: &ChannelRunner, path: &Path) -> Result<(), ApplyFailure> {
        for mut task in tasks {
            if runner.sql_should_stop() {
                break;
            }
            let mut pending = Vec::new();
            let mut bytes = 0;
            runner.dispatch_relay_record(
                task.boundary,
                path,
                task.end,
                &mut task.rows,
                &mut pending,
                &mut bytes,
                task.bytes,
            )?;
            runner.flush_pending_relay_commits(path, &mut pending, &mut bytes)?;
        }
        Ok(())
    }

    pub(super) fn flush(
        &mut self,
        runner: &ChannelRunner,
        path: &Path,
    ) -> Result<(), ApplyFailure> {
        if self.tasks.is_empty() {
            return Ok(());
        }
        self.bytes = 0;
        let mut tasks = std::mem::take(&mut self.tasks);
        if tasks.len() < 2
            || apply_is_idempotent()
            || tasks.iter().any(|t| {
                t.rows.is_empty()
                    || t.boundary.gtid.is_none()
                    || recovered_row_boundary_covers(&t.boundary)
            })
        {
            return Self::serial(tasks, runner, path);
        }
        // Reuse the same bounded workers for the entire durable window.
        // Never hold an idle reservation while waiting for the next window.
        if self.pool.is_none() {
            self.pool = Pool::new(runner, self.width);
        }
        let Some(pool) = self
            .pool
            .as_ref()
            .filter(|p| p.workers.len() >= tasks.len())
        else {
            return Self::serial(tasks, runner, path);
        };
        let db = runner.engine.database_for_replication();
        let mut names = std::collections::BTreeSet::new();
        for record in tasks.iter().flat_map(|t| &t.rows) {
            let Some(name) = relation(&record.op) else {
                return Self::serial(tasks, runner, path);
            };
            names.insert(name);
        }
        let locks = Locks(db, crate::storage::mdl::allocate_internal_owner()?);
        db.acquire_mdl(
            locks.1,
            None,
            MdlDuration::Transaction,
            names
                .iter()
                .map(|(db, t)| MdlRequest {
                    key: MdlObjectKey::table(db, t),
                    lock_type: MdlLockType::SharedWrite,
                })
                .collect(),
            "replica parallel apply",
        )
        .map_err(ApplyFailure::before_commit)?;
        let mut schemas = HashMap::new();
        for (database, table) in names {
            let name = crate::storage::table_key(&database, &table);
            let Ok(schema) = db.table(&name) else {
                drop(locks);
                return Self::serial(tasks, runner, path);
            };
            if !eligible(db, &schema, &name) {
                drop(locks);
                return Self::serial(tasks, runner, path);
            }
            schemas.insert(name, schema);
        }
        let mut keys = HashMap::new();
        for (i, task) in tasks.iter_mut().enumerate() {
            if runner.already_executed(task.boundary.gtid.as_deref().unwrap())? {
                drop(locks);
                return Self::serial(tasks, runner, path);
            }
            // Keep the raw records until decoding has succeeded so the
            // serial path can attribute errors after committing its prefix.
            if task
                .charge
                .try_grow_recoverable((task.bytes as usize).saturating_mul(3))
                .is_err()
            {
                drop(locks);
                return Self::serial(tasks, runner, path);
            }
            for record in &mut task.rows {
                if let RelayOp::RawRows {
                    event_type,
                    fde,
                    table_map,
                    rows,
                } = &record.op
                {
                    let Ok(op) = runner.decode_raw_rows(*event_type, fde, table_map, rows) else {
                        drop(locks);
                        return Self::serial(tasks, runner, path);
                    };
                    record.op = op;
                }
                if !add_keys(&record.op, &schemas, &mut keys, i, &mut task.charge).unwrap_or(false)
                {
                    drop(locks);
                    return Self::serial(tasks, runner, path);
                }
            }
        }
        drop(keys);
        let count = tasks.len();
        let gate = crate::storage::capture::logical_apply_gate(db)?;
        let _lease = gate.read_arc();
        let mut claims = Vec::with_capacity(count);
        for t in &tasks {
            let Ok(claim) = GtidClaim::acquire(&runner.data_dir, t.boundary.gtid.as_deref()) else {
                // Attribute contention to its actual transaction, not the
                // first task in the wave.
                drop(claims);
                drop(_lease);
                drop(locks);
                return Self::serial(tasks, runner, path);
            };
            claims.push(claim);
        }
        for t in &tasks {
            if runner.already_executed(t.boundary.gtid.as_deref().unwrap())? {
                drop(claims);
                drop(_lease);
                drop(locks);
                return Self::serial(tasks, runner, path);
            }
        }
        runner.update_status(|s| {
            s.sql_state = "applying relay transaction".into();
            s.parallel_waves += 1;
            s.parallel_width = s.parallel_width.max(count as u64);
        });
        pool.execute(runner, path, tasks)
    }
}

type Outcome = Result<Option<PendingRelayCommit>, ApplyFailure>;
struct Worker {
    send: Option<std::sync::mpsc::SyncSender<(Task, Arc<Turn>)>>,
    result: std::sync::mpsc::Receiver<Outcome>,
    join: Option<JoinHandle<()>>,
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.send.take();
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

struct Pool {
    workers: Vec<Worker>,
    _slots: Slots,
}
impl Pool {
    fn new(runner: &ChannelRunner, width: usize) -> Option<Self> {
        let slots = Slots::reserve(width)?;
        let mut workers = Vec::with_capacity(width);
        for index in 0..width {
            let (send, recv) = std::sync::mpsc::sync_channel::<(Task, Arc<Turn>)>(1);
            let (reply, result) = std::sync::mpsc::sync_channel(1);
            let runner = runner.clone();
            let join = thread::Builder::new()
                .name(format!("relay-apply-{index}"))
                .spawn(move || {
                    let process = runner.engine.session_registry().register_background(
                        "system user".into(),
                        "localhost".into(),
                        None,
                        "Connect",
                        crate::engine::session_registry::ProcessState::ReadingRelayLog,
                        None,
                    );
                    runner.update_status(|status| {
                        status.workers.update(|workers| {
                            let worker = &mut workers[index + 1];
                            worker.running = true;
                            worker.thread_id = process.as_ref().map(|p| p.id());
                        })
                    });
                    while let Ok((mut task, turn)) = recv.recv() {
                        let source_ts = match task.boundary.op {
                            RelayOp::TxnCommit { commit_ts, .. } => commit_ts,
                            _ => 0,
                        };
                        runner.observe_worker_start(
                            index + 1,
                            task.boundary.gtid.as_deref(),
                            source_ts,
                        );
                        let mut out =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                let origin = task.boundary.gtid.clone();
                                crate::binlog::with_apply_origin(origin.as_deref(), || {
                                    task.run(&runner, index, &turn)
                                })
                            }))
                            .unwrap_or_else(|_| {
                                Err(crate::error::catalog::ER_GET_ERRNO
                                    .error("replica worker panicked")
                                    .into())
                            });
                        if let Err(failure) = &mut out {
                            failure.worker = Some(index + 1);
                        }
                        if !matches!(out, Ok(Some(_))) {
                            runner.update_status(|status| {
                                status.workers.update(|workers| {
                                    workers[index + 1].applying.clear();
                                    workers[index + 1].started_us = 0;
                                    workers[index + 1].source_commit_secs = 0;
                                })
                            });
                        }
                        turn.finish(index, out.is_ok());
                        if reply.send(out).is_err() {
                            break;
                        }
                    }
                    runner.update_status(|status| {
                        status.workers.update(|workers| {
                            let worker = &mut workers[index + 1];
                            worker.running = false;
                            worker.thread_id = None;
                            worker.applying.clear();
                            worker.started_us = 0;
                            worker.source_commit_secs = 0;
                        })
                    });
                })
                .ok()?;
            workers.push(Worker {
                send: Some(send),
                result,
                join: Some(join),
            });
        }
        Some(Pool {
            workers,
            _slots: slots,
        })
    }

    fn execute(
        &self,
        runner: &ChannelRunner,
        path: &Path,
        tasks: Vec<Task>,
    ) -> Result<(), ApplyFailure> {
        let order = Arc::new(Turn::default());
        let mut sent = 0;
        let mut failure = None;
        // A successful handoff measures dispatch, not completion of apply.
        // Never hold an observation or status lock across a blocking send.
        let observations = runner.runtime.status.lock().ok().map(|s| s.workers.clone());
        for (worker, task) in self.workers.iter().zip(tasks) {
            if let Some(obs) = &observations {
                let commit = match &task.boundary.op {
                    RelayOp::TxnCommit { commit_ts, .. } => *commit_ts,
                    _ => 0,
                };
                obs.dispatch_start(task.boundary.gtid.as_deref(), commit);
            }
            if worker
                .send
                .as_ref()
                .expect("live worker")
                .send((task, order.clone()))
                .is_err()
            {
                let error = relay_lock_error();
                if let Some(obs) = &observations {
                    obs.dispatch_finish(Some(ReplThreadError {
                        code: error.code(),
                        message: error.message().to_owned(),
                        at_unix_secs: chrono::Utc::now().timestamp().max(0) as u64,
                    }));
                }
                failure = Some(ApplyFailure::from(error));
                break;
            }
            if let Some(obs) = &observations {
                obs.dispatch_finish(None);
            }
            sent += 1;
        }
        // Drain every submitted job before returning an error. Only the
        // successful prefix can own visible commits. Finish its WAL barrier
        // once, with all GTID claims and the logical apply lease still held.
        let mut pending = Vec::with_capacity(sent);
        for (index, worker) in self.workers[..sent].iter().enumerate() {
            match worker.result.recv() {
                Ok(Ok(Some(item))) => pending.push(item),
                Ok(Ok(None)) => {}
                Ok(Err(e)) => {
                    // A failed rollback or worker panic must prevent a retry
                    // even when an earlier worker hit a temporary error.
                    if failure
                        .as_ref()
                        .is_none_or(|first| first.before_commit && !e.before_commit)
                    {
                        failure = Some(e);
                    }
                }
                Err(_) => {
                    order.finish(index, false);
                    failure = Some(relay_lock_error().into());
                }
            }
        }
        let count = pending.len();
        let mut bytes = 0;
        runner.flush_pending_relay_commits(path, &mut pending, &mut bytes)?;
        runner.update_status(|s| s.parallel_transactions += count as u64);
        failure.map_or(Ok(()), Err)
    }
}

#[derive(Default)]
struct Turn {
    state: parking_lot::Mutex<(usize, Option<usize>)>,
    changed: parking_lot::Condvar,
}
impl Turn {
    fn enter(&self, index: usize) -> bool {
        let mut state = self.state.lock();
        while state.0 < index && state.1.is_none_or(|failed| failed > index) {
            self.changed.wait(&mut state);
        }
        state.0 == index && state.1.is_none_or(|failed| failed > index)
    }
    fn finish(&self, index: usize, success: bool) {
        let mut state = self.state.lock();
        if success && state.0 == index {
            state.0 += 1;
        }
        if !success {
            state.1 = Some(state.1.map_or(index, |v| v.min(index)))
        }
        self.changed.notify_all();
    }
}
struct Rollback<'a>(&'a Database, Option<u64>);
impl Drop for Rollback<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.1 {
            let _ = self.0.rollback_txn(id);
        }
    }
}

impl Task {
    fn run(&mut self, runner: &ChannelRunner, index: usize, order: &Turn) -> Outcome {
        let db = runner.engine.database_for_replication();
        let txn = db.begin_txn()?;
        let mut rollback = Rollback(db, Some(txn.txn_id));
        let ready = with_replication_applier(|| {
            for row in self.rows.drain(..) {
                apply_owned_row(&runner.engine, db, txn, row.op)?;
            }
            if !order.enter(index) {
                return Ok(false);
            }
            let _receipt = runner.row_receipt_guard(&self.boundary)?;
            write_current_row_receipt(db, txn)?;
            Ok(true)
        });
        rollback.1 = None;
        match ready {
            Ok(true) => {}
            other => {
                db.rollback_txn(txn.txn_id)?;
                return other.map(|_| None).map_err(ApplyFailure::before_commit);
            }
        }
        let mut commit = db.commit_txn_deferred(txn.txn_id)?;
        // A local rotation may wait for its predecessor. Publish this
        // transaction before allowing its successor to reserve a position.
        let token = if commit.needs_binlog_publication() {
            db.finish_deferred_commits(&mut [&mut commit])?;
            None
        } else {
            Some(commit)
        };
        let RelayOp::TxnCommit {
            event_count,
            commit_ts,
        } = self.boundary.op
        else {
            unreachable!()
        };
        Ok(Some(PendingRelayCommit {
            _claim: None,
            commit: token,
            relay_offset: self.end,
            source_file: std::mem::take(&mut self.boundary.source_file),
            source_pos: self.boundary.source_pos,
            gtid: self.boundary.gtid.take(),
            event_count,
            commit_ts,
        }))
    }
}
