//! A short-lived subscription receives completed instrumented statements
//! without mutating global setup or competing for the shared history ring.
use super::*;
use crate::engine::executor::mem_budget::{ControlledMemoryCategory, ControlledMemoryCharge};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
pub(crate) type TraceRow = ((u64, u64), u64, Arc<str>);
pub(crate) const MAX_EVENTS: usize = 1024;
const MAX_READERS: usize = 16;

#[derive(Default)]
pub(crate) struct Hub {
    active: AtomicBool,
    readers: Mutex<Vec<Arc<Reader>>>,
}
struct Reader {
    thread: Option<u64>,
    digest: Option<String>,
    state: Mutex<State>,
}
#[derive(Default)]
struct State {
    events: Vec<TraceRow>,
    overflow: bool,
    totals: [u64; 8],
}
pub(super) struct Subscription<'a> {
    hub: &'a Hub,
    reader: Arc<Reader>,
    _charge: ControlledMemoryCharge,
}
impl Drop for Subscription<'_> {
    fn drop(&mut self) {
        let mut readers = self.hub.readers.lock();
        readers.retain(|r| !Arc::ptr_eq(r, &self.reader));
        self.hub
            .active
            .store(!readers.is_empty(), Ordering::Release);
    }
}
impl Hub {
    pub(super) fn subscribe(
        &self,
        thread: Option<u64>,
        digest: Option<String>,
    ) -> Result<Subscription<'_>, QueryError> {
        if !super::super::perf_setup::enabled()
            || !super::super::perf_setup::global_instrumentation_enabled()
            || !super::super::perf_setup::thread_instrumentation_enabled()
        {
            return Err(crate::error::catalog::ER_SIGNAL_EXCEPTION
                .error("Statement instrumentation must be enabled for live sampling"));
        }
        let trace = thread.is_some() || digest.is_some();
        let bytes = 512
            + digest.as_ref().map_or(0, String::len)
            + if trace { MAX_EVENTS * (4096 + 160) } else { 0 };
        let charge =
            ControlledMemoryCharge::try_new(ControlledMemoryCategory::SystemMetadata, bytes)?;
        let reader = Arc::new(Reader {
            thread,
            digest,
            state: Mutex::default(),
        });
        let mut readers = self.readers.lock();
        if readers.len() >= MAX_READERS {
            return Err(crate::error::catalog::ER_SIGNAL_EXCEPTION
                .error("Too many simultaneous statement samplers"));
        }
        readers.push(reader.clone());
        self.active.store(true, Ordering::Release);
        Ok(Subscription {
            hub: self,
            reader,
            _charge: charge,
        })
    }
    pub(crate) fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
    pub(crate) fn publish(
        &self,
        key: (u64, u64),
        digest: Option<&str>,
        sql: &Arc<str>,
        metrics: [u64; 8],
    ) {
        let readers = self.readers.lock();
        for reader in readers.iter() {
            if reader.thread.is_some_and(|t| t != key.0)
                || reader
                    .digest
                    .as_ref()
                    .is_some_and(|d| !digest.is_some_and(|s| s.eq_ignore_ascii_case(d)))
            {
                continue;
            }
            let mut state = reader.state.lock();
            if reader.thread.is_none() && reader.digest.is_none() {
                for (dst, n) in state.totals.iter_mut().zip(metrics) {
                    *dst = dst.saturating_add(n);
                }
            } else if state.events.len() >= MAX_EVENTS {
                state.overflow = true;
            } else {
                state.events.push((key, metrics[1], sql.clone()));
            }
        }
    }
}
impl Subscription<'_> {
    pub(super) fn take_events(&self) -> Result<Vec<TraceRow>, QueryError> {
        let mut state = self.reader.state.lock();
        if state.overflow {
            return Err(
                crate::error::catalog::ER_SIGNAL_EXCEPTION.error("Trace exceeds 1024 events")
            );
        }
        Ok(std::mem::take(&mut state.events))
    }
    pub(super) fn counters(&self) -> [u64; 8] {
        self.reader.state.lock().totals
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scope_exit_releases_filters_and_counters() {
        let hub = Hub::default();
        let counts = hub.subscribe(None, None).unwrap();
        let target = hub.subscribe(Some(9), None).unwrap();
        let digest = hub.subscribe(None, Some("abc".into())).unwrap();
        for id in 8..11 {
            hub.publish(
                (id, 2),
                Some(if id == 8 { "ABC" } else { "DEF" }),
                &Arc::from("SELECT 1"),
                [1, 9, 0, 0, 0, 1, 1, 0],
            );
        }
        assert_eq!(counts.counters(), [3, 27, 0, 0, 0, 3, 3, 0]);
        assert_eq!(target.take_events().unwrap()[0].0, (9, 2));
        assert_eq!(digest.take_events().unwrap()[0].0, (8, 2));
        drop((counts, target, digest));
        assert!(!hub.active());
    }
}
