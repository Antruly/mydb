//! sys projections share the live PFS producers and preserve their sampling window.
use super::{s, Database, QueryError, SessionRegistry, Value};
use crate::engine::{perf_schema, perf_setup};
use std::collections::BTreeMap;
fn n(v: &Value) -> u64 {
    match v {
        Value::UInt(v) => *v,
        Value::Int(v) => u64::try_from(*v).unwrap_or_default(),
        _ => 0,
    }
}

pub(super) fn rows(
    db: &Database,
    registry: &SessionRegistry,
    view: &str,
) -> Result<Vec<Vec<Value>>, QueryError> {
    if !perf_setup::enabled() {
        return Ok(Vec::new());
    }
    let raw = view.starts_with("x$");
    let time = |v| {
        if raw {
            Value::UInt(v)
        } else {
            s(&crate::engine::expr::format_pico_time(v as f64))
        }
    };
    let bytes = |v| {
        if raw {
            Value::UInt(v)
        } else {
            s(&crate::engine::expr::format_bytes(v as f64))
        }
    };
    let avg = |v: u64, count: u64| {
        let v = v as f64 / count.max(1) as f64;
        if raw {
            Value::Decimal(format!("{v:.4}"))
        } else {
            s(&crate::engine::expr::format_bytes(v))
        }
    };
    let get = |name| perf_schema::rows(db, name, registry, &Default::default());
    let name = view.trim_start_matches("x$");
    let mut out = Vec::new();
    match name {
        "user_summary_by_file_io"
        | "user_summary_by_file_io_type"
        | "host_summary_by_file_io"
        | "host_summary_by_file_io_type" => {
            use crate::engine::perf_statement_stats::{StatementWork, WorkField};
            let hosts = name.starts_with("host");
            let mut totals = BTreeMap::<String, StatementWork>::new();
            for (identity, _, stats) in
                crate::engine::perf_events::statement_identity_metrics(hosts)
            {
                if stats.work.get(WorkField::FileIos) == 0 {
                    continue;
                }
                let key = if hosts {
                    crate::engine::session_registry::normalize_status_host(&identity)
                } else {
                    identity
                };
                totals.entry(key).or_default().accumulate(&stats.work);
            }
            let mut totals: Vec<_> = totals.into_iter().collect();
            totals.sort_by_key(|(_, work)| std::cmp::Reverse(work.get(WorkField::FileIoTime)));
            for (key, work) in totals {
                let ios = Value::UInt(work.get(WorkField::FileIos));
                let elapsed = time(work.get(WorkField::FileIoTime));
                // The native instrument records a single file class.
                out.push(if name.ends_with("_type") {
                    vec![
                        s(&key),
                        s(crate::engine::perf_io::FILE_EVENT),
                        ios,
                        elapsed,
                        time(work.get(WorkField::MaxFileIoTime)),
                    ]
                } else {
                    vec![s(&key), ios, elapsed]
                });
            }
        }
        "ps_check_lost_instrumentation" => {
            for (key, value) in perf_schema::global_status_pairs(db, Some(registry)) {
                let lower = key.to_ascii_lowercase();
                if (lower.starts_with("perf") || lower.starts_with("wb_performance_schema"))
                    && lower.ends_with("lost")
                    && value.parse::<u64>().is_ok_and(|v| v > 0)
                {
                    out.push(vec![s(&key), s(&value)]);
                }
            }
        }
        "wait_classes_global_by_latency" | "wait_classes_global_by_avg_latency" => {
            let mut groups = BTreeMap::<String, crate::engine::perf_io::Metric>::new();
            for r in get("events_waits_summary_global_by_event_name")? {
                let key = r[0].to_display_string();
                if key == "idle" || n(&r[2]) == 0 {
                    continue;
                }
                let class = key.split('/').take(3).collect::<Vec<_>>().join("/");
                groups
                    .entry(class)
                    .or_default()
                    .merge(crate::engine::perf_io::Metric {
                        count: n(&r[1]),
                        sum: n(&r[2]),
                        min: n(&r[3]),
                        max: n(&r[5]),
                        ..Default::default()
                    });
            }
            let mut groups: Vec<_> = groups.into_iter().collect();
            groups.sort_by_key(|(_, v)| {
                std::cmp::Reverse(if name.ends_with("avg_latency") {
                    v.sum / v.count.max(1)
                } else {
                    v.sum
                })
            });
            for (key, v) in groups {
                out.push(vec![
                    s(&key),
                    Value::UInt(v.count),
                    time(v.sum),
                    time(v.min),
                    time(v.sum / v.count.max(1)),
                    time(v.max),
                ]);
            }
        }
        "user_summary_by_stages"
        | "host_summary_by_stages"
        | "waits_by_host_by_latency"
        | "waits_by_user_by_latency" => {
            let stages = name.ends_with("stages");
            let what = if stages { "stages" } else { "waits" };
            let by = if name.contains("host") {
                "host"
            } else {
                "user"
            };
            let mut rows = get(&format!("events_{what}_summary_by_{by}_by_event_name"))?;
            rows.retain(|r| n(&r[3]) > 0 && r[1] != s("idle"));
            rows.sort_by_cached_key(|r| (r[0].to_display_string(), std::cmp::Reverse(n(&r[3]))));
            for r in rows {
                let mut row = vec![
                    if matches!(r[0], Value::Null) {
                        s("background")
                    } else {
                        r[0].clone()
                    },
                    r[1].clone(),
                    r[2].clone(),
                    time(n(&r[3])),
                    time(n(&r[5])),
                ];
                if !stages {
                    row.push(time(n(&r[6])));
                }
                out.push(row);
            }
        }
        "io_global_by_wait_by_bytes" | "io_global_by_wait_by_latency" => {
            for r in get("file_summary_by_event_name")? {
                let event = r[0].to_display_string();
                if !event.starts_with("wait/io/file/") || n(&r[1]) == 0 {
                    continue;
                }
                let label = event.rsplitn(3, '/').take(2).collect::<Vec<_>>();
                let mut row = vec![
                    s(&format!("{}/{}", label[1], label[0])),
                    r[1].clone(),
                    time(n(&r[2])),
                ];
                let latency = name.ends_with("latency");
                if !latency {
                    row.push(time(n(&r[3])));
                }
                row.extend([time(n(&r[4])), time(n(&r[5]))]);
                if latency {
                    row.extend([time(n(&r[7])), time(n(&r[13])), time(n(&r[19]))]);
                }
                row.extend([
                    r[6].clone(),
                    bytes(n(&r[11])),
                    avg(n(&r[11]), n(&r[6])),
                    r[12].clone(),
                    bytes(n(&r[17])),
                    avg(n(&r[17]), n(&r[12])),
                ]);
                if !latency {
                    row.push(bytes(n(&r[11]).saturating_add(n(&r[17]))));
                }
                out.push(row);
            }
        }
        "schema_tables_with_full_table_scans" => {
            for (key, metrics) in crate::engine::perf_io::snapshot(1, db)? {
                if key.index.is_empty() && metrics[0].count > 0 {
                    let total = metrics
                        .iter()
                        .fold(0u64, |sum, v| sum.saturating_add(v.sum));
                    out.push(vec![
                        s(&key.schema),
                        s(&key.name),
                        Value::UInt(metrics[0].count),
                        time(total),
                    ]);
                }
            }
            out.sort_by_key(|r| std::cmp::Reverse(n(&r[2])));
        }
        _ => unreachable!("unregistered observation"),
    }
    Ok(out)
}

pub(super) fn memory(
    db: &Database,
    registry: &SessionRegistry,
    view: &str,
) -> Result<Vec<Vec<Value>>, QueryError> {
    if !perf_setup::enabled() || perf_schema::processlist_user_restriction(db).is_some() {
        return Ok(Vec::new());
    }
    let raw = view.starts_with("x$");
    let scope = if view.contains("_thread_") {
        "thread"
    } else if view.contains("_host_") {
        "host"
    } else {
        "user"
    };
    let mut groups = BTreeMap::<String, [u64; 4]>::new();
    for row in registry.retained.rows(scope)? {
        let g = groups.entry(row[0].to_display_string()).or_default();
        let current = n(&row[10]);
        g[0] = g[0].saturating_add(n(&row[7]));
        g[1] = g[1].saturating_add(current);
        g[2] = g[2].max(current);
        g[3] = g[3].saturating_add(n(&row[4]));
    }
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by_key(|(_, g)| std::cmp::Reverse(g[1]));
    let bytes = |v| {
        if raw {
            Value::UInt(v)
        } else {
            s(&crate::engine::expr::format_bytes(v as f64))
        }
    };
    let mut out = Vec::new();
    for (key, [count, current, max, allocated]) in groups {
        let mut r = if scope == "thread" {
            let Ok(id) = key.parse::<u32>() else { continue };
            let Some(account) = registry.account_for_connection(id) else {
                continue;
            };
            vec![Value::UInt(id.into()), s(&account)]
        } else {
            vec![s(&key)]
        };
        let avg = current as f64 / count.max(1) as f64;
        r.extend([
            Value::UInt(count),
            bytes(current),
            if raw {
                Value::Decimal(format!("{avg:.4}"))
            } else {
                s(&crate::engine::expr::format_bytes(avg))
            },
            bytes(max),
            bytes(allocated),
        ]);
        out.push(r);
    }
    Ok(out)
}
