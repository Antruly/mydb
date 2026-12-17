//! Bounded native handler/file observations exposed through MySQL PFS shapes.
//! Reservations never invoke reclamation while a storage latch may be held.
use super::executor::mem_budget::ControlledMemoryCharge;
use crate::types::Value;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

const SHARDS: usize = 64;
const PER_SHARD: usize = 64;
static LOST: AtomicU64 = AtomicU64::new(0);
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub(crate) struct Key {
    pub identity: u64,
    pub kind: u8, // 0 table handler, 1 index handler, 2 file, 3 table lock
    pub schema: String,
    pub name: String,
    pub index: String,
}
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Metric {
    pub count: u64,
    pub sum: u64,
    pub min: u64,
    pub max: u64,
    pub bytes: u64,
    pub rows: u64,
}
impl Metric {
    pub fn merge(&mut self, other: Self) {
        if other.count == 0 {
            return;
        }
        self.min = if self.count == 0 {
            other.min
        } else {
            self.min.min(other.min)
        };
        self.max = self.max.max(other.max);
        self.count = self.count.saturating_add(other.count);
        self.sum = self.sum.saturating_add(other.sum);
        self.bytes = self.bytes.saturating_add(other.bytes);
        self.rows = self.rows.saturating_add(other.rows);
    }
}
#[derive(Debug)]
pub(crate) struct Entry {
    key: Key,
    retired: AtomicBool,
    metrics: Mutex<[Metric; 4]>,
    setup: AtomicU64, // fetch/read, insert/write, update/misc, delete
    _charge: ControlledMemoryCharge,
}
type Shard = Mutex<BTreeMap<Key, Arc<Entry>>>;
fn shards() -> &'static [Shard; SHARDS] {
    static STATE: OnceLock<[Shard; SHARDS]> = OnceLock::new();
    STATE.get_or_init(|| std::array::from_fn(|_| Mutex::new(BTreeMap::new())))
}
fn entry(key: Key) -> Option<Arc<Entry>> {
    if !super::perf_setup::enabled() {
        return None;
    }
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hash);
    let mut shard = shards()[hash.finish() as usize % SHARDS].lock();
    if let Some(entry) = shard.get(&key) {
        return Some(Arc::clone(entry));
    }
    let bytes = std::mem::size_of::<Entry>()
        + 256
        + 2 * (key.schema.len() + key.name.len() + key.index.len());
    let charge = (shard.len() < PER_SHARD)
        .then(|| ControlledMemoryCharge::try_observation(bytes))
        .flatten();
    let Some(charge) = charge else {
        LOST.fetch_add(1, Ordering::Relaxed);
        return None;
    };
    let entry = Arc::new(Entry {
        key: key.clone(),
        retired: AtomicBool::new(false),
        metrics: Mutex::new([Metric::default(); 4]),
        setup: AtomicU64::new(0),
        _charge: charge,
    });
    shard.insert(key, Arc::clone(&entry));
    Some(entry)
}
pub(crate) fn file(path: &std::path::Path, storage_id: u64) -> Option<Arc<Entry>> {
    entry(Key {
        identity: storage_id,
        kind: 2,
        schema: String::new(),
        name: path.to_string_lossy().into_owned(),
        index: String::new(),
    })
}
struct TableCache {
    slots: [Option<(Arc<Entry>, u64, bool)>; 64],
    native: [Option<Arc<Entry>>; 64],
    catalog: (u64, u64),
    _charge: ControlledMemoryCharge,
}
thread_local! {
    static TABLE_CACHE: std::cell::RefCell<Option<TableCache>> = const { std::cell::RefCell::new(None) };
}
fn table_slot(id: u64, kind: u8, index: &str) -> usize {
    // Spread indexes of the same table across slots. Full keys are checked
    // on every hit, including when two names share a prefix or suffix.
    let suffix = index.as_bytes().last().copied().unwrap_or(0) as usize;
    (id as usize ^ (kind as usize * 17) ^ index.len().wrapping_mul(7) ^ suffix) & 63
}

fn init_cache() -> Option<TableCache> {
    let charge = ControlledMemoryCharge::try_observation(std::mem::size_of::<TableCache>())?;
    Some(TableCache {
        slots: std::array::from_fn(|_| None),
        native: std::array::from_fn(|_| None),
        catalog: (0, 0),
        _charge: charge,
    })
}

/// Native lock and index callers have only a storage id. Cache positive
/// resolutions within a committed catalog epoch of one database instance.
/// A busy catalog is never waited on and a failed lookup is never cached.
pub(crate) fn native(
    database_id: u64,
    epoch: u64,
    id: u64,
    index: Option<&str>,
    resolve: impl FnOnce() -> Option<(String, String)>,
) -> Option<Arc<Entry>> {
    if !super::perf_setup::enabled() {
        return None;
    }
    let kind = if index.is_some() { 1 } else { 3 };
    let index = index.unwrap_or("");
    // Keep lock and index observations of the same tables from evicting
    // one another when their index names have similar hashes.
    let slot = (table_slot(id, kind, index) & 31) + if kind == 3 { 32 } else { 0 };
    let lookup = || {
        let (schema, name) = resolve()?;
        entry(Key {
            identity: id,
            kind,
            schema,
            name,
            index: index.to_owned(),
        })
    };
    TABLE_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.is_none() {
            *cache = init_cache();
        }
        let Some(cache) = cache.as_mut() else {
            return lookup();
        };
        if cache.catalog != (database_id, epoch) {
            cache.native.fill(None);
            cache.catalog = (database_id, epoch);
        }
        if let Some(entry) = &cache.native[slot] {
            if entry.key.identity == id
                && entry.key.kind == kind
                && entry.key.index == index
                && !entry.retired.load(Ordering::Acquire)
            {
                return Some(Arc::clone(entry));
            }
        }
        let entry = lookup()?;
        cache.native[slot] = Some(Arc::clone(&entry));
        Some(entry)
    })
}

pub(crate) fn table(
    table: &crate::storage::TableSchema,
    index: Option<&str>,
    lock: bool,
) -> Option<Arc<Entry>> {
    if !super::perf_setup::enabled() || !super::perf_setup::global_instrumentation_enabled() {
        return None;
    }
    let kind = if lock {
        3
    } else if index.is_some() {
        1
    } else {
        0
    };
    let index = index.unwrap_or("");
    let slot = table_slot(table.id, kind, index);
    let generation = super::perf_setup::object_generation();
    TABLE_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.is_none() {
            let Some(admitted) = init_cache() else {
                LOST.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            *cache = Some(admitted);
        }
        let slots = &mut cache.as_mut().unwrap().slots;
        if let Some((entry, version, enabled)) = &slots[slot] {
            if *version == generation
                && entry.key.identity == table.id
                && entry.key.kind == kind
                && entry.key.schema == table.database
                && entry.key.name == table.name
                && entry.key.index == index
                && !entry.retired.load(Ordering::Acquire)
            {
                return enabled.then(|| Arc::clone(entry));
            }
        }
        let enabled = super::perf_setup::table_instrumentation(&table.database, &table.name).0;
        let entry = entry(Key {
            identity: table.id,
            kind,
            schema: table.database.clone(),
            name: table.name.clone(),
            index: index.to_owned(),
        })?;
        slots[slot] = Some((Arc::clone(&entry), generation, enabled));
        enabled.then_some(entry)
    })
}

pub(super) const FILE_EVENT: &str = "wait/io/file/innodb/innodb_data_file";

fn event(kind: u8) -> &'static str {
    if kind == 2 {
        FILE_EVENT
    } else if kind == 3 {
        "wait/lock/table/sql/handler"
    } else {
        "wait/io/table/sql/handler"
    }
}
pub(crate) struct Observation {
    entry: Option<Arc<Entry>>,
    op: usize,
    start: Option<Instant>,
    count: u64,
    bytes: u64,
    rows: std::cell::Cell<u64>,
}
impl Observation {
    pub(crate) fn new(mut entry: Option<Arc<Entry>>, op: usize, count: u64, bytes: u64) -> Self {
        if !super::perf_setup::enabled()
            || !super::perf_setup::global_instrumentation_enabled()
            || !super::perf_events::query_io_instrumentation_enabled()
        {
            entry = None;
        }
        static INDICES: OnceLock<[Option<usize>; 3]> = OnceLock::new();
        let indices = INDICES.get_or_init(|| {
            [
                super::perf_setup::instrument_index(event(0)),
                super::perf_setup::instrument_index(event(2)),
                super::perf_setup::instrument_index(event(3)),
            ]
        });
        let mut timed = false;
        let entry = entry.filter(|entry| {
            let flags = indices[if entry.key.kind == 2 {
                1
            } else if entry.key.kind == 3 {
                2
            } else {
                0
            }]
            .map_or(0, super::perf_setup::instrument_flags_at);
            if flags & 1 == 0 {
                return false;
            }
            let object = if entry.key.kind == 2 {
                3
            } else {
                let generation = super::perf_setup::object_generation();
                let mut cached = entry.setup.load(Ordering::Relaxed);
                if cached >> 2 != generation {
                    let (enabled, timed) = super::perf_setup::table_instrumentation(
                        &entry.key.schema,
                        &entry.key.name,
                    );
                    cached = (generation << 2) | u64::from(enabled) | (u64::from(timed) << 1);
                    entry.setup.store(cached, Ordering::Relaxed);
                }
                cached & 3
            };
            timed = flags & 2 != 0 && object & 2 != 0;
            object & 1 != 0
        });
        Self {
            entry,
            op,
            start: timed.then(Instant::now),
            count,
            bytes,
            rows: std::cell::Cell::new(0),
        }
    }
    pub(crate) fn rows(&self, rows: u64) {
        self.rows.set(rows);
    }
    pub(crate) fn completed(&mut self, bytes: u64) {
        self.bytes = bytes;
    }
}
impl Drop for Observation {
    fn drop(&mut self) {
        let Some(entry) = &self.entry else {
            return;
        };
        let time = self.start.map_or(0, |start| {
            start
                .elapsed()
                .as_nanos()
                .saturating_mul(1000)
                .min(u64::MAX as u128) as u64
        });
        entry.metrics.lock()[self.op].merge(Metric {
            count: self.count,
            sum: time,
            min: time,
            max: time,
            bytes: self.bytes,
            rows: self.rows.get(),
        });
        if entry.key.kind == 2 {
            record_file(entry, self.op, time, self.bytes, self.count);
            super::perf_events::record_work(super::perf_events::WorkField::FileIos, self.count);
            super::perf_events::record_work(super::perf_events::WorkField::FileIoTime, time);
            super::perf_events::record_work(super::perf_events::WorkField::MaxFileIoTime, time);
        }
    }
}
pub(crate) struct Snapshot {
    rows: Vec<(Key, [Metric; 4])>,
    charge: super::executor::mem_budget::ScopedCharge,
}
pub(crate) struct SnapshotIter {
    rows: std::vec::IntoIter<(Key, [Metric; 4])>,
    _charge: super::executor::mem_budget::ScopedCharge,
}
impl Iterator for SnapshotIter {
    type Item = (Key, [Metric; 4]);
    fn next(&mut self) -> Option<Self::Item> {
        self.rows.next()
    }
}
impl IntoIterator for Snapshot {
    type Item = (Key, [Metric; 4]);
    type IntoIter = SnapshotIter;
    fn into_iter(self) -> Self::IntoIter {
        SnapshotIter {
            rows: self.rows.into_iter(),
            _charge: self.charge,
        }
    }
}
pub(crate) fn snapshot(
    kind: u8,
    db: &crate::storage::Database,
) -> Result<Snapshot, crate::types::QueryError> {
    // Capture bounded Arc handles first. Admission/reclamation occurs before
    // any registry or entry lock; immutable keys can then be sized safely.
    let mut charge = super::executor::mem_budget::ScopedCharge::new(0);
    charge.add_non_spillable(SHARDS * PER_SHARD * std::mem::size_of::<Arc<Entry>>())?;
    let mut entries = Vec::with_capacity(SHARDS * PER_SHARD);
    for shard in shards() {
        entries.extend(
            shard
                .lock()
                .iter()
                .filter(|(key, _)| key.kind == kind || (kind == 1 && key.kind == 0))
                .map(|(_, entry)| Arc::clone(entry)),
        );
    }
    // Validate outside telemetry locks: catalog publication can itself open
    // instrumented handles. Retire old physical table identities after DROP,
    // TRUNCATE or rename, then let warmed caches admit the new identity.
    let mut catalog_error = None;
    entries.retain(|entry| {
        if kind == 2 {
            return true;
        }
        let live = match db.table(&crate::storage::table_key(
            &entry.key.schema,
            &entry.key.name,
        )) {
            Ok(table) => {
                table.id == entry.key.identity
                    && (entry.key.index.is_empty()
                        || table
                            .indexes
                            .iter()
                            .any(|index| index.name.eq_ignore_ascii_case(&entry.key.index)))
            }
            Err(error) if error.code() == 1146 || error.code() == 1109 => false,
            Err(error) => {
                catalog_error.get_or_insert(error);
                true
            }
        };
        if !live {
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            entry.key.hash(&mut hash);
            let mut shard = shards()[hash.finish() as usize % SHARDS].lock();
            if shard
                .get(&entry.key)
                .is_some_and(|live| Arc::ptr_eq(live, entry))
            {
                entry.retired.store(true, Ordering::Release);
                shard.remove(&entry.key);
            }
        }
        live
    });
    if let Some(error) = catalog_error {
        return Err(error);
    }
    let bytes = entries.iter().fold(0usize, |total, entry| {
        total.saturating_add(
            std::mem::size_of::<(Key, [Metric; 4])>()
                + 74 * std::mem::size_of::<Value>()
                + 2 * (entry.key.schema.len() + entry.key.name.len() + entry.key.index.len()),
        )
    });
    charge.add_non_spillable(bytes)?;
    let rows = entries
        .into_iter()
        .map(|entry| (entry.key.clone(), *entry.metrics.lock()))
        .collect();
    Ok(Snapshot { rows, charge })
}

pub(crate) fn reset(kind: u8) {
    for shard in shards() {
        for (key, entry) in shard.lock().iter() {
            if key.kind == kind {
                *entry.metrics.lock() = [Metric::default(); 4];
            }
        }
    }
}
pub(crate) fn lost() -> u64 {
    LOST.load(Ordering::Relaxed)
}
fn total(metrics: &[Metric]) -> Metric {
    let mut sum = Metric::default();
    for m in metrics {
        sum.merge(*m);
    }
    sum
}
fn metric_value(name: &str, metric: Metric) -> Value {
    Value::UInt(if name.starts_with("COUNT_") {
        metric.count
    } else if name.starts_with("MIN_") {
        metric.min
    } else if name.starts_with("MAX_") {
        metric.max
    } else if name.starts_with("AVG_") {
        metric.sum.checked_div(metric.count).unwrap_or(0)
    } else if name.contains("BYTES") {
        metric.bytes
    } else {
        metric.sum
    })
}
pub(crate) fn rows(
    name: &str,
    columns: &[super::information_schema::SystemColumn],
    db: &crate::storage::Database,
) -> Result<Vec<Vec<Value>>, crate::types::QueryError> {
    let file = name.starts_with("file_");
    let kind = if file {
        2
    } else if name.starts_with("table_lock") {
        3
    } else if name.contains("index") {
        1
    } else {
        0
    };
    let mut snapshot = snapshot(kind, db)?;
    if name == "file_summary_by_event_name" {
        let mut metrics = [Metric::default(); 4];
        for (_, values) in snapshot.rows.drain(..) {
            for (m, v) in metrics.iter_mut().zip(values) {
                m.merge(v);
            }
        }
        if total(&metrics).count > 0 {
            snapshot.rows.push((
                Key {
                    identity: 0,
                    kind: 2,
                    schema: String::new(),
                    name: String::new(),
                    index: String::new(),
                },
                metrics,
            ));
        }
    }
    Ok(snapshot
        .into_iter()
        .map(|(key, metrics)| {
            columns
                .iter()
                .map(|column| {
                    let name = column.name;
                    match name {
                        "OBJECT_TYPE" => Value::String("TABLE".into()),
                        "OBJECT_SCHEMA" => Value::String(key.schema.clone()),
                        "OBJECT_NAME" | "FILE_NAME" => Value::String(key.name.clone()),
                        "INDEX_NAME" => {
                            if key.index.is_empty() {
                                Value::Null
                            } else {
                                Value::String(key.index.clone())
                            }
                        }
                        "EVENT_NAME" => Value::String(event(kind).into()),
                        "OBJECT_INSTANCE_BEGIN" => {
                            let mut h = std::collections::hash_map::DefaultHasher::new();
                            key.hash(&mut h);
                            Value::UInt(h.finish())
                        }
                        _ => {
                            let group = if file {
                                if name.ends_with("READ") {
                                    metrics[0]
                                } else if name.ends_with("WRITE") {
                                    metrics[1]
                                } else if name.ends_with("MISC") {
                                    metrics[2]
                                } else {
                                    total(&metrics)
                                }
                            } else if kind == 3 {
                                // Specific write classes can themselves end in
                                // WRITE; resolve them before the aggregate key.
                                if name.ends_with("READ_NORMAL") {
                                    metrics[0]
                                } else if name.ends_with("READ_WITH_SHARED_LOCKS") {
                                    metrics[2]
                                } else if name.ends_with("WRITE_ALLOW_WRITE") {
                                    metrics[1]
                                } else if name.ends_with("WRITE_NORMAL") {
                                    metrics[3]
                                } else if name.ends_with("READ") {
                                    total(&[metrics[0], metrics[2]])
                                } else if name.ends_with("WRITE") {
                                    total(&[metrics[1], metrics[3]])
                                } else if name.ends_with("WAIT") || name.ends_with("STAR") {
                                    total(&metrics)
                                } else {
                                    Metric::default()
                                }
                            } else if name.ends_with("FETCH") || name.ends_with("READ") {
                                metrics[0]
                            } else if name.ends_with("INSERT") {
                                metrics[1]
                            } else if name.ends_with("UPDATE") {
                                metrics[2]
                            } else if name.ends_with("DELETE") {
                                metrics[3]
                            } else if name.ends_with("WRITE") {
                                total(&metrics[1..])
                            } else {
                                total(&metrics)
                            };
                            metric_value(name, group)
                        }
                    }
                })
                .collect()
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_observations_follow_catalog_scope_and_exact_index() {
        let lookup = |db, epoch, index: Option<&str>, name: &str| {
            native(db, epoch, 42, index, || Some(("test".into(), name.into()))).unwrap()
        };
        let first = lookup(1, 1, Some("ab"), "original");
        let hit = native(1, 1, 42, Some("ab"), || panic!("unexpected catalog lookup")).unwrap();
        assert!(Arc::ptr_eq(&first, &hit));
        let collision = lookup(1, 1, Some("cb"), "original");
        assert_eq!(collision.key.index, "cb");
        let renamed = lookup(1, 2, Some("cb"), "renamed");
        assert_eq!(renamed.key.name, "renamed");
        let another = lookup(2, 2, Some("cb"), "another");
        assert_eq!(another.key.name, "another");
        assert!(native(2, 3, 42, None, || None).is_none());
        let lock = lookup(2, 3, None, "available");
        assert_eq!(lock.key.name, "available");
        assert_eq!(lock.key.kind, 3);
    }
}

struct FileEvent {
    thread: u32,
    file: Arc<Entry>,
    elapsed: u64,
    op: usize,
    bytes: u64,
    _charge: ControlledMemoryCharge,
}
static RECENT: Mutex<std::collections::VecDeque<FileEvent>> =
    Mutex::new(std::collections::VecDeque::new());
fn record_file(file: &Arc<Entry>, op: usize, elapsed: u64, bytes: u64, count: u64) {
    use super::perf_setup as setup;
    super::expr::with_active_session(|session| {
        let Some(session) = session else { return };
        let Some(handle) = session
            .cancel_handle
            .as_ref()
            .filter(|h| h.instrumentation_on())
        else {
            return;
        };
        handle.session_handle_ref().file_io.lock().merge(Metric {
            count,
            sum: elapsed,
            min: elapsed,
            max: elapsed,
            bytes,
            rows: 0,
        });
        let required = setup::CONSUMER_WAITS_CURRENT | setup::CONSUMER_WAITS_HISTORY_LONG;
        if setup::wait_consumer_mask() & required != required
            || !setup::thread_history_enabled("thread/sql/one_connection")
            || !setup::actor_history_enabled(&session.user, &session.host)
        {
            return;
        }
        static LIMIT: OnceLock<usize> = OnceLock::new();
        let cap = *LIMIT.get_or_init(|| {
            setup::configured_usize("performance_schema_events_waits_history_long_size", 10000)
        });
        if cap == 0 {
            return;
        }
        let mut history = RECENT.lock();
        let charge = if history.len() >= cap {
            history.pop_front().unwrap()._charge
        } else if let Some(c) =
            ControlledMemoryCharge::try_observation(2 * std::mem::size_of::<FileEvent>())
        {
            c
        } else {
            LOST.fetch_add(1, Ordering::Relaxed);
            return;
        };
        history.push_back(FileEvent {
            thread: session.connection_id,
            file: file.clone(),
            op,
            bytes,
            elapsed,
            _charge: charge,
        });
    });
}
pub(super) fn reset_recent() {
    *RECENT.lock() = Default::default();
}
pub(super) fn recent(
) -> Result<Vec<(u32, String, u64, &'static str, u64)>, crate::types::QueryError> {
    let history = RECENT.lock();
    let mut rows = Vec::new();
    let mut charges = Vec::new();
    for e in history.iter().rev() {
        super::cancel::check_cancelled()?;
        charges.push(
            ControlledMemoryCharge::try_observation(512 + e.file.key.name.len()).ok_or_else(
                || {
                    crate::error::catalog::ER_OUT_OF_RESOURCES
                        .error("File history snapshot budget exceeded")
                },
            )?,
        );
        rows.push((
            e.thread,
            e.file.key.name.clone(),
            e.elapsed,
            match e.op {
                0 => "read",
                1 => "write",
                _ => "sync",
            },
            e.bytes,
        ));
    }
    Ok(rows)
}
