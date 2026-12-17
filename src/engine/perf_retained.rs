//! Published retained cache footprints. A nonempty cache snapshot is one
//! allocation. Replacement releases the prior snapshot before installing it.
//! Never attribute shared buffer pages or process peaks to individual users.
use super::executor::mem_budget::{
    ControlledMemoryCategory as Category, ControlledMemoryCharge as Charge,
};
use crate::types::{QueryError, Value};
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

const NAMES: [&str; 3] = [
    "memory/wodenbase/protocol_prepared",
    "memory/wodenbase/sql_prepared",
    "memory/wodenbase/cte_cache",
];
#[derive(Clone, Copy, Default)]
struct Gauge {
    alloc: u64,
    free: u64,
    allocated: u64,
    freed: u64,
    current: u64,
    count: u64,
    high: u64,
    high_count: u64,
    low: u64,
    low_count: u64,
}
impl Gauge {
    fn replace(&mut self, old: u64, new: u64) {
        if old > 0 {
            self.free = self.free.saturating_add(1);
            self.freed = self.freed.saturating_add(old);
            self.current = self.current.saturating_sub(old);
            self.count = self.count.saturating_sub(1);
            self.low = self.low.min(self.current);
            self.low_count = self.low_count.min(self.count);
        }
        if new > 0 {
            self.alloc = self.alloc.saturating_add(1);
            self.allocated = self.allocated.saturating_add(new);
            self.current = self.current.saturating_add(new);
            self.count = self.count.saturating_add(1);
            self.high = self.high.max(self.current);
            self.high_count = self.high_count.max(self.count);
        }
    }
    fn rebase(&mut self) {
        *self = Self {
            current: self.current,
            count: self.count,
            alloc: self.count,
            allocated: self.current,
            high: self.current,
            low: self.current,
            high_count: self.count,
            low_count: self.count,
            ..Self::default()
        };
    }
}
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Thread(u32),
    Account(String, String),
    User(String),
    Host(String),
}
impl Key {
    fn matches(&self, scope: &str) -> bool {
        matches!(
            (self, scope),
            (Self::Thread(_), "thread")
                | (Self::Account(..), "account")
                | (Self::Host(_), "host")
                | (Self::User(_), "user")
        )
    }
    fn prefix(&self) -> Vec<Value> {
        match self {
            Self::Thread(id) => vec![Value::UInt((*id).into())],
            Self::Account(u, h) => vec![Value::String(u.clone()), Value::String(h.clone())],
            Self::Host(v) | Self::User(v) => vec![Value::String(v.clone())],
        }
    }
}
struct Owner {
    keys: [Key; 4],
    sizes: [u64; 3],
    _charge: Charge,
}
struct Group {
    stats: [Gauge; 3],
    _charge: Charge,
}
#[derive(Default)]
struct State {
    owners: BTreeMap<u32, Owner>,
    groups: BTreeMap<Key, Group>,
}
#[derive(Default)]
pub(crate) struct Retained {
    state: Mutex<State>,
    lost: AtomicU64,
}
impl Retained {
    pub(crate) fn lost(&self) -> u64 {
        self.lost.load(Ordering::Relaxed)
    }
    pub(crate) fn set(&self, id: u32, user: &str, host: &str, sizes: [u64; 3]) {
        if !super::perf_setup::enabled() {
            return;
        }
        let mut state = self.state.lock();
        let State { owners, groups } = &mut *state;
        if !owners.contains_key(&id) {
            if sizes == [0; 3] {
                return;
            }
            let host = super::session_registry::normalize_status_host(host);
            let keys = [
                Key::Thread(id),
                Key::Account(user.into(), host.clone()),
                Key::User(user.into()),
                Key::Host(host.clone()),
            ];
            let Some(charge) = Charge::try_observation(1024 + user.len() * 2 + host.len() * 2)
            else {
                self.lost.fetch_add(1, Ordering::Relaxed);
                return;
            };
            let mut pending = Vec::new();
            for key in &keys {
                if groups.contains_key(key) {
                    continue;
                }
                let Some(c) = (groups.len() + pending.len() < 65536)
                    .then(|| Charge::try_observation(1024 + user.len() + host.len()))
                    .flatten()
                else {
                    self.lost.fetch_add(1, Ordering::Relaxed);
                    return;
                };
                pending.push((
                    key.clone(),
                    Group {
                        stats: Default::default(),
                        _charge: c,
                    },
                ));
            }
            groups.extend(pending);
            owners.insert(
                id,
                Owner {
                    keys,
                    sizes: [0; 3],
                    _charge: charge,
                },
            );
        }
        let owner = owners.get_mut(&id).unwrap();
        for (index, &size) in sizes.iter().enumerate() {
            let old = owner.sizes[index];
            if old != size {
                for k in &owner.keys {
                    groups.get_mut(k).unwrap().stats[index].replace(old, size);
                }
            }
        }
        owner.sizes = sizes;
    }
    pub(crate) fn retire(&self, id: u32) {
        let mut state = self.state.lock();
        if let Some(owner) = state.owners.remove(&id) {
            for k in &owner.keys[1..] {
                for (g, n) in state
                    .groups
                    .get_mut(k)
                    .unwrap()
                    .stats
                    .iter_mut()
                    .zip(owner.sizes)
                {
                    g.replace(n, 0);
                }
            }
            state.groups.remove(&Key::Thread(id));
        }
    }
    pub(crate) fn reset(&self, scope: &str) {
        let mut state = self.state.lock();
        let State { owners, groups } = &mut *state;
        let active: std::collections::BTreeSet<_> = owners
            .values()
            .flat_map(|o| o.keys.iter())
            .filter(|k| k.matches(scope))
            .collect();
        groups.retain(|key, group| {
            if !key.matches(scope) {
                return true;
            }
            for stat in &mut group.stats {
                stat.rebase();
            }
            active.contains(key)
        });
    }
    pub(crate) fn rows(&self, scope: &str) -> Result<Vec<Vec<Value>>, QueryError> {
        let mut charge = Charge::try_new(Category::SystemMetadata, 0)?;
        let snapshot = loop {
            let state = self.state.lock();
            let len = state.groups.keys().filter(|k| k.matches(scope)).count();
            let size = len.saturating_mul(4096);
            if size <= charge.bytes() {
                break state
                    .groups
                    .iter()
                    .filter(|(k, _)| k.matches(scope))
                    .map(|(k, g)| (k.clone(), g.stats))
                    .collect::<Vec<_>>();
            }
            drop(state);
            super::cancel::check_cancelled()?;
            charge.try_grow(size - charge.bytes())?;
        };
        let mut rows = Vec::new();
        for (k, stats) in snapshot {
            super::cancel::check_cancelled()?;
            for (name, g) in NAMES.into_iter().zip(stats) {
                if g.alloc == 0 && g.free == 0 {
                    continue;
                }
                let mut r = k.prefix();
                r.push(Value::String(name.into()));
                r.extend([g.alloc, g.free, g.allocated, g.freed].map(Value::UInt));
                r.extend(
                    [g.low_count, g.count, g.high_count, g.low, g.current, g.high]
                        .map(|v| Value::Int(v.min(i64::MAX as u64) as i64)),
                );
                rows.push(r);
            }
        }
        Ok(rows)
    }
}

pub(super) fn scope(name: &str) -> Option<&str> {
    name.strip_prefix("memory_summary_by_")?
        .strip_suffix("_by_event_name")
        .filter(|v| matches!(*v, "thread" | "user" | "host" | "account"))
}
