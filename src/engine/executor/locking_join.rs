//! Lock joined rows using private provenance columns. The ordinary join
//! planner evaluates predicates/order/limit; provenance never reaches clients.
use super::*;
use std::collections::{HashMap, HashSet};

struct Source {
    table: Arc<TableSchema>,
    rows: Vec<crate::storage::DmlRowRef>,
    _origin_memory: super::mem_budget::ScopedCharge,
}

fn unsupported() -> QueryError {
    error(
        crate::error::catalog::ER_NOT_SUPPORTED_YET,
        "locking joins require addressable base rows or simple views without lateral sources",
    )
}

fn source_query(reference: &TableRef, derived: Option<&SubQuery>) -> Select {
    static TEMPLATE: std::sync::LazyLock<Select> = std::sync::LazyLock::new(|| {
        let Statement::Select(select) =
            crate::parser::parse_statement("SELECT * FROM __lock_source").unwrap()
        else {
            unreachable!()
        };
        select
    });
    let mut select = TEMPLATE.clone();
    select.table = Some(reference.name.clone());
    select.from = vec![reference.clone()];
    select.derived = derived.cloned();
    select
}

fn visible_name(reference: &TableRef) -> String {
    reference
        .alias
        .clone()
        .unwrap_or_else(|| crate::storage::split_table_name("test", &reference.name).1)
}

fn expand_projection(db: &Arc<Database>, select: &mut Select) -> Result<(), QueryError> {
    let mut columns = Vec::new();
    for (reference, derived) in select
        .from
        .iter()
        .take(1)
        .map(|t| (t, select.derived.as_ref()))
        .chain(select.joins.iter().map(|j| (&j.table, j.derived.as_ref())))
    {
        columns.push((
            visible_name(reference),
            super::select::describe_select_columns(db, &source_query(reference, derived))?,
        ));
    }
    let mut projection = Vec::new();
    for item in std::mem::take(&mut select.projection) {
        match item {
            SelectItem::Wildcard => {
                for (alias, fields) in &columns {
                    projection.extend(fields.iter().map(|field| SelectItem::Expr {
                        expr: Expr::CompoundIdentifier(vec![alias.clone(), field.name.clone()]),
                        alias: Some(field.name.clone()),
                    }));
                }
            }
            SelectItem::QualifiedWildcard(ref qualifier) => {
                let Some((alias, fields)) = columns
                    .iter()
                    .find(|(alias, _)| alias.eq_ignore_ascii_case(qualifier))
                else {
                    return Err(crate::error::catalog::ER_BAD_FIELD_ERROR
                        .error(format!("Unknown table '{qualifier}'")));
                };
                projection.extend(fields.iter().map(|field| SelectItem::Expr {
                    expr: Expr::CompoundIdentifier(vec![alias.clone(), field.name.clone()]),
                    alias: Some(field.name.clone()),
                }));
            }
            item => projection.push(item),
        }
    }
    select.projection = projection;
    Ok(())
}

// Private score columns follow the same lifetime as source provenance.
// Resolve them before replacing base tables with CTEs. A separate list
// per alias is required for self-joins and FOR UPDATE OF.
type LockScores = Vec<(String, Expr)>;

fn bind_match_columns(
    db: &Arc<Database>,
    query: &mut Select,
) -> Result<Vec<LockScores>, QueryError> {
    let references = query
        .from
        .iter()
        .chain(query.joins.iter().map(|j| &j.table))
        .map(|t| (visible_name(t), t.name.clone()))
        .collect::<Vec<_>>();
    let mut scores = vec![LockScores::new(); references.len()];
    let mut rewrite = |expr: &mut Expr| {
        crate::parser::visit::try_rewrite_value_expr(expr, |node| {
            let Expr::Function { name, args, .. } = node else {
                return Ok(true);
            };
            if name != crate::parser::FT_MATCH_FUNCTION {
                return Ok(true);
            }
            if args.len() < 3 {
                return Err(unsupported());
            }
            let mut source = None;
            for arg in &args[2..] {
                let pos = match arg {
                    Expr::CompoundIdentifier(parts) if parts.len() >= 2 => references
                        .iter()
                        .position(|(alias, _)| alias.eq_ignore_ascii_case(&parts[parts.len() - 2])),
                    Expr::Identifier(col) => {
                        let mut matching =
                            references.iter().enumerate().filter(|(_, (_, name))| {
                                db.table(name).is_ok_and(|t| t.column_index(col).is_ok())
                            });
                        let first = matching.next().map(|(i, _)| i);
                        if matching.next().is_some() {
                            return Err(unsupported());
                        }
                        first
                    }
                    _ => None,
                }
                .ok_or_else(unsupported)?;
                if source.replace(pos).is_some_and(|last| last != pos) {
                    return Err(crate::error::catalog::ER_FT_MATCHING_KEY_NOT_FOUND
                        .error("MATCH columns must belong to one FULLTEXT index"));
                }
            }
            let i = source.ok_or_else(unsupported)?;
            let list = &mut scores[i];
            let column = if let Some((column, _)) = list.iter().find(|(_, e)| e == node) {
                column.clone()
            } else {
                let name = format!("\0wb_lock_score_{i}_{}", list.len());
                list.push((name.clone(), node.clone()));
                name
            };
            *node = Expr::Function {
                name: "COALESCE".into(),
                args: vec![
                    Expr::CompoundIdentifier(vec![references[i].0.clone(), column]),
                    Expr::BoundValue(Value::Double(0.0)),
                ],
                distinct: false,
            };
            Ok(false)
        })
    };
    for item in &mut query.projection {
        if let SelectItem::Expr { expr, alias } = item {
            let name = alias.is_none().then(|| crate::parser::expr_to_sql(expr));
            let original = expr.clone();
            rewrite(expr)?;
            if alias.is_none() && *expr != original {
                *alias = name;
            }
        }
    }
    for expr in query
        .selection
        .iter_mut()
        .chain(query.joins.iter_mut().filter_map(|j| j.condition.as_mut()))
        .chain(query.order_by.iter_mut().map(|item| &mut item.expr))
        .chain(query.group_by.iter_mut())
        .chain(query.having.iter_mut())
    {
        rewrite(expr)?;
    }
    Ok(scores)
}

/// Limit private provenance stores to the two exact input keys only when
/// the ordinary planner has proved both point lookups. Re-run the original
/// predicates and join after locking, just like a full source scan.
fn point_inputs(db: &Database, stmt: &Select) -> Result<Option<[(u64, IndexKey); 2]>, QueryError> {
    let [join] = stmt.joins.as_slice() else {
        return Ok(None);
    };
    if stmt.derived.is_some()
        || join.derived.is_some()
        || stmt.selection.is_none()
        || join.join_type != crate::parser::JoinType::Inner
        || stmt.from[0].sample.is_some()
        || join.table.sample.is_some()
        || db.has_active_write_txns()
    {
        return Ok(None);
    }
    let mut plain = stmt.clone();
    plain.for_update = false;
    plain.lock_clause = None;
    let plan = crate::planner::plan_select(db, &plain)?.physical;
    let root = match &plan {
        PhysicalPlan::Projection { input, .. } => input.as_ref(),
        other => other,
    };
    let PhysicalPlan::HashJoin {
        left,
        right,
        join_type: crate::parser::JoinType::Inner,
        ..
    } = root
    else {
        return Ok(None);
    };
    let probe = |plan: &PhysicalPlan| {
        let PhysicalPlan::IndexLookup {
            table,
            index,
            key,
            exact: true,
            ..
        } = plan
        else {
            return None;
        };
        (index.primary
            && index.columns.len() == key.0.len()
            && !table.schema.is_partitioned()
            && !table.schema.system
            && !table.schema.row_security.enabled
            && !index.has_prefix_columns()
            && index.key_expressions.iter().all(Option::is_none)
            && !key.contains_null())
        .then(|| (table.table_id, key.clone()))
    };
    let (Some(a), Some(b)) = (probe(left), probe(right)) else {
        return Ok(None);
    };
    // Distinct table identities avoid confusing aliases after join reordering.
    Ok((a.0 != b.0).then_some([a, b]))
}

#[allow(clippy::too_many_arguments)]
fn bind_source(
    db: &Arc<Database>,
    txn: TxnView,
    reference: &mut TableRef,
    derived: &mut Option<SubQuery>,
    sources: &mut Vec<Source>,
    stores: &mut HashMap<String, Arc<crate::engine::api::CteResult>>,
    skipped: &HashSet<(usize, crate::storage::DmlRowRef)>,
    require_update: bool,
    scores: &[(String, Expr)],
    points: Option<&[(u64, IndexKey); 2]>,
) -> Result<String, QueryError> {
    let alias = visible_name(reference);
    if let Some(derived) = derived {
        if !scores.is_empty() {
            return Err(unsupported());
        }
        let SubQuery::Select(inner) = derived else {
            return Err(unsupported());
        };
        if inner.from.len() != 1
            || !inner.joins.is_empty()
            || (inner.no_merge && inner.rls_security_context.is_none())
            || inner.distinct
            || !inner.group_by.is_empty()
            || inner.having.is_some()
            || inner.limit.is_some()
            || inner.offset.is_some()
            || !inner.named_windows.is_empty()
            || inner.projection.iter().any(|item| {
                !matches!(
                    item,
                    SelectItem::Wildcard
                        | SelectItem::QualifiedWildcard(_)
                        | SelectItem::Expr {
                            expr: Expr::Identifier(_) | Expr::CompoundIdentifier(_),
                            ..
                        }
                )
            })
        {
            return Err(unsupported());
        }
        expand_projection(db, inner)?;
        let context = inner.rls_security_context.clone();
        let mut bind = || {
            bind_source(
                db,
                txn,
                &mut inner.from[0],
                &mut inner.derived,
                sources,
                stores,
                skipped,
                require_update,
                &[],
                None,
            )
        };
        let token = match context {
            Some(context) => crate::engine::expr::with_row_security_identity(&context, bind)?,
            None => bind()?,
        };
        inner.table = Some(inner.from[0].name.clone());
        inner.projection.push(SelectItem::Expr {
            expr: Expr::CompoundIdentifier(vec![visible_name(&inner.from[0]), token.clone()]),
            alias: Some(token.clone()),
        });
        return Ok(token);
    }
    if reference.system_time.is_some()
        || reference.generate_series.is_some()
        || !reference.partitions.is_empty()
        || super::cte::lookup_cte(&reference.name).is_some()
    {
        return Err(unsupported());
    }
    let table = db.table(&reference.name)?;
    let read = crate::engine::rls::binding(db, &table, crate::parser::rls::Command::Select, false)?;
    let write = if require_update {
        crate::engine::rls::binding(db, &table, crate::parser::rls::Command::Update, false)?
    } else {
        None
    };
    let enforce = read.is_some() || write.is_some();
    let mut query = source_query(reference, None);
    let indices = table
        .columns
        .iter()
        .enumerate()
        .filter(|(_, c)| !matches!(c.state, crate::storage::ColumnState::Dropped))
        .map(|(i, _)| i)
        .collect::<Vec<_>>();
    query.projection = indices
        .iter()
        .map(|&i| SelectItem::Expr {
            expr: Expr::Identifier(table.columns[i].name.clone()),
            alias: None,
        })
        .collect();
    // The private source replaces the base relation for predicate evaluation.
    // Preserve its physical address just like ordinary planner scans do.
    // Wildcards have already been expanded against the original relation.
    let include_rowid = crate::storage::rowid::demanded()
        && !table.system
        && table.id != 0
        && table.find_column_index("rowid").is_none();
    if include_rowid {
        query.projection.push(SelectItem::Expr {
            expr: Expr::Identifier("ROWID".into()),
            alias: None,
        });
    }
    let mut columns = super::select::single_table_result_columns(&query, &table, Some(&alias))?;
    for (name, expression) in scores {
        columns.push(Column {
            name: name.clone(),
            column_type: ColumnType::Double,
            ..Default::default()
        });
        query.projection.push(SelectItem::Expr {
            expr: expression.clone(),
            alias: Some(name.clone()),
        });
    }
    let providers = super::select::fulltext_row::Providers::at_snapshot(
        db,
        txn,
        &table,
        &query,
        scores.iter().map(|(_, e)| e.clone()).collect(),
    )?;
    let token = format!("\0wb_lock_origin_{}", sources.len());
    columns.push(Column {
        name: token.clone(),
        column_type: ColumnType::LongLong,
        ..Default::default()
    });
    let mut builder = super::cte::CteSpillBuilder::new(columns, db.data_dir().to_path_buf());
    let mut origins = Vec::new();
    let mut origin_memory = super::mem_budget::ScopedCharge::new(0);
    let mut append =
        |origin: crate::storage::DmlRowRef, values: &[Value]| -> Result<(), QueryError> {
            if skipped.contains(&(sources.len(), origin)) {
                return Ok(());
            }
            if enforce
                && (!crate::engine::rls::row_allowed(
                    db,
                    txn,
                    &table,
                    crate::parser::rls::Command::Select,
                    false,
                    values,
                )? || (require_update
                    && !crate::engine::rls::row_allowed(
                        db,
                        txn,
                        &table,
                        crate::parser::rls::Command::Update,
                        false,
                        values,
                    )?))
            {
                return Ok(());
            }
            let mut values = indices
                .iter()
                .map(|&i| values[i].clone())
                .collect::<Vec<_>>();
            if include_rowid {
                values.push(Value::UInt(crate::storage::rowid::for_row(&table, origin)?));
            }
            providers.append_scores(origin, &mut values);
            values.push(Value::UInt(origins.len() as u64));
            if origins.len() == origins.capacity() {
                let extra = origins.capacity().max(4);
                origin_memory.add_non_spillable(
                    extra.saturating_mul(std::mem::size_of::<crate::storage::DmlRowRef>()),
                )?;
                super::mem_budget::try_reserve_vec_exact(
                    &mut origins,
                    extra,
                    "locking join row origins",
                )?;
            }
            origins.push(origin);
            builder.push(values)
        };
    let point = points
        .and_then(|inputs| inputs.iter().find(|(id, _)| *id == table.id))
        .and_then(|(_, key)| {
            table
                .indexes
                .iter()
                .find(|i| i.primary)
                .map(|index| (index, key))
        });
    if let Some((index, key)) = point {
        for row_id in db.lookup_index_visible(&table, index, key.clone(), txn)? {
            if let Some(row) = db.read_row_at(&table, table.id, row_id, txn)? {
                append(
                    crate::storage::DmlRowRef {
                        storage_id: table.id,
                        row_id,
                    },
                    &row.values,
                )?;
            }
        }
    } else if reference.sample.is_some() {
        let (refs, _charge) = super::select::sampling::selected_refs(db, txn, reference)?;
        for row in db.dml_candidate_rows_with_origin_for_write(&table, txn, Some(refs))? {
            append(row.row_ref, &row.values)?;
        }
    } else {
        for (storage_id, row) in db.scan_rows_with_storage(&reference.name, txn)? {
            append(
                crate::storage::DmlRowRef {
                    storage_id,
                    row_id: row.row_id,
                },
                &row.values,
            )?;
        }
    }
    let name = super::cte::next_inline_derived_name();
    stores.insert(name.clone(), Arc::new(builder.finish()?));
    reference.name = name;
    reference.alias = Some(alias);
    reference.sample = None;
    sources.push(Source {
        table,
        rows: origins,
        _origin_memory: origin_memory,
    });
    Ok(token)
}

pub(super) fn grouped_input(stmt: &Select) -> bool {
    stmt.distinct
        || !stmt.group_by.is_empty()
        || !stmt.grouping_sets.is_empty()
        || stmt.having.is_some()
        || select_projection_has_aggregate(&stmt.projection)
        || stmt
            .order_by
            .iter()
            .any(|o| expr_has_toplevel_aggregate(&o.expr))
}

/// Returns a fully consumed result at the snapshot whose participating rows
/// are locked. Re-reading after waits prevents stale joins and unlocked rows
/// from appearing when a concurrent writer changes a join key.
pub(super) fn execute(
    db: &Arc<Database>,
    txn: TxnView,
    stmt: &Select,
    registry: &SessionRegistry,
) -> Result<Option<QueryResponse>, QueryError> {
    if !stmt.for_update {
        return Ok(None);
    }
    // The provenance path also handles single-table subqueries, including
    // correlated predicates, and re-evaluates them after waiting for locks.
    let has_subquery = stmt.selection.as_ref().is_some_and(expr_has_subquery)
        || stmt.projection.iter().any(select_item_has_subquery)
        || stmt.order_by.iter().any(|o| expr_has_subquery(&o.expr));
    let windowed = select_has_window_functions(stmt);
    // Page limits apply to output groups, never to their input locks.
    let grouped = grouped_input(stmt);
    if stmt.from.is_empty() || (stmt.joins.is_empty() && !has_subquery && !windowed && !grouped) {
        return Ok(None);
    }
    // Resolve merged columns before adding private provenance fields. The
    // coalesced projection must never expose a token or change lock targets.
    let mut normalized;
    let stmt = if crate::planner::select_has_join_using_natural(stmt) {
        normalized = stmt.clone();
        crate::planner::resolve_join_using_natural(db, &mut normalized)?;
        // The resolver retains USING for metadata. All user references,
        // wildcard fields and ON predicates are now explicit. Rebinding it
        // against the private sources would include the provenance fields.
        for join in &mut normalized.joins {
            if join.condition.is_some() {
                join.using_columns.clear();
            }
        }
        &normalized
    } else {
        stmt
    };
    if stmt.from.len() != 1
        || (stmt.distinct && !windowed && !stmt.joins.is_empty())
        || stmt
            .joins
            .iter()
            .any(|j| j.natural || !j.using_columns.is_empty() || j.lateral)
        || stmt
            .from
            .iter()
            .chain(stmt.joins.iter().map(|j| &j.table))
            .any(|t| t.has_table_function() || t.system_time.is_some() || !t.partitions.is_empty())
    {
        return Err(unsupported());
    }
    crate::planner::validate_select_column_references(db, stmt)?;
    // Rechecking a volatile filter or a fresh sample could add an input
    // after the lock set was fixed, allowing an unlocked row into a frame.
    if (windowed || grouped)
        && (stmt
            .selection
            .iter()
            .chain(stmt.joins.iter().filter_map(|j| j.condition.as_ref()))
            .any(|expr| !crate::planner::expr_is_deterministic(expr))
            || stmt
                .from
                .iter()
                .chain(stmt.joins.iter().map(|j| &j.table))
                .any(|t| t.sample.is_some()))
    {
        return Err(crate::error::catalog::ER_NOT_SUPPORTED_YET
            .error("locking window or grouped queries require repeatable base row predicates"));
    }
    // A frame depends on every participating input row, even with a final
    // LIMIT. Lock and recheck the input, then evaluate the window once on
    // the stable stores, after excluding SKIP LOCKED rows.
    let aggregate = windowed || grouped || crate::planner::select_has_aggregate(db, stmt);
    super::dml::validate_lock_targets(stmt)?;
    if aggregate && super::select::optional_limit_value(stmt.limit.as_ref())? == Some(0) {
        let mut query = stmt.clone();
        query.for_update = false;
        query.lock_clause = None;
        return execute_select(db, txn, query, registry)?
            .materialize()
            .map(Some);
    }
    let clause = stmt
        .lock_clause
        .clone()
        .unwrap_or(crate::parser::LockClause {
            mode: crate::parser::LockClauseMode::ForUpdate,
            wait: crate::parser::LockWaitMode::Default,
            targets: Vec::new(),
        });
    let clauses: Vec<_> = stmt
        .from
        .iter()
        .chain(stmt.joins.iter().map(|join| &join.table))
        .map(|reference| clause.for_reference(reference))
        .collect();
    let skip_locked = clauses
        .iter()
        .flatten()
        .any(|clause| clause.wait == crate::parser::LockWaitMode::SkipLocked);
    let output_limit = if skip_locked {
        super::select::optional_limit_value(stmt.limit.as_ref())?
    } else {
        None
    };
    let output_offset = if skip_locked {
        super::select::limit_value_or_zero(stmt.offset.as_ref())?
    } else {
        0
    };
    // LIMIT 0 must keep the original empty query, even with OFFSET: widening
    // it would acquire locks for a statement that cannot return any rows.
    let skip_locked = skip_locked && output_limit != Some(0);
    let has_match = !crate::planner::collect_fulltext_matches_in_select(stmt).is_empty()
        || stmt
            .joins
            .iter()
            .filter_map(|j| j.condition.as_ref())
            .any(|e| {
                crate::parser::visit::any_expr_matching(
                    e,
                    |node| matches!(node, Expr::Function { name, .. } if name == crate::parser::FT_MATCH_FUNCTION),
                    |_| true,
                )
            });
    // MATCH binds per-source scores at the locking snapshot. The plain
    // point plan runs before that binding and cannot prove those inputs.
    let points = if !has_match && !aggregate && !has_subquery && !txn.dirty_read {
        point_inputs(db, stmt)?
    } else {
        None
    };
    let mut held = HashSet::new();
    let mut newly_held = HashSet::new();
    let mut skipped = HashSet::new();
    loop {
        crate::engine::cancel::check_cancelled()?;
        let (current, _snapshot) = db.session_statement_view_with_guard(
            txn.txn_id,
            txn.isolation,
            (txn.isolation != crate::storage::IsolationLevel::ReadCommitted)
                .then_some(txn.snapshot_scn),
            false,
        );
        let mut query = stmt.clone();
        query.for_update = false;
        query.lock_clause = None;
        if stmt.joins.is_empty() && stmt.derived.is_none() && stmt.from.len() == 1 {
            // Materialize non-correlated subqueries in their original table
            // namespace before replacing the source with a private CTE. In
            // particular an inner unaliased reference to the same base table
            // must never be rebound to the outer CTE's alias by decorrelation.
            let source = &stmt.from[0];
            let table = db.table(&source.name)?;
            let table_name = crate::storage::split_table_name(DEFAULT_DATABASE, &source.name).1;
            let materialize = |expr: &mut Expr| -> Result<(), QueryError> {
                if expr_has_subquery(expr)
                    && !super::dml::expr_has_correlated_subquery(
                        db,
                        expr,
                        source.alias.as_deref(),
                        &table_name,
                        &table.columns,
                    )
                {
                    super::dml::materialize_subqueries(db, current, expr)?;
                }
                Ok(())
            };
            if let Some(selection) = &mut query.selection {
                materialize(selection)?;
            }
            for item in &mut query.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    materialize(expr)?;
                }
            }
            for item in &mut query.order_by {
                materialize(&mut item.expr)?;
            }
        }
        if skip_locked && !aggregate {
            query.limit = None;
            query.offset = None;
        }
        expand_projection(db, &mut query)?;
        let visible_width = query.projection.len();
        // Pin one current frontier across the heap and every score provider
        // for lock targets. Sources outside FOR UPDATE OF retain their own
        // consistent read. Rebuild all private stores on the next lock pass.
        let latest = has_match
            .then(|| db.session_statement_view_with_guard(txn.txn_id, txn.isolation, None, false));
        let lock_view = latest.as_ref().map_or(
            TxnView {
                snapshot_scn: u64::MAX,
                ..current
            },
            |v| v.0,
        );
        let scores = if has_match {
            bind_match_columns(db, &mut query)?
        } else {
            Vec::new()
        };
        let mut sources = Vec::new();
        let mut stores = HashMap::new();
        let alias = visible_name(&query.from[0]);
        let token = bind_source(
            db,
            if clauses[0].is_some() {
                lock_view
            } else {
                current
            },
            &mut query.from[0],
            &mut query.derived,
            &mut sources,
            &mut stores,
            &skipped,
            clauses[0]
                .as_ref()
                .is_some_and(|clause| clause.mode == crate::parser::LockClauseMode::ForUpdate),
            scores.first().map_or(&[], Vec::as_slice),
            points.as_ref(),
        )?;
        query.table = Some(query.from[0].name.clone());
        query.projection.push(SelectItem::Expr {
            expr: Expr::CompoundIdentifier(vec![alias, token.clone()]),
            alias: Some(token),
        });
        for (index, join) in query.joins.iter_mut().enumerate() {
            let alias = visible_name(&join.table);
            let token = bind_source(
                db,
                if clauses[index + 1].is_some() {
                    lock_view
                } else {
                    current
                },
                &mut join.table,
                &mut join.derived,
                &mut sources,
                &mut stores,
                &skipped,
                clauses[index + 1]
                    .as_ref()
                    .is_some_and(|clause| clause.mode == crate::parser::LockClauseMode::ForUpdate),
                scores.get(index + 1).map_or(&[], Vec::as_slice),
                points.as_ref(),
            )?;
            query.projection.push(SelectItem::Expr {
                expr: Expr::CompoundIdentifier(vec![alias, token.clone()]),
                alias: Some(token),
            });
        }
        let aggregate_query = aggregate.then(|| {
            let mut final_query = query.clone();
            final_query.projection.truncate(visible_width);
            final_query
        });
        let token_offset = if aggregate {
            query.projection.drain(..visible_width);
            query.distinct = false;
            query.group_by.clear();
            query.grouping_sets.clear();
            query.group_by_modifier = crate::parser::GroupByModifier::None;
            query.having = None;
            query.order_by.clear();
            query.limit = None;
            query.offset = None;
            0
        } else {
            visible_width
        };
        let QueryResponse::ResultSet(mut result) =
            super::cte::with_cte_registry_extended(stores.clone(), || {
                execute_select(db, current, query, registry)?.materialize()
            })?
        else {
            return Err(unsupported());
        };
        let mut candidates = vec![std::collections::BTreeSet::new(); sources.len()];
        result.rows.retain(|row| {
            !sources.iter().enumerate().any(|(i, source)| {
                let index = match &row[token_offset + i] {
                    Value::UInt(n) => Some(*n as usize),
                    Value::Int(n) => Some(*n as usize),
                    _ => None,
                };
                index.is_some_and(|index| skipped.contains(&(i, source.rows[index])))
            })
        });
        // Apply the window only after excluding locked source rows. Retries
        // can now refill it from later candidates without locking the tail.
        if let Some(limit) = output_limit.filter(|_| !aggregate) {
            result.rows.truncate(output_offset.saturating_add(limit));
        }
        for row in &result.rows {
            for (i, source) in sources.iter().enumerate() {
                if clauses[i].is_none() {
                    continue;
                }
                let index = match &row[token_offset + i] {
                    Value::UInt(n) => *n as usize,
                    Value::Int(n) => *n as usize,
                    Value::Null => continue,
                    _ => return Err(unsupported()),
                };
                let origin = source.rows[index];
                if !held.contains(&(i, origin)) {
                    candidates[i].insert(origin);
                }
            }
        }
        if candidates.iter().all(|rows| rows.is_empty()) {
            if let Some(query) = aggregate_query {
                return super::cte::with_cte_registry_extended(stores, || {
                    execute_select(db, current, query, registry)?
                        .materialize()
                        .map(Some)
                });
            }
            if skip_locked && output_offset > 0 {
                result.rows.drain(..output_offset.min(result.rows.len()));
            }
            if skip_locked && !aggregate {
                let mut needed = HashSet::new();
                for row in &result.rows {
                    for (index, source) in sources.iter().enumerate() {
                        let position = match &row[token_offset + index] {
                            Value::UInt(n) => Some(*n as usize),
                            Value::Int(n) => Some(*n as usize),
                            _ => None,
                        };
                        if let Some(position) = position {
                            // Aliases retain separate candidate sets, but
                            // release is by physical identity across aliases.
                            if clauses[index].is_some() {
                                needed.insert(source.rows[position]);
                            }
                        }
                    }
                }
                for &origin in &newly_held {
                    if !needed.contains(&origin) {
                        db.release_new_row_lock(txn.txn_id, origin.storage_id, origin.row_id);
                    }
                }
            }
            result.columns.truncate(visible_width);
            for row in &mut result.rows {
                row.truncate(visible_width);
            }
            return Ok(Some(QueryResponse::ResultSet(result)));
        }
        let mut order = (0..sources.len()).collect::<Vec<_>>();
        order.sort_by_key(|&i| sources[i].table.id);
        for i in order {
            let Some(clause) = clauses[i].clone() else {
                continue;
            };
            let source = &sources[i];
            let rows = candidates[i].iter().copied().collect::<Vec<_>>();
            let previously_held = rows
                .iter()
                .copied()
                .filter(|origin| {
                    db.txn_holds_row_lock(txn.txn_id, origin.storage_id, origin.row_id)
                })
                .collect::<HashSet<_>>();
            let acquired =
                super::dml::apply_lock_clause(db, current, &source.table, &rows, clause)?;
            for row in &acquired {
                if !previously_held.contains(row) {
                    newly_held.insert(*row);
                }
                held.insert((i, *row));
            }
            for row in rows {
                if !held.contains(&(i, row)) {
                    skipped.insert((i, row));
                }
            }
        }
    }
}
