//! Logical progress waits. Never hold a source, channel or storage lock
//! while sleeping. The epoch closes the check-to-park race.
use super::*;
use std::time::{Duration, Instant};

static EPOCH: parking_lot::Mutex<u64> = parking_lot::Mutex::new(0);
static PROGRESS: parking_lot::Condvar = parking_lot::Condvar::new();
static WAITERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(crate) fn notify() {
    if WAITERS.load(Ordering::Acquire) != 0 {
        let mut epoch = EPOCH.lock();
        *epoch = epoch.wrapping_add(1);
        PROGRESS.notify_all();
    }
}

fn wait(
    timeout: Duration,
    expired: Value,
    mut check: impl FnMut() -> Result<Option<Value>, QueryError>,
) -> Result<Value, QueryError> {
    struct Ticket;
    impl Drop for Ticket {
        fn drop(&mut self) {
            WAITERS.fetch_sub(1, Ordering::Release);
        }
    }
    let start = Instant::now();
    WAITERS.fetch_add(1, Ordering::AcqRel);
    let _ticket = Ticket;
    loop {
        crate::engine::cancel::check_cancelled()?;
        let seen = *EPOCH.lock();
        if let Some(value) = check()? {
            return Ok(value);
        }
        let mut pause = Duration::from_millis(25);
        if !timeout.is_zero() {
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Ok(expired);
            }
            pause = pause.min(remaining);
        }
        let mut current = EPOCH.lock();
        if *current == seen {
            PROGRESS.wait_for(&mut current, pause);
        }
    }
}

pub(crate) fn executed(request: &str, timeout: Duration) -> Result<Value, QueryError> {
    let requested = crate::gtid::validate_set(request)?;
    if requested.is_empty() {
        return Ok(Value::Int(0));
    }
    wait(timeout, Value::Int(1), || {
        let receiver = global_manager()
            .map(|r| r.executed_gtid_set())
            .transpose()?
            .unwrap_or_default();
        let available = crate::gtid::union(&crate::binlog::published_gtids(), &receiver);
        Ok(crate::binlog::gtid_subset(&requested, &available).then_some(Value::Int(0)))
    })
}

pub(crate) fn position(
    file: &str,
    pos: u64,
    channel: &str,
    timeout: Duration,
) -> Result<Value, QueryError> {
    let Some(manager) = global_manager() else {
        return Ok(Value::Null);
    };
    let channel = if channel.is_empty() {
        DEFAULT_CHANNEL
    } else {
        channel
    };
    let Some((base, n)) = file.rsplit_once('.') else {
        return Ok(Value::Null);
    };
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(Value::Null);
    }
    let mut first = None;
    let mut previous = None;
    wait(timeout, Value::Int(-1), || {
        let runtime = manager
            .channels
            .lock()
            .map_err(|_| relay_lock_error())?
            .get(channel)
            .cloned();
        let Some(runtime) = runtime else {
            return Ok(Some(Value::Null));
        };
        if previous
            .as_ref()
            .is_some_and(|old| !Arc::ptr_eq(old, &runtime))
        {
            return Ok(Some(Value::Null));
        }
        previous = Some(Arc::clone(&runtime));
        let status = runtime.status.lock().map_err(|_| relay_lock_error())?;
        if !status.sql_running {
            return Ok(Some(Value::Null));
        }
        let applied = *first.get_or_insert(status.applied_events);
        let current = &status.exec_source_log_file;
        if current.is_empty() {
            return Ok(None);
        }
        if !current
            .rsplit_once('.')
            .is_some_and(|(prefix, _)| prefix == base)
            || status.applied_events < applied
        {
            return Ok(Some(Value::Null));
        }
        Ok(
            crate::binlog::binlog_pos_ge((current, status.exec_source_log_pos), (file, pos.max(4)))
                .then(|| Value::Int((status.applied_events - applied).min(i64::MAX as u64) as i64)),
        )
    })
}
