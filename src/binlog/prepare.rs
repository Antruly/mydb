//! Move row conversion and optional spooling out of the ordered SCN gate.
//! The caller already owns the transaction. Keep an empty reservation in
//! pending until staging succeeds so RESET cannot pass an encoder in flight.
use super::*;
use crate::engine::executor::mem_budget::{ControlledMemoryCategory, ControlledMemoryCharge};

const SPOOL_THRESHOLD: usize = 8 * 1024 * 1024;

enum Body {
    Memory(Vec<(u8, Vec<u8>, bool)>, Frames, ControlledMemoryCharge),
    File(Arc<EncodedSpool>),
}

pub(crate) struct Prepared<'a> {
    lease: PendingBinlogLease<'a>,
    body: Body,
}

impl BinlogSourceManager {
    pub(crate) fn prepare_txn_commit(
        &self,
        txn_id: u64,
    ) -> Result<Option<Prepared<'_>>, QueryError> {
        if let Some(message) = self.group_sync.state.lock().fatal_error.clone() {
            return Err(io_error(std::io::Error::other(message)));
        }
        let pending = {
            let mut state = self.state.lock();
            let Some(pending) = state.pending.get_mut(&txn_id) else {
                return Ok(None);
            };
            if pending.ops.is_empty() {
                state.pending.remove(&txn_id);
                return Ok(None);
            }
            std::mem::replace(
                pending,
                PendingBinlogTxn {
                    ops: Vec::new(),
                    memory_charge: ControlledMemoryCharge::try_new(
                        ControlledMemoryCategory::BinlogTransient,
                        0,
                    )?,
                },
            )
        };
        let lease = PendingBinlogLease {
            manager: self,
            txn_id,
            pending: Some(pending),
        };
        let pending = lease.pending.as_ref().unwrap();
        let body = if let [BinlogTxnOp::Spool { spool }] = pending.ops.as_slice() {
            Body::File(Arc::clone(spool))
        } else if pending.memory_charge.bytes() >= SPOOL_THRESHOLD
            && pending.ops.iter().all(|op| {
                matches!(
                    op,
                    BinlogTxnOp::Write { .. }
                        | BinlogTxnOp::Update { .. }
                        | BinlogTxnOp::Delete { .. }
                )
            })
        {
            let spool = EncodedSpool::create(self.dir.parent().expect("binlog directory"), 0)?;
            for op in &pending.ops {
                crate::engine::cancel::check_cancelled()?;
                spool.append(&self.config, op)?;
            }
            Body::File(spool)
        } else {
            // Cover the encoded body and the immutable framed chunks which
            // coexist until handoff. No reservations under COMMIT_GATE.
            let mut charge = ControlledMemoryCharge::try_new(
                ControlledMemoryCategory::BinlogTransient,
                pending.memory_charge.bytes(),
            )?;
            let mut encoded = encode_pending_ops(&pending.ops)?;
            let required = encoded.iter().fold(512usize, |total, (_, bytes, _)| {
                total
                    .saturating_add(bytes.capacity())
                    .saturating_add(bytes.len())
                    .saturating_add(256)
            });
            if required > charge.bytes() {
                charge.try_grow(required - charge.bytes())?;
            }
            let frames = Frames::new(&self.config, &mut encoded)?;
            if frames.payload_bytes != 0 {
                FRAMED.fetch_add(frames.payload_bytes, Ordering::Relaxed);
            }
            Body::Memory(encoded, frames, charge)
        };
        Ok(Some(Prepared { lease, body }))
    }
}

/// Keep the original images alive through staging so any error can restore
/// them. After handoff the caller releases them outside the ordered gate.
pub(crate) struct StagedInput {
    _txn: PendingBinlogTxn,
}

impl Prepared<'_> {
    pub(crate) fn stage(mut self, scn: u64) -> Result<(BinlogCommit, StagedInput), QueryError> {
        let manager = self.lease.manager;
        let txn_id = self.lease.txn_id;
        let staged = match self.body {
            Body::File(spool) => {
                let commit = manager.stage_spooled_txn_commit(spool, scn)?;
                manager.state.lock().pending.remove(&txn_id);
                commit
            }
            Body::Memory(body, frames, mut charge) => {
                let mut staged = manager.stage_prepared_txn_commit(
                    body,
                    frames,
                    scn,
                    current_durable_cleanup(txn_id),
                    Some(txn_id),
                )?;
                let retained = staged
                    .chunks
                    .iter()
                    .map(|chunk| chunk.bytes.len() + 2 * std::mem::size_of::<BinlogEventChunk>())
                    .sum();
                charge.shrink(charge.bytes().saturating_sub(retained));
                staged._staged_memory = Some(charge);
                staged
            }
        };
        let input = StagedInput {
            _txn: self
                .lease
                .pending
                .take()
                .expect("active staging reservation"),
        };
        Ok((staged, input))
    }
}

// Large row payloads can be assembled before we know their byte positions.
// Keep the slot in the event list so transaction_length still accounts for
// each header and trailer exactly once.
#[derive(Default)]
pub(super) struct Frames {
    queue: std::collections::VecDeque<Frame>,
    pub(super) payload_bytes: u64,
}
struct Frame {
    index: usize,
    bytes: Vec<u8>,
    checksum: Option<Hasher>,
}
impl Frames {
    pub(super) fn new(
        config: &BinlogConfig,
        events: &mut [(u8, Vec<u8>, bool)],
    ) -> Result<Self, QueryError> {
        let mut frames = Self::default();
        for (index, (kind, body, force)) in events.iter_mut().enumerate() {
            if body.len() < 32768
                || !matches!(
                    *kind,
                    WRITE_ROWS_EVENT_V2 | UPDATE_ROWS_EVENT_V2 | DELETE_ROWS_EVENT_V2
                )
            {
                continue;
            }
            let size = encoded_event_size(config, body.len(), *force)? as usize;
            let mut bytes = Vec::with_capacity(size);
            bytes.resize(EVENT_HEADER_LEN as usize, 0);
            bytes.extend_from_slice(body);
            let checksum = (*force || config.checksum == BinlogChecksum::Crc32).then(|| {
                let mut hasher = Hasher::new();
                hasher.update(body);
                hasher
            });
            frames.payload_bytes += body.len() as u64;
            *body = Vec::new();
            // Row transactions always start with GTID and BEGIN.
            frames.queue.push_back(Frame {
                index: index + 2,
                bytes,
                checksum,
            });
        }
        Ok(frames)
    }

    pub(super) fn take(
        &mut self,
        index: usize,
        config: &BinlogConfig,
        kind: u8,
        start: u64,
    ) -> Option<Vec<u8>> {
        if self.queue.front()?.index != index {
            return None;
        }
        let Frame {
            mut bytes,
            checksum,
            ..
        } = self.queue.pop_front()?;
        let len = bytes.len() + 4 * usize::from(checksum.is_some());
        let header = &mut bytes[..EVENT_HEADER_LEN as usize];
        header.copy_from_slice(&event_header(
            config,
            kind,
            current_unix_seconds(),
            start,
            len,
        ));
        if let Some(crc) = checksum {
            let mut hasher = Hasher::new();
            hasher.update(header);
            hasher.combine(&crc);
            bytes.extend_from_slice(&hasher.finalize().to_le_bytes());
        }
        Some(bytes)
    }
}

// Nanosecond totals plus power-of-two microsecond buckets. Publish after
// unlocking: contention on metrics must never extend the ordered section.
struct Timing {
    nanos: AtomicU64,
    bins: [AtomicU64; 24],
}
impl Timing {
    const fn new() -> Self {
        Self {
            nanos: AtomicU64::new(0),
            bins: [const { AtomicU64::new(0) }; 24],
        }
    }
    fn add(&self, d: std::time::Duration) {
        self.nanos.fetch_add(d.as_nanos() as u64, Ordering::Relaxed);
        let i = (u128::BITS - d.as_micros().leading_zeros()) as usize;
        self.bins[i.min(self.bins.len() - 1)].fetch_add(1, Ordering::Relaxed);
    }
    fn show(&self, out: &mut Vec<(String, String)>, name: &str) {
        out.push((
            format!("Wb_binlog_{name}_ns"),
            self.nanos.load(Ordering::Relaxed).to_string(),
        ));
        let counts = self
            .bins
            .iter()
            .map(|n| n.load(Ordering::Relaxed).to_string())
            .collect::<Vec<_>>()
            .join(",");
        out.push((format!("Wb_binlog_{name}_buckets"), counts));
    }
}
static ENCODE: Timing = Timing::new();
static WAIT: Timing = Timing::new();
static HOLD: Timing = Timing::new();
static FRAMED: AtomicU64 = AtomicU64::new(0);
pub(crate) fn record(start: Instant, ready: Instant, acquired: Instant) {
    let end = Instant::now();
    ENCODE.add(ready.duration_since(start));
    WAIT.add(acquired.duration_since(ready));
    HOLD.add(end.duration_since(acquired));
}
pub(super) fn timing_status(out: &mut Vec<(String, String)>) {
    ENCODE.show(out, "prepare");
    WAIT.show(out, "commit_gate_wait");
    HOLD.show(out, "commit_gate_hold");
    out.push((
        "Wb_binlog_preframed_bytes".into(),
        FRAMED.load(Ordering::Relaxed).to_string(),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preframed_rows_match_reference_crc_size_position_and_length() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = super::super::tests::test_config(dir.path());
        for mode in [BinlogChecksum::Crc32, BinlogChecksum::None] {
            cfg.checksum = mode;
            for (kind, len) in [
                (WRITE_ROWS_EVENT_V2, 32768),
                (DELETE_ROWS_EVENT_V2, 32769),
                (UPDATE_ROWS_EVENT_V2, 262144),
            ] {
                let data: Vec<_> = (0..len).map(|i| (i * 53) as u8).collect();
                let mut events = vec![
                    (TABLE_MAP_EVENT, vec![1; 15], false),
                    (kind, data.clone(), false),
                ];
                let size = encoded_event_bytes(&cfg, &events).unwrap();
                let mut frames = Frames::new(&cfg, &mut events).unwrap();
                assert_eq!(
                    size,
                    encoded_event_bytes(&cfg, &events).unwrap() + frames.payload_bytes
                );
                assert!(frames.take(2, &cfg, TABLE_MAP_EVENT, 41).is_none());
                let bytes = frames.take(3, &cfg, kind, 113).unwrap();
                let ts = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
                assert_eq!(
                    bytes,
                    encode_event_with_timestamp(&cfg, kind, ts, 113, &data, false)
                );
                assert_eq!(
                    u32::from_le_bytes(bytes[13..17].try_into().unwrap()) as usize,
                    113 + bytes.len()
                );
            }
        }
    }
}
