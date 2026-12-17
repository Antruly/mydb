//! Native lock diagnostics. Preserve the distinction between metadata
//! tickets and storage wait-for edges. A stale or unattributed transaction
//! is never associated with a different live connection.
use super::{mysql_time_value, now_ms, s};
use crate::engine::session_registry::{ProcessInfo, SessionRegistry};
use crate::storage::Database;
use crate::types::{QueryError, Value};
use std::collections::HashMap;

fn query(process: Option<&ProcessInfo>, raw: bool) -> Value {
    match process.and_then(|p| p.info.as_ref()) {
        None => Value::Null,
        Some(text) if raw => s(text),
        Some(text) => Value::String(crate::engine::expr::truncate_statement(text, 64)),
    }
}

fn account(process: Option<&ProcessInfo>) -> Value {
    process
        .map(|p| s(&format!("{}@{}", p.user, p.host)))
        .unwrap_or(Value::Null)
}

fn commands(id: u64) -> [Value; 2] {
    [s(&format!("KILL QUERY {id}")), s(&format!("KILL {id}"))]
}

fn elapsed(now: u64, since: u64) -> Value {
    let seconds = now.saturating_sub(since) / 1000;
    if seconds > 838 * 3600 + 3599 {
        return Value::Null;
    }
    s(&format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    ))
}

pub(super) fn rows(
    db: &Database,
    registry: &SessionRegistry,
    name: &str,
) -> Result<Vec<Vec<Value>>, QueryError> {
    use crate::engine::{perf_schema, perf_setup};
    if !perf_setup::enabled() || perf_schema::processlist_user_restriction(db).is_some() {
        return Ok(Vec::new());
    }
    let raw = name.starts_with("x$");
    let mut rows = Vec::new();
    if name.ends_with("schema_table_lock_waits") {
        if !perf_setup::instrument_enabled("wait/lock/metadata/sql/mdl") {
            return Ok(rows);
        }
        let mut sessions = None;
        use crate::engine::executor::mem_budget::{
            ControlledMemoryCategory, ControlledMemoryCharge,
        };
        let mut charge =
            ControlledMemoryCharge::try_new(ControlledMemoryCategory::SystemMetadata, 0)?;
        db.visit_table_metadata_waits(|edge| {
            crate::engine::cancel::check_cancelled()?;
            let sessions = sessions.get_or_insert_with(|| {
                registry
                    .snapshot()
                    .into_iter()
                    .map(|p| (u64::from(p.id), p))
                    .collect::<HashMap<_, _>>()
            });
            let w = sessions.get(&edge.waiter);
            let h = sessions.get(&edge.holder);
            let text_size = w.and_then(|p| p.info.as_ref()).map_or(0, String::len);
            charge.try_grow(18 * std::mem::size_of::<Value>() + 1024 + text_size)?;
            let mut row = vec![
                s(&edge.schema),
                s(&edge.name),
                Value::UInt(edge.waiter),
                Value::UInt(edge.waiter),
                account(w),
                s(edge.requested),
                s(edge.requested_duration),
                query(w, raw),
                w.map(|p| Value::UInt(p.time_secs)).unwrap_or(Value::Null),
                Value::Null,
                Value::Null,
                Value::UInt(edge.holder),
                Value::UInt(edge.holder),
                account(h),
                s(edge.held),
                s(edge.held_duration),
            ];
            row.extend(commands(edge.holder));
            rows.push(row);
            Ok(())
        })?;
        return Ok(rows);
    }
    let waits = db.data_lock_wait_snapshot();
    if waits.is_empty() {
        return Ok(rows);
    }
    let by_txn: HashMap<_, _> = registry
        .snapshot()
        .into_iter()
        .filter_map(|p| p.current_txn.map(|id| (id, p)))
        .collect();
    let txns: HashMap<_, _> = db
        .active_transaction_snapshot()
        .into_iter()
        .map(|t| (t.transaction_id, t))
        .collect();
    let locks = db.data_lock_snapshot();
    let mut by_id = HashMap::new();
    let mut counts = HashMap::new();
    for lock in &locks {
        if lock.lock_status == "GRANTED" && lock.lock_type == "RECORD" {
            *counts.entry(lock.transaction_id).or_insert(0u64) += 1;
        }
        by_id.insert(&lock.engine_lock_id, lock);
    }
    let now = now_ms();
    for edge in waits {
        crate::engine::cancel::check_cancelled()?;
        let (waiter, holder) = (edge.requesting_transaction_id, edge.blocking_transaction_id);
        let (Some(w), Some(h), Some(wp), Some(hp), Some(wl), Some(hl)) = (
            txns.get(&waiter),
            txns.get(&holder),
            by_txn.get(&waiter),
            by_txn.get(&holder),
            by_id.get(&edge.requesting_lock_id),
            by_id.get(&edge.blocking_lock_id),
        ) else {
            continue;
        };
        let Some(start) = w.wait_started_unix_ms else {
            continue;
        };
        if w.requested_lock_id.as_ref() != Some(&edge.requesting_lock_id)
            || wl.lock_status != "WAITING"
            || hl.lock_status != "GRANTED"
        {
            continue;
        }
        let object = match (&edge.object_schema, &edge.object_name) {
            (Some(schema), Some(table)) => s(&format!(
                "`{}`.`{}`",
                schema.replace('`', "``"),
                table.replace('`', "``")
            )),
            _ => Value::Null,
        };
        // As for INNODB_TRX, undo presence gives a lower bound on changes.
        let mut row = vec![
            mysql_time_value(start),
            elapsed(now, start),
            Value::Int((now.saturating_sub(start) / 1000) as i64),
            object,
            edge.object_schema.map(Value::String).unwrap_or(Value::Null),
            edge.object_name.map(Value::String).unwrap_or(Value::Null),
            Value::Null,
            Value::Null,
            wl.index_name
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
            s(wl.lock_type),
            Value::UInt(waiter),
            mysql_time_value(w.started_unix_ms),
            elapsed(now, w.started_unix_ms),
            Value::UInt(*counts.get(&waiter).unwrap_or(&0)),
            Value::UInt(u64::from(w.has_undo)),
            Value::UInt(wp.id.into()),
            query(Some(wp), raw),
            s(&edge.requesting_lock_id),
            s(&wl.lock_mode),
            Value::UInt(holder),
            Value::UInt(hp.id.into()),
            query(Some(hp), raw),
            s(&edge.blocking_lock_id),
            s(&hl.lock_mode),
            mysql_time_value(h.started_unix_ms),
            elapsed(now, h.started_unix_ms),
            Value::UInt(*counts.get(&holder).unwrap_or(&0)),
            Value::UInt(u64::from(h.has_undo)),
        ];
        row.extend(commands(hp.id.into()));
        rows.push(row);
    }
    Ok(rows)
}
