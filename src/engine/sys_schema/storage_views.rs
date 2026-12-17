//! Storage diagnostics identify logical tables by catalog storage IDs.
//! Handler counters and physical transfers intentionally have distinct sources.
use super::{s, Database, QueryError, SessionRegistry, Value};
use crate::engine::executor::mem_budget::{
    ControlledMemoryCategory::SystemMetadata, ControlledMemoryCharge,
};
use crate::engine::{
    information_schema as info,
    perf_io::{self, Metric},
    perf_setup,
};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Default)]
struct Summary {
    pages: u64,
    old: u64,
    files: [Metric; 4],
    handler: [Metric; 4],
}
pub(super) fn rows(
    db: &Database,
    registry: &SessionRegistry,
    view: &str,
) -> Result<Vec<Vec<Value>>, QueryError> {
    if !info::can_view_process_metadata(db) {
        return Ok(vec![]);
    }
    let raw = view.starts_with("x$");
    let name = view.trim_start_matches("x$");
    let buffer = name.starts_with("innodb_buffer_stats");
    if !buffer && !perf_setup::enabled() {
        return Ok(vec![]);
    }
    let timer = |n| {
        if raw {
            Value::UInt(n)
        } else {
            super::pico_time(n)
        }
    };
    let bytes = |n| {
        if raw {
            Value::UInt(n)
        } else {
            s(&crate::engine::expr::format_bytes(n as f64))
        }
    };
    if name == "io_by_thread_by_latency" {
        let mut entries = registry.file_metrics();
        entries.sort_by_key(|(_, _, m)| std::cmp::Reverse(m.sum));
        return Ok(entries
            .into_iter()
            .map(|(id, user, m)| {
                vec![
                    s(&user),
                    Value::UInt(m.count),
                    timer(m.sum),
                    timer(m.min),
                    timer(m.sum / m.count),
                    timer(m.max),
                    Value::UInt(id.into()),
                    Value::UInt(id.into()),
                ]
            })
            .collect());
    }
    if name == "latest_file_io" {
        return Ok(perf_io::recent()?
            .into_iter()
            .map(|(id, file, elapsed, op, size)| {
                vec![
                    s(&format!("thread/sql/one_connection:{id}")),
                    s(&file),
                    timer(elapsed),
                    s(op),
                    if op == "sync" {
                        Value::Null
                    } else {
                        bytes(size)
                    },
                ]
            })
            .collect());
    }
    let mut charge = ControlledMemoryCharge::try_new(SystemMetadata, 0)?;
    let mut out = vec![];
    if name == "schema_unused_indexes" {
        // "Unused" only means no observation in the current window.
        if !perf_setup::global_instrumentation_enabled()
            || !perf_setup::instrument_enabled("wait/io/table/sql/handler")
        {
            return Ok(out);
        }
        let used: HashSet<_> = perf_io::snapshot(1, db)?
            .into_iter()
            .filter(|(k, m)| !k.index.is_empty() && m.iter().any(|v| v.count > 0))
            .map(|(k, _)| (k.identity, k.index.to_ascii_lowercase()))
            .collect();
        info::for_each_requested_header(db, &Default::default(), |header| {
            if header.system || !perf_setup::table_instrumentation(&header.database, &header.name).0
            {
                return Ok(());
            }
            let table = db.metadata_descriptor(header)?;
            for index in table.iter_public_indexes() {
                if !index.primary && !used.contains(&(table.id, index.name.to_ascii_lowercase())) {
                    charge.try_grow(512)?;
                    out.push(vec![s(&table.database), s(&table.name), s(&index.name)]);
                }
            }
            Ok(())
        })?;
        return Ok(out);
    }
    let mut owners = HashMap::new();
    let mut groups = BTreeMap::new();
    let by_schema = name.ends_with("_by_schema");
    info::for_each_requested_header(db, &Default::default(), |header| {
        if header.system {
            return Ok(());
        }
        let t = db.metadata_descriptor(header)?;
        for id in info::storage_ids(&t) {
            charge.try_grow(960 + t.database.len() + t.name.len())?;
            owners.insert(
                id,
                (
                    t.database.clone(),
                    if by_schema {
                        String::new()
                    } else {
                        t.name.clone()
                    },
                ),
            );
        }
        Ok(())
    })?;
    let summary = |id| owners.get(&id).cloned();
    if name != "ps_schema_table_statistics_io" {
        charge.try_grow(db.buffer_diagnostic_count().saturating_mul(256))?;
        for (i, page) in db.buffer_page_diagnostics().into_iter().enumerate() {
            if i % 128 == 0 {
                crate::engine::cancel::check_cancelled()?;
            }
            let Some(key) = owners.get(&page.storage_id) else {
                continue;
            };
            let row = groups.entry(key.clone()).or_insert_with(Summary::default);
            row.pages += 1;
            row.old += u64::from(page.is_old);
        }
    }
    if !buffer {
        for (file, m) in perf_io::snapshot(2, db)? {
            if let Some(key) = summary(file.identity) {
                let row = groups.entry(key).or_default();
                for (dst, src) in row.files.iter_mut().zip(m) {
                    dst.merge(src);
                }
            }
        }
        if name != "ps_schema_table_statistics_io" {
            for (key, m) in perf_io::snapshot(0, db)? {
                groups.entry((key.schema, key.name)).or_default().handler = m;
            }
        }
    }
    for ((schema, table), g) in groups {
        crate::engine::cancel::check_cancelled()?;
        let mut row = vec![s(&schema)];
        if !by_schema {
            row.push(s(&table));
        }
        let allocated = g.pages * crate::storage::PAGE_SIZE as u64;
        if !buffer {
            if name != "ps_schema_table_statistics_io" {
                for m in g.handler {
                    row.extend([Value::UInt(m.rows), timer(m.sum)]);
                }
            }
            for (i, m) in g.files[..3].iter().enumerate() {
                row.push(Value::UInt(m.count));
                if i < 2 {
                    row.push(bytes(m.bytes));
                }
                row.push(timer(m.sum));
            }
        }
        if name != "ps_schema_table_statistics_io" {
            // The native buffer snapshot has page sizes but no row counts,
            // adaptive hash state or occupancy information.
            row.extend([bytes(allocated), Value::Null]);
            if !buffer {
                row.push(Value::Null);
            }
            row.extend([
                Value::UInt(g.pages),
                Value::Null,
                Value::UInt(g.old),
                Value::Null,
            ]);
        }
        out.push(row);
    }
    Ok(out)
}
