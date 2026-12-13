//! DROP releases the logical name in one transaction. Only the durable
//! descriptor and the remaining owner-prefixed rows are needed for recovery.
use super::*;
use std::collections::VecDeque;
use std::sync::Weak;

static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(128);
static QUEUE: parking_lot::Mutex<VecDeque<Retirement>> = parking_lot::Mutex::new(VecDeque::new());
const BATCH: usize = 256;

pub(in crate::engine::executor::graph) struct Retirement {
    _slot: tokio::sync::SemaphorePermit<'static>,
    db: Weak<Database>,
    name: String,
    table: u64,
    generation: u64,
    owner: ElementRef,
    frontier: u64,
    part: usize,
    after: Option<IndexKey>,
    batches: u64,
    retries: u64,
    last_error: Option<u16>,
}

fn descriptor_state(row: &StoredRow, generation: u64) -> Result<ObjectState, QueryError> {
    match uint(&row.values[ROLE])? {
        INDEX => Ok(decode_property_descriptor(&row.values[PAYLOAD], generation)?.state),
        DEFINITION => Ok(packed::decode_descriptor(&row.values[PAYLOAD], generation)?.state),
        _ => Err(invalid("Unexpected graph descriptor role")),
    }
}

impl GraphStore<'_> {
    // Diagnostic view of queued jobs only. Take a copy under the queue
    // mutex before formatting rows. Never access storage under this lock.
    pub(in crate::engine::executor::graph) fn retirement_rows(&self) -> Vec<Vec<Value>> {
        let oldest = self.db.oldest_active_snapshot_scn();
        let jobs: Vec<_> = QUEUE
            .lock()
            .iter()
            .filter(|j| {
                j.db.as_ptr() == Arc::as_ptr(self.db)
                    && j.table == self.table.id
                    && j.generation == self.table.active_generation
            })
            .map(|j| (j.owner, j.frontier, j.batches, j.retries, j.last_error))
            .collect();
        let text = |n: u64| Value::String(n.to_string());
        jobs.into_iter()
            .map(|(owner, frontier, batches, retries, error)| {
                let status = if oldest.is_some_and(|sn| sn < frontier) {
                    "WAITING_FOR_SNAPSHOT"
                } else if error.is_some() {
                    "RETRY"
                } else {
                    "QUEUED"
                };
                vec![
                    text(owner.id),
                    Value::String(
                        if owner.role == INDEX {
                            "INDEX"
                        } else {
                            "PROJECTION"
                        }
                        .into(),
                    ),
                    Value::String(status.into()),
                    text(frontier),
                    oldest.map_or(Value::Null, text),
                    text(batches),
                    text(retries),
                    error.map_or(Value::Null, |e| text(u64::from(e))),
                ]
            })
            .collect()
    }

    pub(in crate::engine::executor::graph) fn retire(
        &mut self,
        name: &str,
        index: bool,
    ) -> Result<Option<Retirement>, QueryError> {
        self.db
            .acquire_table_exclusive(self.txn.txn_id, self.table.id)?;
        let role = if index { INDEX } else { DEFINITION };
        let row = self
            .rows_for_key(role, 0, token(name)?, self.current())?
            .pop()
            .ok_or_else(|| {
                invalid(if index {
                    "Graph property index does not exist"
                } else {
                    "Graph projection does not exist"
                })
            })?;
        if descriptor_state(&row, self.table.active_generation)? != ObjectState::Public {
            return Err(invalid("Graph object is not public"));
        }
        let owner = element(&row)?;
        // Expire weak references left by a database which has closed. Its
        // next read-write open will pick up any committed retirement.
        QUEUE.lock().retain(|r| r.db.strong_count() != 0);
        let Ok(slot) = SLOTS.try_acquire() else {
            // Never let an indefinitely old reader create an unbounded queue.
            while self.cleanup_object_rows(owner.id, index, BATCH)? != 0 {}
            self.delete_row(owner.row)?;
            return Ok(None);
        };
        self.db
            .update_row_by_id(self.txn, &self.table, owner.row, |values| {
                let mut updated = values.to_vec();
                let mut descriptor = payload(&values[PAYLOAD])?;
                descriptor.insert("state".into(), serde_json::json!(ObjectState::Retired));
                updated[PAYLOAD] = json(Json::Object(descriptor));
                // No user identifier has this prefix. Keep old names in undo.
                let mut retired = vec![0xff];
                retired.extend_from_slice(&owner.id.to_be_bytes());
                updated[TOKEN] = Value::Bytes(retired);
                Ok(updated)
            })?;
        Ok(Some(Retirement {
            _slot: slot,
            db: Arc::downgrade(self.db),
            name: self.table.qualified_name(),
            table: self.table.id,
            generation: self.table.active_generation,
            owner,
            frontier: 0,
            part: 0,
            after: None,
            batches: 0,
            retries: 0,
            last_error: None,
        }))
    }
}

impl Retirement {
    pub(in crate::engine::executor::graph) fn enqueue(mut self, db: &Database) {
        self.frontier = db.visible_scn();
        QUEUE.lock().push_back(self);
    }

    // A committed batch advances the in-memory scan key. After a crash the
    // first remaining owner key is the durable restart position.
    fn batch(&mut self, db: &Arc<Database>) -> Result<bool, QueryError> {
        let table = match db.graph_descriptor(&self.name) {
            Ok(t) if t.id == self.table && t.active_generation == self.generation => t,
            Ok(_) => return Ok(true),
            Err(e) if e.is(crate::error::catalog::ER_NO_SUCH_TABLE) => return Ok(true),
            Err(e) => return Err(e),
        };
        let txn = db.begin_txn()?;
        let result = (|| {
            db.acquire_table_write_binding(txn.txn_id, &table)?;
            let store = GraphStore::new_internal(db, table, txn)?;
            let Some(row) = store.read_at(self.owner.row, txn)? else {
                return Ok((true, None));
            };
            if element(&row)? != self.owner {
                return Ok((true, None));
            }
            if descriptor_state(&row, self.generation)? != ObjectState::Retired {
                return Err(invalid("Graph retirement is not visible yet"));
            }
            let parts: &[(&str, u64)] = if self.owner.role == INDEX {
                &[(property::PROPERTY_NODE, PROPERTY_ENTRY)]
            } else {
                &[
                    (PROJECTION_BLOCK, FRAGMENT),
                    ("g_projection_delta", PROJECTION_DELTA),
                ]
            };
            let (name, role) = parts[self.part];
            let bound = IndexBound {
                key: IndexKey(smallvec![KeyPart::UInt(self.owner.id)]),
                inclusive: true,
            };
            let low = self
                .after
                .clone()
                .map(|key| IndexBound {
                    key,
                    inclusive: false,
                })
                .unwrap_or_else(|| bound.clone());
            let mut cursor = db.range_index_snapshot_cursor(
                &store.table,
                store.index(name),
                Some(low),
                Some(bound),
                txn,
            )?;
            let (entries, _) = cursor.next_leaf_chunk(BATCH)?;
            if entries.is_empty() {
                if self.part + 1 == parts.len() {
                    store.delete_row(self.owner.row)?;
                    return Ok((true, None));
                }
                return Ok((false, None));
            }
            for (_, rid) in &entries {
                if let Some(row) = store.read_at(*rid, txn)? {
                    if row.values[ROLE] == Value::UInt(role)
                        && row.values[B] == Value::UInt(self.owner.id)
                    {
                        store.delete_row(*rid)?;
                    }
                }
            }
            Ok((false, entries.last().map(|(k, _)| k.clone())))
        })();
        let (done, next) = match result {
            Ok(result) => {
                db.commit_txn(txn.txn_id)?;
                result
            }
            Err(e) => {
                db.rollback_txn(txn.txn_id)?;
                return Err(e);
            }
        };
        if next.is_none() {
            self.part += 1;
        }
        self.after = next;
        Ok(done)
    }
}

// The existing maintenance worker owns shutdown and retry cadence. Never
// hold the queue lock while touching storage or waiting on an old reader.
pub(in crate::engine::executor) fn purge_retired(db: &Arc<Database>) -> bool {
    if db.physical_replica_mode() {
        return false;
    }
    let Some(mut job) = ({
        let mut jobs = QUEUE.lock();
        jobs.iter()
            .position(|r| r.db.as_ptr() == Arc::as_ptr(db))
            .and_then(|i| jobs.remove(i))
    }) else {
        return false;
    };
    let blocked = db
        .oldest_active_snapshot_scn()
        .is_some_and(|sn| sn < job.frontier);
    let result = if blocked {
        Ok(false)
    } else {
        crate::storage::with_nonblocking_lock_waits(|| job.batch(db))
    };
    match &result {
        Err(error) => {
            job.retries = job.retries.saturating_add(1);
            job.last_error = Some(error.code());
        }
        Ok(false) if !blocked => {
            job.batches = job.batches.saturating_add(1);
            job.last_error = None;
        }
        _ => {}
    }
    if !matches!(result, Ok(true)) {
        QUEUE.lock().push_back(job);
    }
    !blocked && result.is_ok()
}
