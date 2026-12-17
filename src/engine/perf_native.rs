//! Native live objects. Instance identifiers are process-local, opaque and
//! stable for the lifetime of the object. Do not export memory addresses.
use super::{
    executor::mem_budget::ControlledMemoryCharge, information_schema as info,
    session_registry::SessionRegistry,
};
use crate::{
    storage::Database,
    types::{QueryError, Value},
};
use parking_lot::{Mutex, MutexGuard, RwLock};
use std::{
    collections::BTreeMap,
    net::IpAddr,
    ops::{Deref, DerefMut},
    sync::{
        atomic::{AtomicU64, Ordering},
        LazyLock,
    },
};
use Value::{Null, UInt};

pub(crate) fn instance_id<T>(value: &T) -> u64 {
    static HASH: LazyLock<ahash::RandomState> = LazyLock::new(ahash::RandomState::new);
    HASH.hash_one(std::ptr::from_ref(value))
}
fn owner() -> u64 {
    super::expr::session_connection_id().unwrap_or(0)
}
fn known(n: u64) -> Option<u64> {
    (n != 0).then_some(n)
}

// Publish the owner only after acquiring the underlying lock. Drop the
// observation before the guard unlocks, so a successor cannot be cleared.
#[derive(Default)]
pub(crate) struct ObservedMutex<T> {
    inner: Mutex<T>,
    owner: AtomicU64,
}
pub(crate) struct ObservedGuard<'a, T> {
    guard: MutexGuard<'a, T>,
    owner: &'a AtomicU64,
}
impl<T> ObservedMutex<T> {
    pub(crate) fn lock(&self) -> ObservedGuard<'_, T> {
        let id = owner();
        let guard = self.inner.lock();
        self.owner.store(id, Ordering::Release);
        ObservedGuard {
            guard,
            owner: &self.owner,
        }
    }
    pub(crate) fn snapshot(&self) -> (u64, Option<u64>) {
        (
            instance_id(&self.inner),
            known(self.owner.load(Ordering::Acquire)),
        )
    }
}
impl<T> Deref for ObservedGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.guard
    }
}
impl<T> DerefMut for ObservedGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}
impl<T> Drop for ObservedGuard<'_, T> {
    fn drop(&mut self) {
        self.owner.store(0, Ordering::Release);
    }
}

// A single observation word avoids inconsistent writer/reader pairs.
// Connection IDs are u32. A writer never overlaps a reader.
const WRITE: u64 = 1 << 63;
#[derive(Default)]
pub(crate) struct ObservedRwLock<T> {
    inner: RwLock<T>,
    state: AtomicU64,
}
pub(crate) struct Read<'a, T>(parking_lot::RwLockReadGuard<'a, T>, &'a AtomicU64);
pub(crate) struct Write<'a, T>(parking_lot::RwLockWriteGuard<'a, T>, &'a AtomicU64);
impl<T> ObservedRwLock<T> {
    pub(crate) fn read(&self) -> Read<'_, T> {
        let guard = self.inner.read();
        self.state.fetch_add(1, Ordering::Relaxed);
        Read(guard, &self.state)
    }
    pub(crate) fn write(&self) -> Write<'_, T> {
        let id = owner();
        let guard = self.inner.write();
        self.state.store(WRITE | id, Ordering::Release);
        Write(guard, &self.state)
    }
    pub(crate) fn snapshot(&self) -> (u64, Option<u64>, u64) {
        let v = self.state.load(Ordering::Acquire);
        let id = instance_id(&self.inner);
        if v & WRITE == 0 {
            (id, None, v)
        } else {
            (id, known(v & !WRITE), 0)
        }
    }
}
impl<T> Deref for Read<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}
impl<T> Deref for Write<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}
impl<T> DerefMut for Write<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}
impl<T> Drop for Read<'_, T> {
    fn drop(&mut self) {
        self.1.fetch_sub(1, Ordering::Relaxed);
    }
}
impl<T> Drop for Write<'_, T> {
    fn drop(&mut self) {
        self.1.store(0, Ordering::Release);
    }
}

#[derive(Default, Clone, Copy)]
struct Host {
    first: i64,
    last: i64,
    first_error: i64,
    last_error: i64,
    consecutive: u64,
    failures: u64,
}
#[derive(Default)]
pub(crate) struct HostCache(Mutex<BTreeMap<IpAddr, (Host, ControlledMemoryCharge)>>);
impl HostCache {
    pub(crate) fn observe(&self, ip: IpAddr, error: Option<std::io::ErrorKind>) {
        if !super::perf_setup::enabled() || error == Some(std::io::ErrorKind::Interrupted) {
            return;
        }
        let now = chrono::Utc::now().timestamp_micros();
        let mut cache = self.0.lock();
        if !cache.contains_key(&ip) {
            let charge = if cache.len() >= 128 {
                let oldest = *cache.iter().min_by_key(|(_, (h, _))| h.last).unwrap().0;
                cache.remove(&oldest).unwrap().1
            } else {
                let Some(c) = ControlledMemoryCharge::try_observation(
                    2 * std::mem::size_of::<(IpAddr, Host, ControlledMemoryCharge)>(),
                ) else {
                    return;
                };
                c
            };
            cache.insert(
                ip,
                (
                    Host {
                        first: now,
                        ..Default::default()
                    },
                    charge,
                ),
            );
        }
        let h = &mut cache.get_mut(&ip).unwrap().0;
        h.last = now;
        if error.is_some() {
            h.consecutive = h.consecutive.saturating_add(1);
            h.failures = h.failures.saturating_add(1);
            if h.first_error == 0 {
                h.first_error = now;
            }
            h.last_error = now;
        } else {
            h.consecutive = 0;
        }
    }
    pub(super) fn reset(&self) {
        self.0.lock().clear();
    }
    fn rows(&self) -> Vec<Vec<Value>> {
        let snapshot = self
            .0
            .lock()
            .iter()
            .map(|(ip, (h, _))| (*ip, *h))
            .collect::<Vec<_>>();
        snapshot
            .into_iter()
            .map(|(ip, h)| {
                let mut row = vec![Null; 29];
                row[0] = Value::String(ip.to_string());
                row[2] = s("NO");
                row[3] = UInt(h.consecutive);
                row[14] = UInt(h.failures);
                for (v, t) in
                    row[25..]
                        .iter_mut()
                        .zip([h.first, h.last, h.first_error, h.last_error])
                {
                    *v = timestamp(t);
                }
                row
            })
            .collect()
    }
}
fn s(v: &str) -> Value {
    Value::String(v.to_owned())
}
fn timestamp(us: i64) -> Value {
    if us == 0 {
        return Null;
    }
    chrono::DateTime::from_timestamp_micros(us).map_or(Null, |t| {
        Value::String(
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S%.6f")
                .to_string(),
        )
    })
}
pub(super) fn rows(
    db: &Database,
    registry: &SessionRegistry,
    table: &str,
) -> Result<Vec<Vec<Value>>, QueryError> {
    if table == "log_status" {
        if !info::can_view_dynamic_metadata(db, "BACKUP_ADMIN") {
            return Err(crate::error::catalog::ER_SPECIFIC_ACCESS_DENIED_ERROR
                .error("Access denied. BACKUP_ADMIN is required to inspect log_status"));
        }
        return log_status(db);
    }
    if !info::can_view_process_metadata(db) {
        return Ok(vec![]);
    }
    Ok(match table {
        "host_cache" => registry.hosts_seen.rows(),
        "cond_instances" => db
            .diagnostic_conditions()
            .into_iter()
            .map(|(name, id)| vec![s(name), UInt(id)])
            .collect(),
        "mutex_instances" => {
            let (id, owner) = registry.status_mutex_snapshot();
            vec![vec![
                s("wait/synch/mutex/sql/LOCK_status"),
                UInt(id),
                owner.map_or(Null, UInt),
            ]]
        }
        "rwlock_instances" => {
            let (id, writer, readers) = super::sysvar::registry().provenance_lock_snapshot();
            vec![vec![
                s("wait/synch/rwlock/sql/LOCK_system_variables_hash"),
                UInt(id),
                writer.map_or(Null, UInt),
                UInt(readers),
            ]]
        }
        "replication_applier_status_by_coordinator" => coordinators(),
        _ => unreachable!(),
    })
}

// A diagnostic sample only. Never force a checkpoint or take the commit
// gate under a SELECT. Reject moving positions after bounded retries.
fn log_status(db: &Database) -> Result<Vec<Vec<Value>>, QueryError> {
    use serde_json::json;
    let config = crate::binlog::config_snapshot();
    let snapshot = || -> Result<_, QueryError> {
        let bin = if crate::binlog::enabled() {
            Some(crate::binlog::current_status_snapshot()?.position)
        } else {
            None
        };
        let (executed, _) = crate::binlog::gtid_snapshot(db)?;
        let mut channels = vec![];
        if let Some(manager) = crate::replication::global_manager() {
            for (cfg, st) in manager.snapshot_all_channels() {
                channels.push((cfg.channel, st.relay_log_file, st.relay_log_pos));
            }
            channels.sort_unstable();
        }
        Ok((bin, executed, channels, db.diagnostic_wal_positions()))
    };
    let mut first = snapshot()?;
    for _ in 0..3 {
        super::cancel::check_cancelled()?;
        let second = snapshot()?;
        if first == second {
            let (pos, executed, channels, (last, durable)) = second;
            let mut local = json!({"gtid_executed":executed});
            if let Some(bin) = pos {
                local["binary_log_file"] = json!(bin.file);
                local["binary_log_position"] = json!(bin.position);
            }
            let channels = channels
                .into_iter()
                .map(|(name, file, pos)| {
                    json!({
                        "channel_name": name,
                        "relay_log_file": file,
                        "relay_log_position": pos
                    })
                })
                .collect::<Vec<_>>();
            let replication = json!({"channels":channels});
            let storage = json!({"WB":{"last_reserved_lsn":last,"durable_lsn":durable}});
            return Ok(vec![vec![
                Value::String(config.server_uuid),
                Value::Json(super::json::from_serde(&local)),
                Value::Json(super::json::from_serde(&replication)),
                Value::Json(super::json::from_serde(&storage)),
            ]]);
        }
        first = second;
    }
    Err(crate::error::catalog::ER_SIGNAL_EXCEPTION
        .error("Log positions changed during sampling. Retry the diagnostic query"))
}

fn coordinators() -> Vec<Vec<Value>> {
    let Some(manager) = crate::replication::global_manager() else {
        return vec![];
    };
    manager
        .snapshot_all_channels()
        .into_iter()
        .filter_map(|(_, st)| coordinator_row(&st))
        .collect()
}
fn coordinator_row(st: &crate::replication::ReplicationStatus) -> Option<Vec<Value>> {
    let c = st.workers.coordinator()?;
    let error = c.error.as_ref();
    let secs = |n: u64| timestamp(n.saturating_mul(1_000_000).min(i64::MAX as u64) as i64);
    Some(vec![
        s(&st.channel),
        c.thread_id.map_or(Null, |id| UInt(id.into())),
        s(if c.running { "ON" } else { "OFF" }),
        UInt(error.map_or(0, |e| e.code as u64)),
        s(error.map_or("", |e| &e.message)),
        secs(error.map_or(0, |e| e.at_unix_secs)),
        s(&c.last_applied),
        Null,
        secs(c.last_source_commit_secs),
        timestamp(c.last_started_us as i64),
        timestamp(c.ended_us as i64),
        s(&c.applying),
        Null,
        secs(c.source_commit_secs),
        timestamp(c.started_us as i64),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn live_instances_share_opaque_ids_and_release_observations() {
        let rw = ObservedRwLock::<u32>::default();
        let id = rw.snapshot().0;
        let a = rw.read();
        let b = rw.read();
        assert_eq!(rw.snapshot(), (id, None, 2));
        drop(b);
        assert_eq!(rw.snapshot().2, 1);
        drop(a);
        assert_eq!(rw.snapshot().2, 0);
        *rw.write() = 12;
        assert_eq!(*rw.read(), 12);
        let m = ObservedMutex::<u32>::default();
        let token = m.snapshot().0;
        *m.lock() = 3;
        assert_eq!(m.snapshot(), (token, None));
        assert_ne!(token, id);
    }
    #[test]
    fn host_windows_reset_streaks_bound_capacity_and_truncate() {
        let cache = HostCache::default();
        let ip = IpAddr::from([127, 0, 0, 1]);
        cache.observe(ip, Some(std::io::ErrorKind::TimedOut));
        assert_eq!(cache.rows()[0][3], UInt(1));
        cache.observe(ip, None);
        let row = &cache.rows()[0];
        assert_eq!((row.len(), &row[3], &row[14]), (29, &UInt(0), &UInt(1)));
        assert_ne!(row[27], Null);
        for n in 1..200 {
            cache.observe(IpAddr::from([192, 0, 2, n]), None);
        }
        assert_eq!(cache.rows().len(), 128);
        cache.reset();
        assert!(cache.rows().is_empty());
    }
    #[test]
    fn coordinator_only_reports_real_dispatch_and_preserves_last_success() {
        let st = crate::replication::ReplicationStatus::default();
        assert!(coordinator_row(&st).is_none());
        st.workers.update(|w| {
            w[0].running = true;
            w[0].thread_id = Some(909);
        });
        st.workers.dispatch_start(Some("test:10"), 123);
        let row = coordinator_row(&st).unwrap();
        assert_eq!(row.len(), 15);
        assert_eq!(
            (&row[1], &row[2], &row[11]),
            (&UInt(909), &s("ON"), &s("test:10"))
        );
        st.workers.dispatch_finish(None);
        st.workers.dispatch_start(Some("test:11"), 124);
        st.workers
            .dispatch_finish(Some(crate::replication::ReplThreadError {
                code: 1105,
                message: "closed".into(),
                at_unix_secs: 125,
            }));
        let row = coordinator_row(&st).unwrap();
        assert_eq!(row[3], UInt(1105));
        assert_eq!(row[6], s("test:10"));
        assert_eq!(row[11], s(""));
        assert_ne!(row[10], Null);
        assert_eq!(row[14], Null);
    }
}
