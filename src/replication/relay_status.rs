//! On-demand, per-channel relay diagnostics. The MySQL status column order
//! stays fixed. No extra per-transaction queue is maintained during apply.
use super::*;
use crate::types::{Column, ColumnType};

pub(super) fn columns() -> Vec<Column> {
    [
        "Channel_name",
        "Received_bytes",
        "Durable_bytes",
        "Applied_bytes",
        "Pending_bytes",
        "Pending_transactions",
        "Oldest_pending_seconds",
        "Connection_compression",
        "Relay_segments",
        "Reclaimed_bytes",
        "Apply_workers",
        "Parallel_waves",
        "Parallel_transactions",
        "Max_parallel_width",
    ]
    .into_iter()
    .enumerate()
    .map(|(index, name)| Column {
        source: Default::default(),
        name: name.into(),
        column_type: if index == 0 || index == 7 {
            ColumnType::VarString
        } else {
            ColumnType::LongLong
        },
    })
    .collect()
}

pub(super) fn show(sql: &str) -> Result<QueryResponse, QueryError> {
    let filter = super::sql::parse_relay_status(sql)?;
    let mut rows = Vec::new();
    if let Some(manager) = global_manager() {
        let mut channels: Vec<_> = manager
            .channels
            .lock()
            .map_err(|_| relay_lock_error())?
            .iter()
            .filter(|(name, _)| filter.as_ref().is_none_or(|want| want == *name))
            .map(|(name, runtime)| (name.clone(), Arc::clone(runtime)))
            .collect();
        channels.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for (name, runtime) in channels {
            rows.push(snapshot(&manager.data_dir, &name, &runtime)?);
        }
    }
    Ok(QueryResponse::ResultSet(ResultSet {
        columns: columns(),
        rows,
    }))
}

fn snapshot(dir: &Path, name: &str, runtime: &ChannelRuntime) -> Result<Vec<Value>, QueryError> {
    let _lease = runtime.relay_readers.read();
    let mut row = window(dir, name, runtime)?;
    let status = runtime.status.lock().map_err(|_| relay_lock_error())?;
    row.push(
        status
            .negotiated_compression
            .as_ref()
            .filter(|_| status.running)
            .map_or(Value::Null, |s| Value::String(s.clone())),
    );
    row.extend([
        Value::UInt(status.relay_starts.len() as u64),
        Value::UInt(status.relay_starts[0]),
    ]);
    row.extend([
        Value::UInt(runtime.flush_policy.workers as u64),
        Value::UInt(status.parallel_waves),
        Value::UInt(status.parallel_transactions),
        Value::UInt(status.parallel_width),
    ]);
    Ok(row)
}

fn window(dir: &Path, name: &str, runtime: &ChannelRuntime) -> Result<Vec<Value>, QueryError> {
    // Keep only a shared read lease during I/O. Writers may rotate freely.
    let base = relay_log_path(dir, name);
    let (starts, disk, received, applied, gate, cold) = {
        let writer = runtime
            .relay_writer
            .lock()
            .map_err(|_| relay_lock_error())?;
        let (applied, starts) = {
            let s = runtime.status.lock().map_err(|_| relay_lock_error())?;
            (s.relay_log_pos, s.relay_starts.clone())
        };
        let gate = *runtime.relay_gate.lock().map_err(|_| relay_lock_error())?;
        let disk = segments::size(&base, &starts)?;
        let buffered = writer
            .as_ref()
            .map_or(0, |(out, _)| out.buffer().len() as u64);
        let cold = writer.is_none() && gate.durable_offset == 0 && disk > 0;
        (
            starts,
            disk,
            disk.saturating_add(buffered),
            applied,
            gate,
            cold,
        )
    };
    let durable = gate.durable_offset;
    if applied > disk || durable > disk || (!cold && applied > durable) {
        return Err(
            crate::error::catalog::ER_GET_ERRNO.error("relay progress exceeds available history")
        );
    }
    let mut row = vec![
        Value::String(name.to_owned()),
        Value::UInt(received),
        if cold {
            Value::Null
        } else {
            Value::UInt(durable)
        },
        Value::UInt(applied),
    ];
    if cold {
        // Startup has not validated the old file's last complete transaction.
        row.extend([Value::Null, Value::Null, Value::Null]);
        return Ok(row);
    }
    let mut count = 0u64;
    let mut oldest = None;
    if applied < durable {
        let mut offset = applied;
        let mut reader = BufReader::new(segments::Reader::new(&base, starts, offset, durable)?);
        let mut context = relay_frame::Context::default();
        while offset < durable {
            crate::engine::cancel::check_cancelled()?;
            let mut memory = relay_frame::memory()?;
            let (record, bytes) = context
                .read(&mut reader, durable - offset, &mut memory)?
                .ok_or_else(|| {
                    crate::error::catalog::ER_GET_ERRNO
                        .error("incomplete frame inside durable relay window")
                })?;
            offset += bytes;
            if offset == durable && !record.boundary() {
                return Err(crate::error::catalog::ER_GET_ERRNO
                    .error("durable relay window ends within a transaction"));
            }
            let ts = match record.op {
                RelayOp::TxnCommit { commit_ts, .. } => commit_ts,
                RelayOp::Ddl {
                    transactional: false,
                    source_ts,
                    ..
                }
                | RelayOp::XaPrepare { source_ts, .. }
                | RelayOp::XaFinish { source_ts, .. } => source_ts,
                _ => continue,
            };
            count += 1;
            oldest.get_or_insert(ts);
        }
    }
    if runtime
        .relay_gate
        .lock()
        .map_err(|_| relay_lock_error())?
        .io_generation
        != gate.io_generation
    {
        return Err(crate::error::catalog::ER_GET_ERRNO
            .error("relay changed during status scan, retry the request"));
    }
    row.extend([
        Value::UInt(durable - applied),
        Value::UInt(count),
        oldest
            .and_then(seconds_behind)
            .map_or(Value::Null, Value::UInt),
    ]);
    Ok(row)
}
