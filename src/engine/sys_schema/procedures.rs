//! Native implementations of the diagnostic and administrative sys routines.
use super::*;
use crate::engine::{
    auth::{Privilege, PrivilegeScope, RequiredPrivilege},
    executor::routines,
    expr, information_schema as info, perf_digest, perf_events, perf_schema,
};
use crate::error::catalog as err;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn unsupported(reason: &str) -> QueryError {
    err::ER_NOT_SUPPORTED_YET.error(reason.to_owned())
}
fn invalid(reason: &str) -> QueryError {
    err::ER_SIGNAL_EXCEPTION.error(reason.to_owned())
}

fn require(db: &Database, privilege: Privilege) -> Result<(), QueryError> {
    if !expr::current_authorization_context().is_some_and(|(ctx, system)| {
        system
            || db.auth_catalog().account_has_privilege(
                &ctx,
                &RequiredPrivilege {
                    privilege: privilege.clone(),
                    scope: PrivilegeScope::Global,
                },
                false,
            )
    }) {
        return Err(err::ER_SPECIFIC_ACCESS_DENIED_ERROR.error(format!(
            "This operation requires the {privilege:?} privilege"
        )));
    }
    Ok(())
}

fn summary(message: String) -> QueryResponse {
    setup_result(&["summary"], vec![vec![Value::String(message)]])
}

pub(super) fn execute(
    db: &Arc<Database>,
    session: &mut SessionContext,
    registry: &SessionRegistry,
    name: &str,
    args: &[Expr],
) -> Result<QueryResponse, QueryError> {
    let n = match name {
        "ps_setup_enable_background_threads"
        | "ps_setup_disable_background_threads"
        | "ps_statement_avg_latency_histogram" => 0,
        "execute_prepared_stmt" | "ps_truncate_all_tables" => 1,
        "create_synonym_db" => 2,
        "diagnostics" | "statement_performance_analyzer" => 3,
        "ps_trace_statement_digest" => 5,
        "ps_trace_thread" => 7,
        _ => return Err(unsupported("Unknown sys procedure")),
    };
    if args.len() != n {
        return Err(err::ER_SP_WRONG_NO_OF_ARGS.error(format!(
            "Incorrect number of arguments for PROCEDURE sys.{name}; expected {n}, got {}",
            args.len()
        )));
    }
    let a = args
        .iter()
        .map(expr::eval_const_runtime)
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = vec![];
    match name {
        "execute_prepared_stmt" => {
            let response =
                routines::sys_prepared(db, session, registry, &required(&a[0])?)?.materialize()?;
            if !matches!(
                response,
                QueryResponse::ResultSet(_) | QueryResponse::SharedResultSet(_)
            ) {
                return Ok(response);
            }
            out.push(response);
        }
        "create_synonym_db" => {
            let source = required(&a[0])?;
            let target = required(&a[1])?;
            let count = routines::create_synonym(db, session, registry, &source, &target)?;
            out.push(summary(format!(
                "Created {count} views in the {target} database"
            )));
        }
        "ps_setup_enable_background_threads" | "ps_setup_disable_background_threads" => {
            require(db, Privilege::Super)?;
            let on = name == "ps_setup_enable_background_threads";
            let count = registry.set_background_instrumented(on);
            out.push(summary(format!(
                "{} {count} background threads",
                if on { "Enabled" } else { "Disabled" }
            )));
        }
        "ps_truncate_all_tables" => {
            require(db, Privilege::Super)?;
            let mut count = 0;
            for table in perf_schema::definitions().map(|d| d.name) {
                if !(table.contains("summary")
                    || table.contains("_history")
                    || table.contains("_histogram_"))
                    || table == "memory_summary_global_by_event_name"
                    || perf_schema::producer(table) != Some(perf_schema::PfsProducer::Real)
                {
                    continue;
                }
                crate::engine::cancel::check_cancelled()?;
                perf_schema::truncate(table, registry, &session.user, &session.host)?;
                count += 1;
                if expr::truthy(&a[0]) {
                    out.push(setup_result(
                        &["status"],
                        vec![vec![s(&format!("Truncated performance_schema.{table}"))]],
                    ));
                }
            }
            out.push(summary(format!("Truncated {count} tables")));
        }
        "ps_statement_avg_latency_histogram" => {
            require(db, Privilege::Process)?;
            let dist = rows(db, "x$ps_digest_avg_latency_distribution", registry)?;
            let points = dist
                .iter()
                .map(|row| Ok((integer(&row[0])?, integer(&row[1])?)))
                .collect::<Result<Vec<_>, QueryError>>()?;
            let width = points.last().map_or(1, |(_, us)| us / 16 + 1);
            let mut bins = [0u64; 16];
            for (cnt, us) in points {
                bins[(us / width) as usize] += cnt;
            }
            let peak = bins.iter().copied().max().unwrap_or(0).max(1);
            let mut chart = format!(
                "Average statement latency (microseconds), {} digests\n",
                bins.iter().sum::<u64>()
            );
            for (i, n) in bins.into_iter().enumerate() {
                chart.push_str(&format!(
                    "{:>10} - {:>10} | {} {n}\n",
                    i as u64 * width,
                    (i as u64 + 1) * width - 1,
                    "#".repeat((n * 48).div_ceil(peak) as usize)
                ));
            }
            out.push(setup_result(
                &["Performance Schema Statement Digest Average Latency Histogram"],
                vec![vec![s(&chart)]],
            ));
        }
        "statement_performance_analyzer" => {
            require(db, Privilege::Process)?;
            analyze(db, session, registry, &a, &mut out)?;
        }
        "diagnostics" => {
            require(db, Privilege::Process)?;
            let detail = match required(&a[2])?.to_ascii_lowercase().as_str() {
                "current" => 0,
                "medium" => 4,
                "full" => 8,
                _ => return Err(invalid("Expected current, medium or full diagnostics")),
            };
            let reader = if detail > 0 {
                Some(registry.samplers.subscribe(None, None)?)
            } else {
                None
            };
            let mut samples = vec![];
            let mut charge = crate::engine::executor::mem_budget::ControlledMemoryCharge::try_new(
                crate::engine::executor::mem_budget::ControlledMemoryCategory::SystemMetadata,
                0,
            )?;
            sample(&a[0], &a[1], |idx| {
                let mut pairs = perf_schema::global_status_pairs(db, Some(registry));
                if let Some(r) = &reader {
                    let metrics = [
                        "statements",
                        "timer_wait_ps",
                        "errors",
                        "warnings",
                        "rows_affected",
                        "rows_sent",
                        "rows_examined",
                        "lock_time_ps",
                    ];
                    pairs.extend(
                        metrics
                            .into_iter()
                            .zip(r.counters())
                            .take(detail)
                            .map(|(name, n)| (format!("trace_{name}"), n.to_string())),
                    );
                }
                charge.try_grow(pairs.iter().map(|(k, v)| k.len() + v.len() + 256).sum())?;
                for (k, v) in pairs {
                    samples.push(vec![
                        s(&idx.to_string()),
                        Value::String(k),
                        Value::String(v),
                    ]);
                }
                Ok(())
            })?;
            // Preserve chronological sample order, including two-digit IDs.
            out.push(ordered_result(
                &["sample", "variable_name", "variable_value"],
                samples,
            ));
        }
        _ => {
            require(db, Privilege::Process)?;
            out.push(trace(registry, &a)?);
        }
    }
    for response in &mut out {
        if let QueryResponse::ResultSet(rs) = response {
            rs.memory.retain_rows(&rs.rows)?;
        }
    }
    out.push(QueryResponse::Ok);
    Ok(QueryResponse::MultiResult(out))
}

fn required(v: &Value) -> Result<String, QueryError> {
    if matches!(v, Value::Null) || v.to_display_string().trim().is_empty() {
        return Err(invalid("Expected a non-empty argument"));
    }
    Ok(v.to_display_string())
}
fn integer(v: &Value) -> Result<u64, QueryError> {
    required(v)?
        .parse()
        .map_err(|_| invalid("Expected an unsigned integer"))
}

fn digest_table(raw: &str) -> Result<String, QueryError> {
    let parts = raw.split('.').collect::<Vec<_>>();
    if parts.len() > 2
        || parts.iter().any(|v| {
            v.is_empty() || v.chars().count() > 64 || v.chars().any(|c| c.is_control() || c == '\\')
        })
    {
        return Err(invalid("Expected a table name or schema.table"));
    }
    if parts.len() == 2
        && ["mysql", "performance_schema", "information_schema", "sys"]
            .iter()
            .any(|s| s.eq_ignore_ascii_case(parts[0]))
    {
        return Err(invalid("Snapshot tables require a user schema"));
    }
    Ok(parts
        .iter()
        .map(|v| format!("`{}`", v.replace('`', "``")))
        .collect::<Vec<_>>()
        .join("."))
}
// Check the projected types before INSERT can coerce snapshot counters
// to strings or narrow integers. Keep the DDL and validation in sync.
fn snapshot_column(name: &str) -> (&'static str, ColumnType) {
    match name.to_ascii_lowercase().as_str() {
        "schema_name" | "digest" => ("VARCHAR(64)", ColumnType::VarString),
        "digest_text" | "query_sample_text" => ("LONGTEXT", ColumnType::VarString),
        "first_seen" | "last_seen" | "query_sample_seen" => ("VARCHAR(26)", ColumnType::VarString),
        _ => ("BIGINT UNSIGNED", ColumnType::LongLong),
    }
}

fn analyze(
    db: &Arc<Database>,
    session: &mut SessionContext,
    registry: &SessionRegistry,
    a: &[Value],
    out: &mut Vec<QueryResponse>,
) -> Result<(), QueryError> {
    use perf_digest::ReportSnapshot;
    let action = required(&a[0])?.to_ascii_lowercase();
    let name = if matches!(a[1], Value::Null) {
        None
    } else {
        Some(required(&a[1])?)
    };
    let saved = name
        .as_deref()
        .is_some_and(|n| n.eq_ignore_ascii_case("tmp_digests"));
    let now = name
        .as_deref()
        .is_some_and(|n| n.eq_ignore_ascii_case("now()"));
    if action == "cleanup" {
        if name.is_some() {
            return Err(invalid("Cleanup takes a NULL table"));
        }
        session.digest_snapshot = None;
        return Ok(());
    }
    if !matches!(
        action.as_str(),
        "create_tmp" | "create_table" | "snapshot" | "save" | "overall" | "delta"
    ) {
        return Err(invalid("Unknown statement performance analyzer action"));
    }
    let external = if saved || now {
        None
    } else {
        name.as_deref().map(digest_table).transpose()?
    };
    let definition =
        info::find_system_table("performance_schema", "events_statements_summary_by_digest")
            .unwrap();
    if matches!(action.as_str(), "create_tmp" | "create_table") {
        let table = external
            .as_deref()
            .ok_or_else(|| invalid("Expected a new snapshot table name"))?;
        if session.in_transaction() || session.xa_branch.is_some() || !session.autocommit {
            return Err(unsupported("Create snapshot tables using standalone DDL"));
        }
        let columns = definition
            .columns
            .iter()
            .map(|c| {
                let (ty, _) = snapshot_column(c.name);
                format!("`{}` {ty}", c.name)
            })
            .collect::<Vec<_>>()
            .join(",");
        let temporary = if action == "create_tmp" {
            "TEMPORARY "
        } else {
            ""
        };
        routines::sys_prepared(
            db,
            session,
            registry,
            &format!("CREATE {temporary}TABLE {table} ({columns})"),
        )?;
        return Ok(());
    }
    let source = if let Some(table) = &external {
        let limit = if action == "save" {
            1
        } else {
            ReportSnapshot::max_rows().saturating_add(1)
        };
        let response = routines::sys_prepared(
            db,
            session,
            registry,
            &format!("SELECT * FROM {table} LIMIT {limit}"),
        )?
        .materialize()?;
        let QueryResponse::ResultSet(result) = response else {
            return Err(invalid("Expected a digest snapshot table"));
        };
        if result.columns.len() != definition.columns.len()
            || result.columns.iter().zip(definition.columns).any(|(a, b)| {
                !a.name.eq_ignore_ascii_case(b.name) || a.column_type != snapshot_column(b.name).1
            })
        {
            return Err(invalid(
                "Snapshot table columns must match events_statements_summary_by_digest",
            ));
        }
        if action == "save" {
            if !result.rows.is_empty() {
                return Err(invalid("Saving a snapshot requires an empty target table"));
            }
            let snapshot = match session.digest_snapshot.clone() {
                Some(s) => s,
                None => Arc::new(ReportSnapshot::capture()?),
            };
            if !snapshot.captured_here() {
                return Err(unsupported("Save requires a locally captured snapshot"));
            }
            let names = definition
                .columns
                .iter()
                .map(|c| format!("`{}`", c.name))
                .collect::<Vec<_>>()
                .join(",");
            routines::insert_digest_snapshot(db, session, registry, table, &names, &snapshot)?;
            session.digest_snapshot = Some(snapshot);
            return Ok(());
        }
        Arc::new(ReportSnapshot::from_rows(result.rows)?)
    } else if action == "save" {
        return Err(invalid("Expected an empty snapshot table"));
    } else if saved || action == "delta" {
        if now {
            return Err(invalid("Delta requires a baseline"));
        }
        session
            .digest_snapshot
            .clone()
            .ok_or_else(|| invalid("No session digest snapshot"))?
    } else {
        Arc::new(ReportSnapshot::capture()?)
    };
    if action == "snapshot" {
        session.digest_snapshot = Some(source);
        return Ok(());
    }
    let snapshot = if action == "delta" {
        Arc::new(ReportSnapshot::difference(&source)?)
    } else {
        source
    };
    let names = [
        "analysis",
        "with_runtimes_in_95th_percentile",
        "with_errors_or_warnings",
        "with_full_table_scans",
        "with_sorting",
        "with_temp_tables",
    ];
    let list = if matches!(a[2], Value::Null) {
        names.join(",")
    } else {
        required(&a[2])?.to_ascii_lowercase()
    };
    if list.split(',').any(|v| !names.contains(&v.trim())) {
        return Err(unsupported("Expected a built-in statement analyzer view"));
    }
    let limit = config_value("statement_performance_analyzer.limit", Some("100".into()))?
        .and_then(|s| s.parse().ok())
        .unwrap_or(100usize);
    for name in names {
        if !list.split(',').any(|s| s.trim() == name) {
            continue;
        }
        let view = if name == "analysis" {
            "statement_analysis".to_owned()
        } else {
            format!("statements_{name}")
        };
        let def = info::find_system_table("sys", &view)
            .ok_or_else(|| invalid("Unknown statement analyzer view"))?;
        let rows = perf_digest::report_rows(def, Some(&snapshot), limit)?;
        out.push(QueryResponse::ResultSet(
            crate::engine::api::ResultSet::new(
                info::columns_for_table_name(&format!("sys.{view}"))?,
                rows,
            ),
        ));
    }
    if action == "overall" && external.is_none() {
        session.digest_snapshot = Some(snapshot);
    }
    Ok(())
}

// Use absolute deadlines so time spent collecting a sample does not extend
// every following interval. Never hold an instrumentation lock during sleep.
fn sample(
    runtime: &Value,
    interval: &Value,
    mut f: impl FnMut(u32) -> Result<(), QueryError>,
) -> Result<(), QueryError> {
    let duration = |v: &Value| -> Result<Duration, QueryError> {
        let seconds = required(v)?
            .parse::<f64>()
            .map_err(|_| invalid("Invalid duration"))?;
        if !(0.001..=3600.).contains(&seconds) {
            return Err(invalid("Duration must be between 0.001 and 3600 seconds"));
        }
        Ok(Duration::from_secs_f64(seconds))
    };
    let (total, step) = (duration(runtime)?, duration(interval)?);
    if step > total || total.as_nanos().div_ceil(step.as_nanos()) > 64 {
        return Err(invalid(
            "Interval exceeds runtime or more than 64 sampling intervals requested",
        ));
    }
    let start = Instant::now();
    for idx in 0..=64 {
        let target = total.min(step * idx);
        while let Some(left) = target.checked_sub(start.elapsed()) {
            crate::engine::cancel::check_cancelled()?;
            std::thread::sleep(left.min(Duration::from_millis(20)));
        }
        crate::engine::cancel::check_cancelled()?;
        f(idx)?;
        if target == total {
            break;
        }
    }
    Ok(())
}

fn trace(registry: &SessionRegistry, a: &[Value]) -> Result<QueryResponse, QueryError> {
    let by_thread = a.len() == 7;
    let offset = usize::from(by_thread);
    if by_thread && !matches!(a[1], Value::Null) {
        return Err(unsupported(
            "Thread trace returns rows only. Use NULL for the output file",
        ));
    }
    let auto = expr::truthy(&a[4 + offset]);
    let (thread, digest) = if by_thread {
        (Some(integer(&a[0])?), None)
    } else {
        (None, Some(required(&a[0])?))
    };
    let fresh = expr::truthy(&a[3 + offset]);
    let debug = by_thread && expr::truthy(&a[6]);
    let mut events = BTreeMap::new();
    const LIMIT: usize = super::sampling::MAX_EVENTS;
    let reader = if auto {
        Some(registry.samplers.subscribe(thread, digest.clone())?)
    } else {
        None
    };
    sample(&a[1 + offset], &a[2 + offset], |idx| {
        let mut batch = if !auto || (idx == 0 && !fresh) {
            perf_events::trace_statements(thread, digest.as_deref(), LIMIT)
        } else {
            vec![]
        };
        if let Some(r) = &reader {
            batch.extend(r.take_events()?);
        }
        for (key, elapsed, sql) in batch {
            events.entry(key).or_insert_with(|| {
                if idx == 0 && fresh && !auto {
                    None
                } else {
                    Some((elapsed, sql, idx))
                }
            });
            if events.len() > LIMIT {
                return Err(invalid("Trace exceeds 1024 events"));
            }
        }
        Ok(())
    })?;
    let mut names = vec!["thread_id", "event_id", "timer_wait", "sql_text"];
    if debug {
        names.push("first_sample");
    }
    let rows = events
        .into_iter()
        .filter_map(|((t, id), event)| {
            let (elapsed, sql, idx) = event?;
            let mut row = vec![
                s(&t.to_string()),
                s(&id.to_string()),
                s(&elapsed.to_string()),
                s(&sql),
            ];
            if debug {
                row.push(s(&idx.to_string()));
            }
            Some(row)
        })
        .collect();
    Ok(ordered_result(&names, rows))
}
