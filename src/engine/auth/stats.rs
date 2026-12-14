//! Fixed-cost, process-wide authentication diagnostics. Shard read-side
//! counters by thread to avoid a shared cache line on role cache hits.
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

#[derive(Clone, Copy)]
pub(crate) enum Event {
    Match,
    Candidates,
    RoleHit,
    RoleMiss,
    ColumnBind,
    IndexFallback,
    CredentialEviction,
    Publication,
}
const EVENTS: [(Event, &str); 8] = [
    (Event::Match, "account_matches"),
    (Event::Candidates, "account_candidates"),
    (Event::RoleHit, "role_cache_hits"),
    (Event::RoleMiss, "role_cache_misses"),
    (Event::ColumnBind, "column_bindings"),
    (Event::IndexFallback, "index_admission_fallbacks"),
    (Event::CredentialEviction, "credential_cache_evictions"),
    (Event::Publication, "catalog_publications"),
];

#[repr(align(128))]
struct Shard([AtomicU64; EVENTS.len()]);
static SHARDS: [Shard; 32] = [const { Shard([const { AtomicU64::new(0) }; EVENTS.len()]) }; 32];
static NEXT: AtomicUsize = AtomicUsize::new(0);
thread_local! { static SLOT: usize = NEXT.fetch_add(1, Relaxed) % SHARDS.len(); }
impl Event {
    #[inline]
    pub(crate) fn add(self, n: u64) {
        SLOT.with(|&i| {
            SHARDS[i].0[self as usize].fetch_add(n, Relaxed);
        });
    }
}

pub(crate) struct Latency {
    total_us: AtomicU64,
    buckets: [AtomicU64; 64],
}
impl Latency {
    const fn new() -> Self {
        Self {
            total_us: AtomicU64::new(0),
            buckets: [const { AtomicU64::new(0) }; 64],
        }
    }
    pub(crate) fn time(&'static self) -> Timer {
        Timer(self, Instant::now())
    }
    fn record(&self, us: u64) {
        self.total_us.fetch_add(us, Relaxed);
        // Ceil(log2(us)), with the first bucket covering 0 and 1 us.
        let slot = (u64::BITS - us.saturating_sub(1).leading_zeros()) as usize;
        self.buckets[slot.min(self.buckets.len() - 1)].fetch_add(1, Relaxed);
    }
    fn visit(&self, name: &str, emit: &mut impl FnMut(String, u64)) {
        let counts = self.buckets.each_ref().map(|b| b.load(Relaxed));
        let n = counts.iter().sum::<u64>();
        emit(format!("{name}_count"), n);
        emit(format!("{name}_total_us"), self.total_us.load(Relaxed));
        for p in [50, 95, 99] {
            let target = (u128::from(n) * p).div_ceil(100) as u64;
            let mut sum = 0;
            let mut upper = 0;
            if n != 0 {
                for (i, count) in counts.iter().enumerate() {
                    sum += count;
                    if sum >= target {
                        upper = 1u64 << i;
                        break;
                    }
                }
            }
            emit(format!("{name}_p{p}_upper_us"), upper);
        }
    }
}
pub(crate) struct Timer(&'static Latency, Instant);
impl Drop for Timer {
    fn drop(&mut self) {
        self.0
            .record(self.1.elapsed().as_micros().min(u64::MAX as u128) as u64);
    }
}

pub(crate) static WRITER_WAIT: Latency = Latency::new();
pub(crate) static VALIDATION: Latency = Latency::new();
pub(crate) static DD_COMMIT: Latency = Latency::new();
pub(crate) static PUBLISH: Latency = Latency::new();

pub(crate) fn visit(mut emit: impl FnMut(String, u64)) {
    for (event, name) in EVENTS {
        emit(
            name.into(),
            SHARDS
                .iter()
                .map(|s| s.0[event as usize].load(Relaxed))
                .sum(),
        );
    }
    for (name, h) in [
        ("writer_wait", &WRITER_WAIT),
        ("validation", &VALIDATION),
        ("dd_commit", &DD_COMMIT),
        ("publish", &PUBLISH),
    ] {
        h.visit(name, &mut emit);
    }
}

#[test]
fn percentile_bounds_cover_zero_and_power_of_two_edges() {
    let latency = Latency::new();
    let mut out = std::collections::BTreeMap::new();
    for v in [0, 1, 2, 3, 8, 9] {
        latency.record(v);
    }
    latency.visit("stage", &mut |k, v| {
        out.insert(k, v);
    });
    assert_eq!(out["stage_count"], 6);
    assert_eq!(out["stage_p50_upper_us"], 2);
    assert_eq!(out["stage_p95_upper_us"], 16);
    assert_eq!(out["stage_total_us"], 23);
}
