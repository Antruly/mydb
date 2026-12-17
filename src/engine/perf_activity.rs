//! Bounded stage and transaction observations. The hot path updates the
//! connection shard only. Long histories have independent global FIFO limits.
use super::api::SessionContext;
use super::executor::mem_budget::{
    ControlledMemoryCategory as Category, ControlledMemoryCharge as Charge,
};
use super::{perf_events::now_timer_ps, perf_setup as setup, session_registry::ProcessState};
use crate::types::{QueryError, Value};
use parking_lot::Mutex;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    OnceLock,
};

const SHARDS: usize = 32;
static LOST: AtomicU64 = AtomicU64::new(0);
static OVERWRITTEN: AtomicU64 = AtomicU64::new(0);
pub(super) fn losses() -> (u64, u64) {
    (
        LOST.load(Ordering::Relaxed),
        OVERWRITTEN.load(Ordering::Relaxed),
    )
}
fn reserve(bytes: usize) -> Option<Charge> {
    Charge::try_observation(bytes).or_else(|| {
        LOST.fetch_add(1, Ordering::Relaxed);
        None
    })
}
fn string(s: &str) -> Value {
    Value::String(s.into())
}

#[derive(Clone, Copy, Default)]
struct Timer {
    count: u64,
    sum: u64,
    min: u64,
    max: u64,
    timed: u64,
}
impl Timer {
    fn merge(&mut self, v: Self) {
        if v.timed > 0 && (self.timed == 0 || v.min < self.min) {
            self.min = v.min
        }
        self.count = self.count.saturating_add(v.count);
        self.timed = self.timed.saturating_add(v.timed);
        self.sum = self.sum.saturating_add(v.sum);
        self.max = self.max.max(v.max);
    }
    fn fields(self) -> [Value; 5] {
        [
            self.count,
            self.sum,
            self.min,
            self.sum / self.timed.max(1),
            self.max,
        ]
        .map(Value::UInt)
    }
}
#[derive(Clone, Copy)]
struct Tx {
    committed: bool,
    read_only: bool,
    autocommit: bool,
    isolation: &'static str,
    counts: [u64; 3],
}
#[derive(Clone, Copy)]
struct Event {
    id: u64,
    thread: u32,
    name: &'static str,
    start: u64,
    end: u64,
    timed: bool,
    tx: Option<Tx>,
}
impl Event {
    fn row(self) -> Vec<Value> {
        let t = |n| {
            if self.timed {
                Value::UInt(n)
            } else {
                Value::Null
            }
        };
        let mut r = vec![
            Value::UInt(self.thread.into()),
            Value::UInt(self.id),
            if self.end == 0 {
                Value::Null
            } else {
                Value::UInt(self.id)
            },
            string(self.name),
        ];
        if let Some(tx) = self.tx {
            r.extend([
                string(if tx.committed {
                    "COMMITTED"
                } else {
                    "ROLLED BACK"
                }),
                Value::UInt(self.id),
            ]);
            r.extend([const { Value::Null }; 5]);
        }
        let end = if self.end == 0 {
            now_timer_ps()
        } else {
            self.end
        };
        r.extend([
            Value::Null,
            t(self.start),
            t(end),
            t(end.saturating_sub(self.start)),
        ]);
        if let Some(tx) = self.tx {
            r.extend([
                string(if tx.read_only {
                    "READ ONLY"
                } else {
                    "READ WRITE"
                }),
                Value::String(tx.isolation.replace('-', " ")),
                string(if tx.autocommit { "YES" } else { "NO" }),
            ]);
            r.extend(tx.counts.map(Value::UInt));
            r.push(Value::Null);
        } else {
            r.extend([Value::Null, Value::Null]);
        }
        r.extend([Value::Null, Value::Null]);
        r
    }
}

#[derive(Default)]
struct History(VecDeque<(Event, Charge)>);
impl History {
    fn push(&mut self, event: Event, limit: usize) {
        if limit == 0 {
            return;
        }
        let charge = if self.0.len() >= limit {
            OVERWRITTEN.fetch_add(1, Ordering::Relaxed);
            self.0.pop_front().unwrap().1
        } else if let Some(c) = reserve(std::mem::size_of::<(Event, Charge)>() * 2) {
            c
        } else {
            return;
        };
        self.0.push_back((event, charge));
    }
}

type Totals = [Timer; 3];
struct Summary {
    // Thread, account, user, host, global. Independent reset baselines.
    dimensions: [Totals; 5],
    _charge: Charge,
}
impl Summary {
    fn add(&mut self, e: Event) {
        let n = if e.timed {
            e.end.saturating_sub(e.start)
        } else {
            0
        };
        let sample = Timer {
            count: 1,
            sum: n,
            min: n,
            max: n,
            timed: e.timed as u64,
        };
        for totals in &mut self.dimensions {
            totals[0].merge(sample);
            if let Some(tx) = e.tx {
                totals[1 + tx.read_only as usize].merge(sample);
            }
        }
    }
}
struct Thread {
    user: String,
    host: String,
    history: History,
    stage: Option<Event>,
    summaries: BTreeMap<&'static str, Summary>,
    _charge: Charge,
}
#[derive(Default)]
struct Shard {
    threads: BTreeMap<u32, Thread>,
    retired: BTreeMap<(String, String, &'static str), Summary>,
}
impl Shard {
    fn retire(&mut self, id: u32) {
        if let Some(thread) = self.threads.remove(&id) {
            for (name, mut summary) in thread.summaries {
                summary.dimensions[0] = Default::default();
                let key = (thread.user.clone(), thread.host.clone(), name);
                if let Some(prev) = self.retired.get_mut(&key) {
                    for (dst, src) in prev.dimensions.iter_mut().zip(summary.dimensions) {
                        merge(dst, src);
                    }
                } else if self.retired.len() < 2048 {
                    self.retired.insert(key, summary);
                } else {
                    LOST.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
    fn thread(&mut self, id: u32, user: &str, host: &str) -> Option<&mut Thread> {
        if self
            .threads
            .get(&id)
            .is_some_and(|t| t.user != user || t.host != host)
        {
            self.retire(id);
        }
        use std::collections::btree_map::Entry;
        Some(match self.threads.entry(id) {
            Entry::Vacant(slot) => slot.insert(Thread {
                _charge: reserve(512 + user.len() + host.len())?,
                user: user.into(),
                host: host.into(),
                history: Default::default(),
                stage: None,
                summaries: Default::default(),
            }),
            Entry::Occupied(slot) => slot.into_mut(),
        })
    }
}
fn merge(to: &mut Totals, from: Totals) {
    for (dst, src) in to.iter_mut().zip(from) {
        dst.merge(src);
    }
}
struct Collector {
    shards: [Mutex<Shard>; SHARDS],
    long: Mutex<History>,
    short_limit: usize,
    long_limit: usize,
}
impl Collector {
    fn new(kind: &str) -> Self {
        let limit = |suffix: &str, default| {
            setup::configured_usize(
                &format!("performance_schema_events_{kind}_history{suffix}_size"),
                default,
            )
        };
        Self {
            shards: Default::default(),
            long: Default::default(),
            short_limit: limit("", 10),
            long_limit: limit("_long", 10000),
        }
    }
    fn shard(&self, id: u32) -> &Mutex<Shard> {
        &self.shards[id as usize % SHARDS]
    }
    fn record(&self, thread: &mut Thread, event: Event, mask: u32) {
        use std::collections::btree_map::Entry;
        match thread.summaries.entry(event.name) {
            Entry::Vacant(slot) => {
                if let Some(charge) = reserve(
                    std::mem::size_of::<Summary>() * 2
                        + thread.user.len()
                        + thread.host.len()
                        + 256,
                ) {
                    slot.insert(Summary {
                        dimensions: Default::default(),
                        _charge: charge,
                    })
                    .add(event);
                }
            }
            Entry::Occupied(mut slot) => slot.get_mut().add(event),
        }
        if mask & 1 != 0
            && mask & 6 != 0
            && setup::thread_history_enabled("thread/sql/one_connection")
            && setup::actor_history_enabled(&thread.user, &thread.host)
        {
            if mask & 2 != 0 {
                thread.history.push(event, self.short_limit);
            }
            if mask & 4 != 0 {
                self.long.lock().push(event, self.long_limit);
            }
        }
    }
}
static TX: OnceLock<Collector> = OnceLock::new();
static STAGE: OnceLock<Collector> = OnceLock::new();
fn collector(tx: bool) -> &'static Collector {
    if tx {
        TX.get_or_init(|| Collector::new("transactions"))
    } else {
        STAGE.get_or_init(|| Collector::new("stages"))
    }
}

pub(crate) fn unregister(id: u64) {
    let Ok(id) = u32::try_from(id) else { return };
    for c in [&TX, &STAGE].into_iter().filter_map(OnceLock::get) {
        c.shard(id).lock().retire(id);
    }
}

pub(crate) fn enabled(user: &str, host: &str) -> bool {
    setup::enabled()
        && setup::global_instrumentation_enabled()
        && setup::thread_instrumentation_enabled()
        && setup::thread_enabled("thread/sql/one_connection")
        && setup::actor_enabled(user, host)
}
pub(crate) fn begin_tx() -> Option<u64> {
    static INDEX: OnceLock<Option<usize>> = OnceLock::new();
    let index = (*INDEX.get_or_init(|| setup::instrument_index("transaction")))?;
    (setup::enabled() && setup::instrument_enabled_at(index)).then(now_timer_ps)
}
pub(crate) fn finish_tx(s: &SessionContext, id: u64, committed: bool, counts: [u64; 3]) {
    let Some(start) = s.pfs_tx_start else { return };
    if s.cancel_handle
        .as_ref()
        .is_some_and(|h| !h.instrumentation_on())
        || s.current_txn != Some(id)
        || s.xa_branch.is_some()
        || !enabled(&s.user, &s.host)
    {
        return;
    }
    let Some(index) = setup::instrument_index("transaction") else {
        return;
    };
    let flags = setup::instrument_flags_at(index);
    if flags & 1 == 0 {
        return;
    }
    let e = Event {
        id,
        thread: s.connection_id,
        name: "transaction",
        start,
        end: now_timer_ps(),
        timed: flags & 2 != 0,
        tx: Some(Tx {
            committed,
            read_only: s.read_only_txn,
            autocommit: s.autocommit && !s.explicit_txn,
            isolation: s.effective_isolation().as_mysql_name(),
            counts,
        }),
    };
    let c = collector(true);
    let mut shard = c.shard(s.connection_id).lock();
    if let Some(thread) = shard.thread(s.connection_id, &s.user, &s.host) {
        c.record(thread, e, setup::activity_mask(true));
    }
}
pub(crate) fn transition(
    id: u32,
    user: &str,
    host: &str,
    next: Option<ProcessState>,
    active: &mut bool,
) {
    let mask = setup::activity_mask(false);
    if mask == 0 && !*active {
        return;
    }
    let new = next.and_then(|state| {
        if mask == 0 || !enabled(user, host) {
            return None;
        }
        let name = match state {
            ProcessState::Starting => "stage/sql/starting",
            ProcessState::Executing => "stage/sql/executing",
            ProcessState::OpeningTables => "stage/sql/Opening tables",
            ProcessState::Preparing => "stage/sql/preparing",
            ProcessState::CheckingPermissions => "stage/sql/checking permissions",
            ProcessState::Optimizing => "stage/sql/optimizing",
            ProcessState::QueryEnd => "stage/sql/query end",
            ProcessState::Update => "stage/sql/update",
            ProcessState::Updating => "stage/sql/updating",
            ProcessState::UserSleep => "stage/sql/User sleep",
            ProcessState::WaitingTableMetadataLock => "stage/sql/Waiting for table metadata lock",
            _ => return None,
        };
        let flags = setup::instrument_flags_at(setup::instrument_index(name)?);
        (flags & 1 != 0).then_some((name, flags & 2 != 0))
    });
    if new.is_none() && !*active {
        return;
    }
    let c = collector(false);
    let mut shard = c.shard(id).lock();
    *active = false;
    let Some(thread) = shard.thread(id, user, host) else {
        return;
    };
    let now = now_timer_ps();
    if let Some(mut e) = thread.stage.take() {
        e.end = now;
        if mask != 0 && enabled(user, host) {
            c.record(thread, e, mask);
        }
    }
    if let Some((name, timed)) = new {
        static EVENT: AtomicU64 = AtomicU64::new(1);
        thread.stage = Some(Event {
            id: EVENT.fetch_add(1, Ordering::Relaxed),
            thread: id,
            name,
            start: now,
            end: 0,
            timed,
            tx: None,
        });
        *active = true;
    }
}
fn dimension(name: &str) -> Option<usize> {
    [
        "summary_by_thread_by_event_name",
        "summary_by_account_by_event_name",
        "summary_by_user_by_event_name",
        "summary_by_host_by_event_name",
        "summary_global_by_event_name",
    ]
    .iter()
    .position(|suffix| name.ends_with(suffix))
}
pub(crate) fn handles(name: &str) -> bool {
    name.strip_prefix("events_transactions_")
        .is_some_and(|s| matches!(s, "history" | "history_long") || dimension(s).is_some())
        || name.strip_prefix("events_stages_").is_some_and(|s| {
            matches!(s, "current" | "history" | "history_long") || dimension(s).is_some()
        })
}
pub(crate) fn truncate(name: &str) -> bool {
    if !handles(name) {
        return false;
    }
    let c = collector(name.starts_with("events_transactions_"));
    if name.ends_with("history_long") {
        *c.long.lock() = History::default();
        return true;
    }
    for shard in &c.shards {
        let mut shard = shard.lock();
        if let Some(d) = dimension(name) {
            for summary in shard.retired.values_mut() {
                summary.dimensions[d] = Default::default();
            }
            shard
                .retired
                .retain(|_, s| s.dimensions.iter().any(|v| v[0].count != 0));
            for thread in shard.threads.values_mut() {
                for summary in thread.summaries.values_mut() {
                    summary.dimensions[d] = Default::default();
                }
            }
        } else {
            for thread in shard.threads.values_mut() {
                if name.ends_with("history") {
                    thread.history = History::default();
                } else {
                    thread.stage = None;
                }
            }
        }
    }
    true
}
pub(crate) fn rows(name: &str) -> Result<Vec<Vec<Value>>, QueryError> {
    let tx = name.starts_with("events_transactions_");
    let c = collector(tx);
    let mut charge = Charge::try_new(Category::SystemMetadata, 0)?;
    let mut out = Vec::new();
    if let Some(d) = dimension(name) {
        let mut groups = BTreeMap::<(u32, String, String, &'static str), Totals>::new();
        for shard in &c.shards {
            super::cancel::check_cancelled()?;
            let mut part = Vec::new();
            {
                let shard = shard.lock();
                let mut copy = |id,
                                user: &str,
                                host: &str,
                                n: &'static str,
                                summary: &Summary|
                 -> Result<(), QueryError> {
                    let totals = summary.dimensions[d];
                    if totals[0].count > 0 {
                        let bytes = 1400 + user.len() + host.len();
                        // No waiting for capacity while holding a collector lock.
                        let keep = Charge::try_observation(bytes).ok_or_else(|| {
                            crate::error::catalog::ER_OUT_OF_RESOURCES
                                .error("activity snapshot memory limit")
                        })?;
                        part.push((
                            (
                                if d == 0 { id } else { 0 },
                                if d == 1 || d == 2 {
                                    user.to_owned()
                                } else {
                                    String::new()
                                },
                                if d == 1 || d == 3 {
                                    host.to_owned()
                                } else {
                                    String::new()
                                },
                                n,
                            ),
                            totals,
                            keep,
                        ));
                    }
                    Ok(())
                };
                for (&id, t) in &shard.threads {
                    for (&n, summary) in &t.summaries {
                        copy(id, &t.user, &t.host, n, summary)?;
                    }
                }
                if d != 0 {
                    for ((u, h, n), summary) in &shard.retired {
                        copy(0, u, h, n, summary)?;
                    }
                }
            }
            for (key, totals, _keep) in part {
                if !groups.contains_key(&key) {
                    charge.try_grow(1400 + key.1.len() + key.2.len())?;
                }
                merge(groups.entry(key).or_default(), totals);
            }
        }
        for ((id, u, h, n), totals) in groups {
            let mut r = match d {
                0 => vec![Value::UInt(id.into())],
                1 => vec![Value::String(u), Value::String(h)],
                2 => vec![Value::String(u)],
                3 => vec![Value::String(h)],
                _ => Vec::new(),
            };
            r.push(string(n));
            for timer in &totals[..if tx { 3 } else { 1 }] {
                r.extend(timer.fields());
            }
            out.push(r);
        }
    } else {
        let mut add = |event: Event| -> Result<(), QueryError> {
            super::cancel::check_cancelled()?;
            charge.try_grow(if tx { 1400 } else { 800 })?;
            out.push(event.row());
            Ok(())
        };
        if name.ends_with("history_long") {
            let mut snapshot = Charge::try_new(Category::SystemMetadata, 0)?;
            let events = loop {
                let history = c.long.lock();
                let bytes = history.0.len().saturating_mul(std::mem::size_of::<Event>());
                if bytes <= snapshot.bytes() {
                    break history.0.iter().map(|v| v.0).collect::<Vec<_>>();
                }
                drop(history);
                super::cancel::check_cancelled()?;
                snapshot.try_grow(bytes - snapshot.bytes())?;
            };
            for event in events {
                add(event)?;
            }
        } else {
            let current = name.ends_with("current");
            for shard in &c.shards {
                let (events, _keep) = {
                    let shard = shard.lock();
                    let size: usize = shard
                        .threads
                        .values()
                        .map(|t| {
                            if current {
                                t.stage.is_some() as usize
                            } else {
                                t.history.0.len()
                            }
                        })
                        .sum();
                    let keep =
                        Charge::try_observation(size.saturating_mul(std::mem::size_of::<Event>()))
                            .ok_or_else(|| {
                                crate::error::catalog::ER_OUT_OF_RESOURCES
                                    .error("activity snapshot memory limit")
                            })?;
                    let mut items = Vec::with_capacity(size);
                    for thread in shard.threads.values() {
                        if current {
                            items.extend(thread.stage);
                        } else {
                            items.extend(thread.history.0.iter().map(|v| v.0));
                        }
                    }
                    (items, keep)
                };
                for event in events {
                    add(event)?;
                }
            }
        }
    }
    Ok(out)
}
