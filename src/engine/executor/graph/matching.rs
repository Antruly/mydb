mod aggregate;
mod bounded;
mod distinct;
mod intersection;
mod ordered;
mod prefix;
mod ranked;
mod reductions;
mod shortest;
use super::storage::{
    adjacency_batch_size, AdjacencyBounds, ElementRef, GraphStore, LabeledNeighbor, Neighbor,
    ADJACENCY_WINDOW_SIZE,
};
use super::values::{self, eval, Bindings, Bound, Path};
use super::*;
use crate::graph::{Change, Element, Operator, PathMode, Pattern, Projection, Step};
use serde_json::{Map, Value as Json};
use smallvec::SmallVec;
use std::borrow::Cow;

fn recheck_targets<'p>(
    store: &mut GraphStore<'_>,
    program: &'p Program,
    position: usize,
    rows: &mut Vec<Bindings<'p>>,
    entries: &[ElementRef],
) -> Result<bool, QueryError> {
    let simple = match program.clauses[..position].split_last() {
        Some((
            Clause::Match {
                optional: false,
                patterns,
                predicate,
            },
            prefix,
        )) if prefix
            .iter()
            .all(|c| matches!(c, Clause::For(..) | Clause::ForJson(..))) =>
        {
            match patterns.as_slice() {
                [p] if p.steps.is_empty() => p
                    .start
                    .variable
                    .as_ref()
                    .map(|name| (name, &p.start, predicate.as_ref())),
                _ => None,
            }
        }
        _ => None,
    };
    if !store.lock_targets(entries, simple.is_some())? {
        return Ok(false);
    }
    let (name, element, predicate) = simple.expect("only single-node matches can be rechecked");
    let mut keep = 0;
    for i in 0..rows.len() {
        let row = &rows[i];
        let Some(Bound::Element(entry)) = row.get(name) else {
            continue;
        };
        if store.lookup(entry.id)? == Some(*entry)
            && match_element(store, &program.atoms, row, element, *entry)?.is_some()
            && passes(store, &program.atoms, row, predicate)?
        {
            rows.swap(i, keep);
            keep += 1;
        }
    }
    rows.truncate(keep);
    Ok(true)
}

pub(super) fn execute(
    store: &mut GraphStore<'_>,
    program: &Program,
    row_goal: Option<usize>,
    sql_output: Option<&mut Option<(super::super::cte::CteSpillBuilder, usize)>>,
) -> Result<QueryResponse, QueryError> {
    let columns = program_columns(program);
    let bounded = bounded::rows(store, program, row_goal)?;
    if let Some(t) = &mut store.trace {
        t.bounded_scans += u64::from(bounded.is_some());
        t.row_goal = row_goal;
        if bounded.is_some() {
            t.algorithm("bounded");
        }
    }
    let skip = if bounded.is_some() {
        program.clauses.len()
    } else {
        0
    };
    let mut rows = bounded.unwrap_or_else(|| vec![Bindings::new()]);
    let mut weights = None;
    let mut affected = 0u64;
    for (position, clause) in program.clauses.iter().enumerate().skip(skip) {
        crate::engine::cancel::check_cancelled()?;
        match clause {
            Clause::ForTable(name, slot) => {
                let Some(Expr::Subquery(query)) = program.atoms.get(*slot) else {
                    return Err(invalid("Invalid GRAPH_TABLE seed SELECT"));
                };
                rows = relational::seed_rows(store, name, query)?;
                if let Some(t) = &mut store.trace {
                    t.seed_rows += rows.len() as u64;
                }
            }
            Clause::ForJson(name, array) => {
                let Json::String(text) = eval(store, &program.atoms, &Bindings::new(), array)?
                else {
                    return Err(invalid("FOR IN JSON expects JSON array text"));
                };
                // Bound the transient serde tree before allocating it. The
                // per-binding reservation outlives this decoder workspace.
                let mut temp = super::super::mem_budget::ScopedCharge::new(0);
                temp.add(text.len().saturating_mul(64))?;
                let list: Vec<Json> = serde_json::from_str(&text)
                    .map_err(|_| invalid("FOR IN JSON expects a valid JSON array"))?;
                let mut next = Vec::new();
                for item in &list {
                    check_input(item)?;
                }
                for row in &rows {
                    for item in &list {
                        let mut out = row.clone();
                        out.insert(name, Bound::Scalar(item.clone()));
                        reserve_binding(store, &out)?;
                        next.push(out);
                    }
                }
                if let Some(t) = &mut store.trace {
                    t.seed_rows += next.len() as u64;
                }
                rows = next;
            }
            Clause::For(name, list) => {
                let mut next = Vec::new();
                for row in &rows {
                    if row.contains_key(name) {
                        return Err(invalid(format!("Duplicate GQL binding '{name}'")));
                    }
                    for expression in list {
                        let value = eval(store, &program.atoms, row, expression)?;
                        let mut row = row.clone();
                        row.insert(name, Bound::Scalar(value));
                        reserve_binding(store, &row)?;
                        next.push(row);
                    }
                }
                if let Some(t) = &mut store.trace {
                    t.seed_rows += next.len() as u64;
                }
                rows = next;
            }
            Clause::Match {
                optional,
                patterns,
                predicate,
            } => {
                if let Some(projection) = program
                    .result
                    .as_ref()
                    .filter(|p| matches!(p.limit, Some(Expression::PerInputLimit(_))))
                {
                    store.algorithm("per_input_top_k");
                    return per_input(store, program, projection, columns, rows, position);
                }
                if program
                    .clauses
                    .last()
                    .is_some_and(|last| std::ptr::eq(last, clause))
                {
                    if let Some(counts) = aggregate::optional_weights(
                        store,
                        program.result.as_ref(),
                        clause,
                        &mut rows,
                    )? {
                        store.algorithm("optional_weights");
                        weights = Some(counts);
                        continue;
                    }
                }
                if patterns.len() > 1 {
                    if let Some(count) = aggregate::independent_count(store, program)? {
                        store.algorithm("independent_count");
                        return Ok(QueryResponse::ResultSet(ResultSet {
                            memory: Default::default(),
                            columns,
                            rows: vec![vec![Value::Int(count)]],
                        }));
                    }
                }
                if let Some(count) = degree_count(store, program, &rows)? {
                    store.algorithm("degree_count");
                    return Ok(QueryResponse::ResultSet(ResultSet {
                        memory: Default::default(),
                        columns,
                        rows: vec![vec![Value::Int(count)]],
                    }));
                }
                if let Some((groups, counts)) = aggregate::weighted_roots(store, program, &rows)? {
                    store.algorithm("weighted_roots");
                    rows = groups;
                    weights = Some(counts);
                    continue;
                }
                if let Some(endpoints) = distinct::targets(store, program, &rows)? {
                    store.algorithm("distinct_targets");
                    rows = endpoints;
                    continue;
                }
                if let Some(winners) = ordered::candidates(store, program, &rows)? {
                    store.algorithm("ordered_index");
                    rows = winners;
                    continue;
                }
                rows = match_clause(
                    store,
                    &program.atoms,
                    rows,
                    patterns,
                    predicate.as_ref(),
                    *optional,
                )?;
            }
            Clause::Merge(node) => {
                for row in &mut rows {
                    crate::engine::cancel::check_cancelled()?;
                    let props = properties(store, &program.atoms, row, node)?;
                    let (entry, inserted) = store.merge_node(&node.labels, props)?;
                    bind_inserted(row, node, entry)?;
                    affected += u64::from(inserted);
                }
            }
            Clause::MergeEdge {
                from,
                to,
                direction,
                edge,
            } => {
                for row in &mut rows {
                    crate::engine::cancel::check_cancelled()?;
                    let (Bound::Element(src), Bound::Element(dst)) =
                        (values::binding(row, from)?, values::binding(row, to)?)
                    else {
                        return Err(invalid("Edge MERGE requires bound nodes"));
                    };
                    let props = properties(store, &program.atoms, row, edge)?;
                    let (entry, inserted) =
                        store.merge_edge(*src, *dst, *direction, &edge.labels, props)?;
                    bind_inserted(row, edge, entry)?;
                    affected += u64::from(inserted);
                }
            }
            Clause::Insert(patterns) => {
                for row in &mut rows {
                    for pattern in patterns {
                        let (mut node, inserted) =
                            insert_node(store, &program.atoms, row, &pattern.start)?;
                        affected += u64::from(inserted);
                        for step in &pattern.steps {
                            let (next, inserted) =
                                insert_node(store, &program.atoms, row, &step.node)?;
                            let props = properties(store, &program.atoms, row, &step.edge)?;
                            let edge = store.insert_edge(
                                node,
                                next,
                                step.direction,
                                &step.edge.labels,
                                props,
                            )?;
                            bind_inserted(row, &step.edge, edge)?;
                            affected += 1 + u64::from(inserted);
                            node = next;
                        }
                    }
                }
            }
            Clause::Set(changes) | Clause::Remove(changes) => {
                let set = matches!(clause, Clause::Set(_));
                let mut targets = SmallVec::<[ElementRef; 4]>::new();
                let mut budget = super::super::mem_budget::ScopedCharge::new(0);
                for row in &rows {
                    for change in changes {
                        let (Change::Property { variable, .. } | Change::Label { variable, .. }) =
                            change;
                        if let Bound::Element(entry) = values::binding(row, variable)? {
                            if targets.len() == targets.capacity() {
                                budget.add(
                                    targets
                                        .len()
                                        .saturating_mul(2 * std::mem::size_of::<ElementRef>()),
                                )?;
                            }
                            targets.push(*entry);
                        }
                    }
                }
                targets.sort_unstable();
                targets.dedup();
                recheck_targets(store, program, position, &mut rows, &targets)?;
                for row in &rows {
                    for change in changes {
                        let (variable, key, expression, label) = match change {
                            Change::Property {
                                variable,
                                key,
                                value,
                            } => (variable, key, value.as_ref(), false),
                            Change::Label { variable, label } => (variable, label, None, true),
                        };
                        match values::binding(row, variable)? {
                            Bound::Null => continue,
                            Bound::Element(entry) => {
                                let value = if label && set {
                                    Some(Json::Bool(true))
                                } else {
                                    expression
                                        .map(|expr| eval(store, &program.atoms, row, expr))
                                        .transpose()?
                                };
                                check_scalar(value.as_ref())?;
                                store.change_locked(*entry, key, value, label)?;
                                affected += 1;
                            }
                            _ => {
                                return Err(invalid(
                                    "SET and REMOVE require node or edge variables",
                                ))
                            }
                        }
                    }
                }
            }
            Clause::Delete { detach, variables } => {
                let mut elements = HashSet::new();
                let mut budget = super::super::mem_budget::ScopedCharge::new(0);
                for row in &rows {
                    for variable in variables {
                        match values::binding(row, variable)? {
                            Bound::Null => (),
                            Bound::Element(entry) => {
                                if !elements.contains(entry) {
                                    budget.add(128)?;
                                    elements.insert(*entry);
                                }
                            }
                            _ => return Err(invalid("DELETE requires node or edge variables")),
                        }
                    }
                }
                // Explicitly selected edges are removed before their endpoints.
                let mut elements: Vec<_> = elements.into_iter().collect();
                elements.sort_unstable();
                if recheck_targets(store, program, position, &mut rows, &elements)? {
                    let live: HashSet<_> = rows
                        .iter()
                        .flat_map(|row| {
                            variables.iter().filter_map(|var| match row.get(var) {
                                Some(Bound::Element(e)) => Some(*e),
                                _ => None,
                            })
                        })
                        .collect();
                    elements.retain(|entry| live.contains(entry));
                }
                elements.sort_unstable_by_key(|entry| (entry.node(), entry.id));
                let mut removed = HashSet::new();
                for entry in elements {
                    if store.delete_locked(entry, *detach, &mut removed)? {
                        removed.insert(entry.id);
                        affected += 1;
                    }
                }
                for row in &mut rows {
                    row.invalidate(&removed);
                }
            }
        }
    }

    let Some(ref projection) = program.result else {
        return Ok(QueryResponse::OkAffected {
            affected_rows: affected,
        });
    };
    let limit = projection
        .limit
        .as_ref()
        .map(|expr| {
            eval(store, &program.atoms, &Bindings::new(), expr)?
                .as_u64()
                .ok_or_else(|| invalid("GQL LIMIT requires a nonnegative integer"))
        })
        .transpose()?
        .unwrap_or(u64::MAX);
    if projection.items.iter().any(|(expr, _)| expr.is_aggregate()) {
        return grouped_result(
            store,
            &program.atoms,
            &projection,
            columns,
            rows,
            limit,
            weights.as_deref(),
        );
    }
    if projection.order.is_empty() && !projection.distinct {
        rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    }
    let wire_order = result_integer_order(&projection, &columns);
    let input = GraphProjection {
        atoms: &program.atoms,
        projection: &projection,
        columns: &columns,
        limit,
        wire_order: wire_order.is_some(),
    };
    if !projection.distinct
        && wire_order.is_none()
        && !projection.order.is_empty()
        && limit > 0
        && limit < (rows.len() / 2) as u64
    {
        store.algorithm("top_k");
        let winners = input.top_k(store, rows, limit as usize)?;
        let result = input
            .project_slice(store, &winners)?
            .into_iter()
            .map(|(row, _)| row)
            .collect();
        return Ok(QueryResponse::ResultSet(ResultSet {
            memory: Default::default(),
            columns,
            rows: result,
        }));
    }
    if let Some((0, ascending)) = wire_order {
        if !projection.distinct
            && matches!(columns.as_slice(), [c] if c.column_type == ColumnType::LongLong)
        {
            let mut integers =
                input.project(store, &rows, GraphProjection::project_integer_slice)?;
            let key = |cell: &Option<i64>| (cell.is_none(), cell.unwrap_or_default());
            let take = usize::try_from(limit).unwrap_or(usize::MAX);
            if take < integers.len() / 2 {
                store.algorithm("integer_top_k");
                integers.select_nth_unstable_by(take, |a, b| {
                    if ascending {
                        key(a).cmp(&key(b))
                    } else {
                        key(b).cmp(&key(a))
                    }
                });
                integers.truncate(take);
            }
            integers.sort_unstable_by_key(key);
            if !ascending {
                integers.reverse();
            }
            integers.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
            store.charge(
                integers.len() * super::super::mem_budget::estimate_row_bytes(&[Value::Null]),
            )?;
            let rows = integers
                .into_iter()
                .map(|cell| vec![cell.map_or(Value::Null, Value::Int)])
                .collect();
            return Ok(QueryResponse::ResultSet(ResultSet::new(columns, rows)));
        }
    }
    // SQL may have a residual filter, so its LIMIT cannot generally be
    // pushed into graph matching. Spool large, unranked projections as
    // they are produced instead of allocating the entire wire row set.
    if let Some(output) = sql_output
        .filter(|_| projection.order.is_empty() && !projection.distinct && rows.len() > 1024)
    {
        let mut spool = super::super::cte::CteSpillBuilder::new(
            columns.clone(),
            store.projection_source().0.data_dir().to_path_buf(),
        );
        let count = rows.len();
        input.project_into(store, &rows, Some(&mut spool))?;
        *output = Some((spool, count));
        return Ok(QueryResponse::ResultSet(ResultSet {
            memory: Default::default(),
            columns,
            rows: Vec::new(),
        }));
    }
    let mut result = input.project(store, &rows, GraphProjection::project_slice)?;
    let mut result = if let Some((column, asc)) = wire_order {
        let mut wire: Vec<_> = result.into_iter().map(|(row, _)| row).collect();
        let keys = wire.iter().map(|row| row[column].clone()).collect();
        super::super::sort::sort_by_precomputed_single_key(
            &mut wire,
            super::super::sort::SortField {
                ascending: asc,
                nulls_first: !asc,
                collation_id: None,
            },
            keys,
        );
        wire
    } else {
        if !projection.order.is_empty() {
            result.sort_by(|(_, a), (_, b)| {
                a.iter()
                    .zip(b)
                    .zip(&projection.order)
                    .find_map(|((a, b), (_, desc))| {
                        let cmp = values::sort_cmp(a, b);
                        (cmp != Ordering::Equal).then(|| if *desc { cmp.reverse() } else { cmp })
                    })
                    .unwrap_or(Ordering::Equal)
            });
        }
        result.into_iter().map(|(row, _)| row).collect()
    };
    result.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    Ok(QueryResponse::ResultSet(ResultSet {
        memory: Default::default(),
        columns,
        rows: result,
    }))
}

// Partition by input position rather than by the business key. Evaluate
// each expansion once, retaining only its winners for the final result.
fn per_input<'p>(
    store: &mut GraphStore<'_>,
    program: &'p Program,
    projection: &'p Projection,
    columns: Vec<Column>,
    seeds: Vec<Bindings<'p>>,
    position: usize,
) -> Result<QueryResponse, QueryError> {
    let limit = eval(
        store,
        &program.atoms,
        &Bindings::new(),
        projection.limit.as_ref().unwrap(),
    )?
    .as_u64()
    .ok_or_else(|| invalid("GQL LIMIT requires a nonnegative integer"))?;
    let input = GraphProjection {
        atoms: &program.atoms,
        projection,
        columns: &columns,
        limit,
        wire_order: true,
    };
    let mut output = Vec::new();
    for seed in seeds {
        crate::engine::cancel::check_cancelled()?;
        let mut rows = vec![seed];
        for clause in &program.clauses[position..] {
            let Clause::Match {
                patterns,
                optional,
                predicate,
            } = clause
            else {
                return Err(invalid("Only MATCH may follow a partitioned FOR"));
            };
            rows = match_clause(
                store,
                &program.atoms,
                rows,
                patterns,
                predicate.as_ref(),
                *optional,
            )?;
        }
        let k = rows.len().min(usize::try_from(limit).unwrap_or(usize::MAX));
        if k == 0 {
            continue;
        }
        let winners = input.top_k(store, rows, k)?;
        output.extend(
            input
                .project_slice(store, &winners)?
                .into_iter()
                .map(|(row, _)| row),
        );
    }
    Ok(QueryResponse::ResultSet(ResultSet {
        memory: Default::default(),
        columns,
        rows: output,
    }))
}

fn grouped_result(
    store: &mut GraphStore<'_>,
    atoms: &[Expr],
    projection: &Projection,
    columns: Vec<Column>,
    rows: Vec<Bindings<'_>>,
    limit: u64,
    weights: Option<&[i64]>,
) -> Result<QueryResponse, QueryError> {
    store.algorithm("hash_aggregate");
    #[derive(Hash, PartialEq, Eq)]
    enum GroupKey {
        Scalar(Json),
        Encoded(Vec<u8>),
    }
    let mut groups = Vec::<Vec<Json>>::new();
    let mut indices = crate::util::fast_hash::ah_hash_map();
    let mut variables = SmallVec::new();
    let mut fields = SmallVec::new();
    #[derive(Hash, PartialEq, Eq)]
    enum DistinctKey {
        Element(u64),
        Value(Vec<u8>),
    }
    let mut distinct_counts = crate::util::fast_hash::ah_hash_set();
    let mut counts = Vec::new();
    let mut reductions = Vec::new();
    let mut states = Vec::<reductions::Accumulator>::new();
    let mut keys = Vec::new();
    for (slot, (expr, _)) in projection.items.iter().enumerate() {
        if let Expression::Reduce(kind, arg) = expr {
            reductions.push((slot, *kind, arg.as_ref()));
            collect_properties(arg, &mut variables, &mut fields);
        } else if let Expression::CountDistinct(arg) = expr {
            counts.push((slot, Some(arg.as_ref()), true));
            collect_properties(arg, &mut variables, &mut fields);
        } else if let Expression::Count(argument) = expr {
            counts.push((slot, argument.as_deref(), false));
            if let Some(arg) = argument {
                collect_properties(arg, &mut variables, &mut fields);
            }
        } else {
            keys.push((slot, expr));
            collect_properties(expr, &mut variables, &mut fields);
        }
    }
    let empty = vec![Json::from(0); columns.len()];
    let add_states = |states: &mut Vec<reductions::Accumulator>,
                      store: &mut GraphStore<'_>|
     -> Result<(), QueryError> {
        if !reductions.is_empty() {
            store.charge(
                reductions
                    .len()
                    .saturating_mul(2 * std::mem::size_of::<reductions::Accumulator>()),
            )?;
            states.resize_with(states.len() + reductions.len(), Default::default);
        }
        Ok(())
    };
    if keys.is_empty() {
        add_states(&mut states, store)?;
        groups.push(empty.clone());
    }
    for (batch, window) in rows.chunks(512).enumerate() {
        crate::engine::cancel::check_cancelled()?;
        preload_projection_batch(store, window, &variables, &fields)?;
        for (offset, row) in window.iter().enumerate() {
            let index = if keys.is_empty() {
                0
            } else {
                let key = keys
                    .iter()
                    .map(|(_, expr)| eval(store, atoms, row, expr))
                    .collect::<Result<Vec<_>, _>>()?;
                let group_key = match key.as_slice() {
                    [value] if !value.is_object() && !value.is_array() => {
                        GroupKey::Scalar(values::distinct_value(value))
                    }
                    _ => {
                        let normalized: Vec<_> = key.iter().map(values::distinct_value).collect();
                        GroupKey::Encoded(
                            serde_json::to_vec(&normalized)
                                .map_err(|_| invalid("Cannot encode graph grouping key"))?,
                        )
                    }
                };
                if let Some(index) = indices.get(&group_key) {
                    *index
                } else {
                    let bytes = match &group_key {
                        GroupKey::Scalar(value) => json_size(value),
                        GroupKey::Encoded(bytes) => bytes.capacity(),
                    };
                    store.charge(
                        bytes
                            + 96
                            + empty.len() * std::mem::size_of::<Json>()
                            + key.iter().map(json_size).sum::<usize>(),
                    )?;
                    let index = groups.len();
                    indices.insert(group_key, index);
                    let mut values = empty.clone();
                    for ((slot, _), value) in keys.iter().zip(key) {
                        values[*slot] = value;
                    }
                    add_states(&mut states, store)?;
                    groups.push(values);
                    index
                }
            };
            for (n, (_, kind, arg)) in reductions.iter().enumerate() {
                let v = eval(store, atoms, row, arg)?;
                states[index * reductions.len() + n].add(*kind, v, store)?;
            }
            let group = &mut groups[index];
            for &(slot, arg, distinct) in &counts {
                if distinct {
                    let expr = arg.expect("COUNT DISTINCT requires an argument");
                    let element = match expr {
                        Expression::Variable(name) => match values::binding(row, name)? {
                            Bound::Element(e) => Some(e.id),
                            _ => None,
                        },
                        _ => None,
                    };
                    let key = if let Some(id) = element {
                        DistinctKey::Element(id)
                    } else {
                        let v = eval(store, atoms, row, expr)?;
                        if v.is_null() {
                            continue;
                        }
                        DistinctKey::Value(
                            serde_json::to_vec(&values::distinct_value(&v))
                                .map_err(|_| invalid("Cannot encode distinct aggregate value"))?,
                        )
                    };
                    let bytes = match &key {
                        DistinctKey::Element(_) => 48,
                        DistinctKey::Value(v) => v.capacity() + 48,
                    };
                    if distinct_counts.insert((index, slot, key)) {
                        store.charge(bytes)?;
                        group[slot] = Json::from(group[slot].as_i64().unwrap() + 1);
                    }
                    continue;
                }
                let present = match arg {
                    None => true,
                    Some(Expression::Variable(name)) => !matches!(
                        values::binding(row, name)?,
                        Bound::Null | Bound::Scalar(Json::Null)
                    ),
                    Some(expr) => !eval(store, atoms, row, expr)?.is_null(),
                };
                if present {
                    group[slot] = Json::from(
                        group[slot]
                            .as_i64()
                            .unwrap()
                            .checked_add(weights.map_or(1, |w| w[batch * 512 + offset]))
                            .ok_or_else(|| invalid("GQL COUNT overflow"))?,
                    );
                }
            }
        }
    }
    if !reductions.is_empty() {
        let mut states = states.into_iter();
        for group in &mut groups {
            for &(slot, kind, _) in &reductions {
                group[slot] = states
                    .next()
                    .expect("one state per grouped reduction")
                    .finish(kind)?;
            }
        }
    }
    let order = projection
        .order
        .iter()
        .map(|(expr, desc)| {
            let alias = if let Expression::Variable(name) = expr {
                projection.items.iter().position(|(_, a)| a == name)
            } else {
                None
            };
            alias
                .or_else(|| projection.items.iter().position(|(item, _)| item == expr))
                .map(|slot| (slot, *desc))
                .ok_or_else(|| invalid("Invalid grouped ORDER BY"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if !order.is_empty() {
        groups.sort_by(|a, b| {
            for &(slot, desc) in &order {
                let ordering = values::sort_cmp(&a[slot], &b[slot]);
                if ordering != Ordering::Equal {
                    return if desc { ordering.reverse() } else { ordering };
                }
            }
            Ordering::Equal
        });
    }
    groups.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    let rows = groups
        .into_iter()
        .map(|group| {
            group
                .into_iter()
                .zip(&columns)
                .map(|(value, col)| values::wire(value, &col.column_type))
                .collect()
        })
        .collect();
    Ok(QueryResponse::ResultSet(ResultSet::new(columns, rows)))
}

fn result_integer_order(projection: &Projection, columns: &[Column]) -> Option<(usize, bool)> {
    let [(order, descending)] = projection.order.as_slice() else {
        return None;
    };
    // Repeating a projected integer expression has the same ordering and
    // NULL placement as its alias. Evaluate it just once for each input.
    let slot = match order {
        Expression::Variable(alias) => projection
            .items
            .iter()
            .position(|(_, name)| name == alias)?,
        _ if projection.items.len() == 1 && projection.items[0].0 == *order => 0,
        _ => return None,
    };
    matches!(
        columns[slot].column_type,
        ColumnType::LongLong | ColumnType::Tiny
    )
    .then_some((slot, !descending))
}

type GraphResultRows = Vec<(Vec<Value>, Vec<Json>)>;

struct GraphProjection<'a> {
    atoms: &'a [Expr],
    projection: &'a Projection,
    columns: &'a [Column],
    limit: u64,
    wire_order: bool,
}

impl GraphProjection<'_> {
    fn top_k<'p>(
        &self,
        store: &mut GraphStore<'_>,
        mut rows: Vec<Bindings<'p>>,
        k: usize,
    ) -> Result<Vec<Bindings<'p>>, QueryError> {
        let order: Vec<_> = self
            .projection
            .order
            .iter()
            .map(|(expr, desc)| {
                let source = match expr {
                    Expression::Variable(name) => self
                        .projection
                        .items
                        .iter()
                        .find(|(_, alias)| alias == name)
                        .map(|(value, _)| value)
                        .unwrap_or(expr),
                    _ => expr,
                };
                (source, *desc)
            })
            .collect();
        let mut variables = SmallVec::new();
        let mut fields = SmallVec::new();
        for (expr, _) in &order {
            collect_properties(expr, &mut variables, &mut fields);
        }
        let compare = |a: &(usize, Vec<Json>, usize), b: &(usize, Vec<Json>, usize)| {
            for ((a, b), (_, desc)) in a.1.iter().zip(&b.1).zip(&order) {
                let cmp = values::sort_cmp(a, b);
                if cmp != Ordering::Equal {
                    return if *desc { cmp.reverse() } else { cmp };
                }
            }
            a.0.cmp(&b.0)
        };
        let mut scratch = super::super::mem_budget::ScopedCharge::for_budget(
            super::super::mem_budget::current_budget(),
        );
        let capacity = k * 2;
        scratch.add(capacity * std::mem::size_of::<(usize, Vec<Json>, usize)>())?;
        let mut best = Vec::with_capacity(capacity);
        let mut validated = vec![None; self.projection.items.len()];
        for (batch, window) in rows.chunks(512).enumerate() {
            crate::engine::cancel::check_cancelled()?;
            preload_projection_batch(store, window, &variables, &fields)?;
            for (slot, row) in window.iter().enumerate() {
                // Preserve errors in expressions on rows discarded by LIMIT. A graph
                // element property is a scalar, so converting it to text is total.
                for (last, (expr, _)) in validated.iter_mut().zip(&self.projection.items) {
                    let (source, total_cast) = match expr {
                        Expression::Cast(inner, kind) => (inner.as_ref(), *kind == Cast::String),
                        other => (other, true),
                    };
                    if let Expression::Property(name, _) = source {
                        match row.get(name) {
                            Some(Bound::Element(entry)) => {
                                if total_cast || *last == Some(*entry) {
                                    continue;
                                }
                                eval(store, self.atoms, row, expr)?;
                                *last = Some(*entry);
                                continue;
                            }
                            Some(Bound::Null) => continue,
                            _ => (),
                        }
                    }
                    eval(store, self.atoms, row, expr)?;
                }
                let keys = order
                    .iter()
                    .map(|(key, _)| eval(store, self.atoms, row, key))
                    .collect::<Result<Vec<_>, _>>()?;
                let bytes = keys.iter().map(json_size).sum();
                scratch.add(bytes)?;
                best.push((batch * 512 + slot, keys, bytes));
                if best.len() == capacity {
                    best.select_nth_unstable_by(k, compare);
                    let freed = best.drain(k..).map(|(_, _, bytes)| bytes).sum();
                    scratch.release_bytes(freed);
                }
            }
        }
        best.sort_unstable_by(compare);
        store.charge(k * std::mem::size_of::<Bindings<'p>>())?;
        Ok(best
            .into_iter()
            .take(k)
            .map(|(index, _, _)| std::mem::replace(&mut rows[index], Bindings::new()))
            .collect())
    }

    fn project<'p, R: Send>(
        &self,
        store: &mut GraphStore<'_>,
        rows: &[Bindings<'p>],
        project_slice: impl Fn(&Self, &mut GraphStore<'_>, &[Bindings<'p>]) -> Result<Vec<R>, QueryError>
            + Copy
            + Send,
    ) -> Result<Vec<R>, QueryError> {
        if rows.len() < 4096 || self.projection.distinct || self.projection.order.is_empty() {
            return project_slice(self, store, rows);
        }
        let Some(worker) = try_graph_read_worker(store.txn, store.share_read_snapshot) else {
            return project_slice(self, store, rows);
        };
        let context = super::super::select::execution_context::ExecutionContext::capture(store.txn);
        let (db, table) = store.projection_source();
        let txn = store.txn;
        let middle = (rows.len() / 2).div_ceil(1024) * 1024;
        let (left, right) = rows.split_at(middle);
        let attach_profile = store.worker_profile();
        crate::util::thread_spawn::scope(|scope| {
            let task = crate::util::thread_spawn::Builder::new()
                .stack_size(2 * 1024 * 1024)
                .spawn_scoped(scope, move || {
                    let _lease = worker;
                    context.run(db, || {
                        let mut store = GraphStore::new(db, table, txn)?;
                        attach_profile(&mut store)?;
                        let result = project_slice(self, &mut store, right)?;
                        Ok::<_, QueryError>((result, store.into_worker_usage()))
                    })
                });
            let Ok(task) = task else {
                return project_slice(self, store, rows);
            };
            let mut result = project_slice(self, store, left)?;
            let (mut right, usage) = task
                .join()
                .map_err(|_| invalid("Graph projection worker failed"))??;
            store.retain_worker_usage(usage);
            result.append(&mut right);
            Ok(result)
        })
    }

    // Sort a single integral result in a contiguous vector before creating
    // protocol rows. Equal values have identical wire representations.
    fn project_integer_slice(
        &self,
        store: &mut GraphStore<'_>,
        rows: &[Bindings<'_>],
    ) -> Result<Vec<Option<i64>>, QueryError> {
        let expression = &self.projection.items[0].0;
        let mut variables = SmallVec::new();
        let mut fields = SmallVec::new();
        collect_properties(expression, &mut variables, &mut fields);
        store.charge(rows.len() * std::mem::size_of::<Option<i64>>())?;
        let mut values = Vec::with_capacity(rows.len());
        let columns_per_window = if self.limit < rows.len() as u64 / 2 {
            512
        } else if variables.len() == 1 && fields.len() == 1 {
            8192
        } else {
            1024
        };
        for window in rows.chunks(columns_per_window) {
            crate::engine::cancel::check_cancelled()?;
            preload_projection_batch(store, window, &variables, &fields)?;
            for row in window {
                let value = eval(store, self.atoms, row, expression)?;
                values.push(value.as_i64());
            }
        }
        Ok(values)
    }

    fn project_slice(
        &self,
        store: &mut GraphStore<'_>,
        rows: &[Bindings<'_>],
    ) -> Result<GraphResultRows, QueryError> {
        self.project_into(store, rows, None)
    }

    fn project_into(
        &self,
        store: &mut GraphStore<'_>,
        rows: &[Bindings<'_>],
        mut spool: Option<&mut super::super::cte::CteSpillBuilder>,
    ) -> Result<GraphResultRows, QueryError> {
        let Self {
            atoms,
            projection,
            columns,
            limit,
            wire_order,
        } = *self;
        let mut result = if spool.is_some() {
            Vec::new()
        } else {
            Vec::with_capacity(rows.len().min(limit as usize).min(1024))
        };
        let mut seen = HashSet::new();
        let mut output_bytes = 0usize;
        let mut property_variables = SmallVec::<[&str; 4]>::new();
        let mut property_fields = SmallVec::<[&str; 4]>::new();
        for expr in projection
            .items
            .iter()
            .map(|(expr, _)| expr)
            .chain(projection.order.iter().map(|(expr, _)| expr))
        {
            collect_properties(expr, &mut property_variables, &mut property_fields);
        }
        // Scalar projection can sort and deduplicate a wider set of heap
        // addresses within the existing per-statement projection allowance.
        // This keeps a heap page shared by many endpoints in one read batch.
        let window_rows = if !projection.distinct
            && property_fields.len() == 1
            && property_variables.len() == 1
        {
            8192
        } else {
            1024
        };
        'windows: for window in rows.chunks(window_rows) {
            if projection.order.is_empty() && result.len() as u64 >= limit {
                break;
            }
            preload_projection_batch(store, window, &property_variables, &property_fields)?;
            for row in window {
                if projection.order.is_empty() && result.len() as u64 >= limit {
                    break 'windows;
                }
                let (output, order) = if !projection.distinct
                    && (wire_order || projection.order.is_empty())
                {
                    let output = projection
                        .items
                        .iter()
                        .zip(columns)
                        .map(|((expr, _), column)| {
                            Ok(values::wire(
                                eval(store, atoms, row, expr)?,
                                &column.column_type,
                            ))
                        })
                        .collect::<Result<Vec<_>, QueryError>>()?;
                    (output, Vec::new())
                } else {
                    let projected = projection
                        .items
                        .iter()
                        .map(|(expr, _)| eval(store, atoms, row, expr))
                        .collect::<Result<Vec<_>, _>>()?;
                    if projection.distinct {
                        let key = serde_json::to_vec(
                            &projected
                                .iter()
                                .map(values::distinct_value)
                                .collect::<Vec<_>>(),
                        )
                        .map_err(|_| invalid("Cannot encode DISTINCT graph result"))?;
                        let bytes = key.capacity() + 48;
                        if !seen.insert(key) {
                            continue;
                        }
                        store.charge(bytes)?;
                    }
                    let order = if wire_order {
                        Vec::new()
                    } else {
                        projection
                            .order
                            .iter()
                            .map(|(expr, _)| {
                                if let Expression::Variable(alias) = expr {
                                    if let Some(index) =
                                        projection.items.iter().position(|(_, name)| name == alias)
                                    {
                                        return Ok(projected[index].clone());
                                    }
                                }
                                eval(store, atoms, row, expr)
                            })
                            .collect::<Result<Vec<_>, _>>()?
                    };
                    let output = projected
                        .into_iter()
                        .zip(columns)
                        .map(|(value, col)| values::wire(value, &col.column_type))
                        .collect::<Vec<_>>();

                    (output, order)
                };
                if let Some(sink) = spool.as_deref_mut() {
                    // Truncation by the graph's own limit already took place.
                    debug_assert!(order.is_empty());
                    sink.push(output)?;
                    continue;
                }
                output_bytes += super::super::mem_budget::estimate_row_bytes(&output)
                    + order.iter().map(json_size).sum::<usize>();
                if output_bytes >= 32 * 1024 {
                    store.charge(std::mem::take(&mut output_bytes))?;
                }
                result.push((output, order));
            }
        }

        store.charge(output_bytes)?;
        Ok(result)
    }
}

fn preload_projection_batch(
    store: &mut GraphStore<'_>,
    rows: &[Bindings<'_>],
    variables: &[&str],
    fields: &[&str],
) -> Result<(), QueryError> {
    if variables.is_empty() {
        return Ok(());
    }
    let ids = rows
        .iter()
        .flat_map(|row| {
            variables.iter().filter_map(|name| match row.get(name) {
                Some(Bound::Element(entry)) if !store.projection_has_all(entry.row, fields) => {
                    Some(entry.row)
                }
                _ => None,
            })
        })
        .collect();
    let field = match fields {
        [field] => Some(*field),
        _ => None,
    };
    store.preload_projection(ids, field)
}

fn collect_properties<'a>(
    expr: &'a Expression,
    variables: &mut SmallVec<[&'a str; 4]>,
    fields: &mut SmallVec<[&'a str; 4]>,
) {
    match expr {
        Expression::Property(variable, field) => {
            if !variables.contains(&variable.as_str()) {
                variables.push(variable);
            }
            if !fields.contains(&field.as_str()) {
                fields.push(field);
            }
        }
        Expression::Cast(expr, _) | Expression::Not(expr) | Expression::IsNull(expr, _) => {
            collect_properties(expr, variables, fields);
        }
        Expression::Coalesce(items) => {
            for expr in items {
                collect_properties(expr, variables, fields);
            }
        }
        Expression::PathElementId(_, index, _) => collect_properties(index, variables, fields),
        Expression::In(value, entries) => {
            collect_properties(value, variables, fields);
            for entry in entries {
                collect_properties(entry, variables, fields);
            }
        }
        Expression::Binary(left, _, right) => {
            collect_properties(left, variables, fields);
            collect_properties(right, variables, fields);
        }
        Expression::Record(items) => {
            for (_, expr) in items {
                collect_properties(expr, variables, fields);
            }
        }
        _ => (),
    }
}

fn json_size(value: &Json) -> usize {
    std::mem::size_of::<Json>()
        + match value {
            Json::String(value) => value.len(),
            Json::Array(values) => values.iter().map(json_size).sum(),
            Json::Object(values) => values
                .iter()
                .map(|(key, value)| key.len() + json_size(value))
                .sum(),
            _ => 0,
        }
}

pub(super) fn reserve_binding(
    store: &mut GraphStore<'_>,
    row: &Bindings<'_>,
) -> Result<(), QueryError> {
    let bytes = row
        .iter()
        .map(|(_, binding)| {
            std::mem::size_of::<(&str, Bound)>()
                + match binding {
                    Bound::Scalar(value) => json_size(value),
                    Bound::Group(elements) => std::mem::size_of_val(elements.as_slice()),
                    Bound::Path(path) => {
                        std::mem::size_of_val(path.edges.as_slice())
                            + std::mem::size_of_val(path.nodes.as_slice())
                            + path.cost.as_deref().map_or(0, json_size)
                    }
                    _ => 0,
                }
        })
        .sum::<usize>();
    store.charge(bytes + 128)
}

/// A plain one-hop count needs edge multiplicity, not a binding per neighbor.
/// The adjacency iterator already applies snapshot visibility, collapses extra
/// label entries and handles self-loops according to traversal direction.
fn degree_count<'p>(
    store: &mut GraphStore<'_>,
    program: &'p Program,
    inputs: &[Bindings<'p>],
) -> Result<Option<i64>, QueryError> {
    let Some(projection) = &program.result else {
        return Ok(None);
    };
    let [(Expression::Count(arg), _)] = projection.items.as_slice() else {
        return Ok(None);
    };
    let (input, clause) = match program.clauses.as_slice() {
        [clause] => (None, clause),
        [Clause::For(name, _) | Clause::ForJson(name, _) | Clause::ForTable(name, _), clause] => {
            (Some(name), clause)
        }
        _ => return Ok(None),
    };
    let Clause::Match {
        patterns,
        optional: false,
        predicate: None,
    } = clause
    else {
        return Ok(None);
    };
    let [pattern] = patterns.as_slice() else {
        return Ok(None);
    };
    let [step] = pattern.steps.as_slice() else {
        return Ok(None);
    };
    let end = step.node.variable.as_ref();
    if !projection.order.is_empty()
        || projection.limit.is_some()
        || store.txn.dirty_read
        || store.txn.historical
        || pattern.shortest
        || pattern.path.is_some()
        || pattern.mode != PathMode::Walk
        || step.quantified
        || step.edge.variable.is_some()
        || !step.edge.labels.is_empty()
        || !step.edge.properties.is_empty()
        || step.edge.predicate.is_some()
        || !step.node.labels.is_empty()
        || !step.node.properties.is_empty()
        || step.node.predicate.is_some()
        || end.is_some_and(|name| {
            Some(name) == input || Some(name) == pattern.start.variable.as_ref()
        })
    {
        return Ok(None);
    }
    if let Some(expr) = arg.as_deref() {
        if !matches!(expr, Expression::Variable(name) if Some(name) == end || Some(name) == pattern.start.variable.as_ref())
        {
            return Ok(None);
        }
    }
    let mut count = 0i64;
    for window in inputs.chunks(ADJACENCY_WINDOW_SIZE) {
        let mut anchors = Vec::new();
        for row in window {
            let (nodes, proof) = start_nodes(store, &program.atoms, row, &pattern.start, None)?;
            for node in nodes {
                if match_element_with_proof(
                    store,
                    &program.atoms,
                    row,
                    &pattern.start,
                    node,
                    proof,
                )?
                .is_some()
                {
                    anchors.push(node.id);
                }
            }
        }
        let size = adjacency_batch_size(store);
        for roots in anchors.chunks(ADJACENCY_WINDOW_SIZE.min(4 * size)) {
            let batches = store.adjacent_window(
                roots,
                step.direction,
                true,
                size,
                AdjacencyBounds::default(),
            )?;
            for (ids, batch) in roots.chunks(size).zip(batches) {
                if let Some(batch) = batch {
                    store.account_adjacency_batch(&batch)?;
                    count += ids.iter().map(|&id| batch.degree(id) as i64).sum::<i64>();
                } else {
                    for &id in ids {
                        count += store.adjacent(id, step.direction)?.len() as i64;
                    }
                }
            }
        }
    }
    Ok(Some(count))
}

fn match_clause<'p>(
    store: &mut GraphStore<'_>,
    atoms: &[Expr],
    rows: Vec<Bindings<'p>>,
    patterns: &'p [Pattern],
    predicate: Option<&Expression>,
    optional: bool,
) -> Result<Vec<Bindings<'p>>, QueryError> {
    if let [pattern] = patterns {
        if optional && rows.len() >= 16 && predicate.is_none() {
            if let Some(result) = join_bound_walk(store, atoms, &rows, pattern)? {
                return Ok(result);
            }
        }
        if !optional
            && (rows.len() >= 16
                || pattern.steps.len() > 1
                || (store.has_labeled_adjacency()
                    && pattern
                        .steps
                        .first()
                        .is_some_and(|step| covers_edge(&step.edge))))
            && pattern.mode == PathMode::Walk
            && !pattern.shortest
            && pattern.path.is_none()
            && !pattern.steps.is_empty()
            && pattern
                .steps
                .iter()
                .any(|step| !step.edge.labels.is_empty() || !step.node.labels.is_empty())
            && pattern.steps.iter().all(|step| !step.quantified)
        {
            store.algorithm("fixed_walk");
            return match_fixed_walk(store, atoms, rows, pattern, predicate);
        }
        if !optional && rows.len() == 1 {
            // No outer row needs to survive for optional fallback, and
            // there is no second pattern to consume intermediate bindings.
            return match_pattern(
                store,
                atoms,
                rows.into_iter().next().unwrap(),
                pattern,
                predicate,
            );
        }
    }
    let mut out = Vec::new();
    for outer in rows {
        let mut found = vec![outer.clone()];
        for pattern in patterns {
            let mut inner = Vec::new();
            for row in found {
                let local_predicate = (patterns.len() == 1).then_some(predicate).flatten();
                inner.extend(match_pattern(store, atoms, row, pattern, local_predicate)?);
            }
            found = inner;
        }
        let start = out.len();
        for row in found {
            if patterns.len() > 1 && !passes(store, atoms, &row, predicate)? {
                continue;
            }
            out.push(row);
        }
        if optional && out.len() == start {
            let mut fallback = outer;
            for pattern in patterns {
                optional_bind(&mut fallback, pattern.path.as_ref());
                optional_bind(&mut fallback, pattern.start.variable.as_ref());
                for step in &pattern.steps {
                    optional_bind(&mut fallback, step.edge.variable.as_ref());
                    optional_bind(&mut fallback, step.node.variable.as_ref());
                }
            }
            reserve_binding(store, &fallback)?;
            out.push(fallback);
        }
    }
    Ok(out)
}

// Share a fixed traversal across outer rows bound to different endpoints.
fn join_bound_walk<'p>(
    store: &mut GraphStore<'_>,
    atoms: &[Expr],
    rows: &[Bindings<'p>],
    pattern: &'p Pattern,
) -> Result<Option<Vec<Bindings<'p>>>, QueryError> {
    let Some(start) = pattern.start.variable.as_deref() else {
        return Ok(None);
    };
    let Some(end) = pattern
        .steps
        .last()
        .and_then(|s| s.node.variable.as_deref())
    else {
        return Ok(None);
    };
    let independent =
        |element: &Element| element.properties.is_empty() && element.predicate.is_none();
    if start == end
        || pattern.shortest
        || pattern.path.is_some()
        || pattern.mode != PathMode::Walk
        || !independent(&pattern.start)
        || !pattern
            .steps
            .iter()
            .all(|s| !s.quantified && independent(&s.edge) && independent(&s.node))
    {
        return Ok(None);
    }
    let locals: Vec<_> = pattern
        .steps
        .iter()
        .flat_map(|s| [s.edge.variable.as_deref(), s.node.variable.as_deref()])
        .flatten()
        .filter(|v| *v != start && *v != end)
        .collect();
    let mut anchors = crate::util::fast_hash::ah_hash_set();
    let mut seeds = Vec::new();
    let mut requested = crate::util::fast_hash::ah_hash_set();
    for row in rows {
        let (Some(Bound::Element(a)), Some(Bound::Element(b))) = (row.get(start), row.get(end))
        else {
            return Ok(None);
        };
        if locals.iter().any(|v| row.contains_key(v)) {
            return Ok(None);
        }
        requested.insert((a.id, b.id));
        if anchors.insert(a.id) {
            let mut seed = Bindings::new();
            seed.insert(start, Bound::Element(*a));
            seeds.push(seed);
        }
    }
    if seeds.len() > rows.len() / 2 {
        return Ok(None);
    }
    store.charge(requested.len() * 64 + seeds.len() * 128)?;
    let mut matches = crate::util::fast_hash::ah_hash_map::<(u64, u64), Vec<Bindings<'p>>>();
    for found in match_fixed_walk(store, atoms, seeds, pattern, None)? {
        if let (Some(Bound::Element(a)), Some(Bound::Element(b))) =
            (found.get(start), found.get(end))
        {
            let pair = (a.id, b.id);
            if requested.contains(&pair) {
                matches.entry(pair).or_default().push(found);
            }
        }
    }
    let mut out = Vec::new();
    for row in rows {
        let (Some(Bound::Element(a)), Some(Bound::Element(b))) = (row.get(start), row.get(end))
        else {
            unreachable!()
        };
        if let Some(found) = matches.get(&(a.id, b.id)) {
            for inner in found {
                let mut merged = row.clone();
                for (name, value) in inner.iter() {
                    if !merged.contains_key(name) {
                        merged.insert(name, value.clone());
                    }
                }
                reserve_binding(store, &merged)?;
                out.push(merged);
            }
        } else {
            let mut merged = row.clone();
            for name in &locals {
                if !merged.contains_key(name) {
                    merged.insert(name, Bound::Null);
                }
            }
            reserve_binding(store, &merged)?;
            out.push(merged);
        }
    }
    Ok(Some(out))
}

fn match_fixed_walk<'p>(
    store: &mut GraphStore<'_>,
    atoms: &[Expr],
    rows: Vec<Bindings<'p>>,
    pattern: &'p Pattern,
    predicate: Option<&Expression>,
) -> Result<Vec<Bindings<'p>>, QueryError> {
    let mut frontier = Vec::new();
    for row in rows {
        let (starts, proof) = start_nodes(
            store,
            atoms,
            &row,
            &pattern.start,
            start_filter(pattern, predicate),
        )?;
        for start in starts {
            if let Some(row) =
                match_element_with_proof(store, atoms, &row, &pattern.start, start, proof)?
            {
                reserve_binding(store, &row)?;
                frontier.push((start.id, row.into_owned()));
            }
        }
    }
    for (position, step) in pattern.steps.iter().enumerate() {
        if let [first, last] = &pattern.steps[position..] {
            if let Some(rows) = intersection::bound_tail(store, atoms, &frontier, first, last)? {
                frontier = rows;
                break;
            }
        }
        let (before, input) = (store.examined(), frontier.len());
        frontier = expand_frontier(store, atoms, &frontier, step)?;
        store.hop(step, 1, input, frontier.len(), before);
        if frontier.is_empty() {
            break;
        }
    }
    let mut out = Vec::new();
    for (_, row) in frontier {
        if passes(store, atoms, &row, predicate)? {
            out.push(row);
        }
    }
    Ok(out)
}

fn predicate_projection(element: &Element) -> Option<Option<&str>> {
    let variable = element.variable.as_deref()?;
    let mut variables = SmallVec::new();
    let mut fields = SmallVec::new();
    collect_properties(element.predicate.as_ref()?, &mut variables, &mut fields);
    variables
        .contains(&variable)
        .then(|| match fields.as_slice() {
            [field] => Some(*field),
            _ => None,
        })
}

fn covers_edge(edge: &Element) -> bool {
    !edge.labels.is_empty()
}

/// Partition independent roots in input order. Workers share the statement's
/// snapshot, cancellation context and memory budget. Each retains its own bindings.
fn expand_frontier<'p>(
    store: &mut GraphStore<'_>,
    atoms: &[Expr],
    roots: &[(u64, Bindings<'p>)],
    step: &'p Step,
) -> Result<Vec<(u64, Bindings<'p>)>, QueryError> {
    if roots.len() < 64
        || (roots.len() < 256 && step.edge.predicate.is_none() && step.node.predicate.is_none())
        || !store.share_read_snapshot
        || !covers_edge(&step.edge)
    {
        return expand_fixed_vertices(store, atoms, roots, step);
    }
    let mut workers = Vec::new();
    for _ in 1..roots.len().div_ceil(32).min(4) {
        let Some(worker) = try_graph_read_worker(store.txn, store.share_read_snapshot) else {
            break;
        };
        workers.push(worker);
    }
    if workers.is_empty() {
        return expand_fixed_vertices(store, atoms, roots, step);
    }
    let (db, table) = store.projection_source();
    let txn = store.txn;
    let mut chunks = roots.chunks(roots.len().div_ceil(workers.len() + 1));
    let first = chunks.next().unwrap();
    store.share_edge_budget();
    store.algorithm("parallel_frontier");
    let result = crate::util::thread_spawn::scope(|scope| {
        let mut tasks = Vec::new();
        for (chunk, lease) in chunks.zip(workers) {
            let table = table.clone();
            let context = super::super::select::execution_context::ExecutionContext::capture(txn);
            let attach_profile = store.worker_profile();
            let job = crate::util::thread_spawn::Builder::new()
                .stack_size(2 * 1024 * 1024)
                .spawn_scoped(scope, move || {
                    let _lease = lease;
                    context.run(db, || {
                        let mut local = GraphStore::new(db, table, txn)?;
                        attach_profile(&mut local)?;
                        let matches = expand_fixed_vertices(&mut local, atoms, chunk, step)?;
                        Ok::<_, QueryError>((matches, local.examined(), local.into_worker_usage()))
                    })
                });
            tasks.push((chunk, job));
        }
        let mut result = expand_fixed_vertices(store, atoms, first, step)?;
        for (chunk, task) in tasks {
            match task {
                Ok(task) => {
                    let (rows, edges, usage) = task
                        .join()
                        .map_err(|_| invalid("Graph traversal worker failed"))??;
                    store.add_worker_edges(edges)?;
                    store.retain_worker_usage(usage);
                    result.extend(rows);
                }
                Err(_) => result.extend(expand_fixed_vertices(store, atoms, chunk, step)?),
            }
        }
        Ok(result)
    });
    store.finish_parallel_step();
    result
}

fn expand_fixed_vertices<'p>(
    store: &mut GraphStore<'_>,
    atoms: &[Expr],
    starts: &[(u64, Bindings<'p>)],
    step: &'p Step,
) -> Result<Vec<(u64, Bindings<'p>)>, QueryError> {
    let edge_label = step.edge.labels.first();
    if covers_edge(&step.edge) && store.has_labeled_adjacency() {
        return expand_labeled_vertices(store, atoms, starts, step);
    }
    let check_edge = step.edge.variable.is_some()
        || step.edge.labels.len() > 1
        || !step.edge.properties.is_empty()
        || step.edge.predicate.is_some();
    let node_label = step.node.labels.first();
    let edge_field = predicate_projection(&step.edge);
    let allowed = endpoint_set(store, atoms, &step.node)?;
    let node_field = if allowed.is_some() {
        None
    } else {
        predicate_projection(&step.node)
    };
    let edge_proof = ElementProof {
        label: edge_label.map(|_| 0),
        property: None,
        predicate: false,
    };
    let bounds = if starts.len() >= 16 {
        let Some(bounds) = store.adjacency_bounds(node_label)? else {
            return Ok(Vec::new());
        };
        bounds
    } else {
        AdjacencyBounds::default()
    };
    let batch_size = adjacency_batch_size(store);
    let mut out = Vec::new();
    for roots in starts.chunks(ADJACENCY_WINDOW_SIZE.min(4 * batch_size)) {
        let anchors: Vec<_> = roots.iter().map(|(id, _)| *id).collect();
        let batches = store.adjacent_window(&anchors, step.direction, false, batch_size, bounds)?;
        for (roots, batch) in roots.chunks(batch_size).zip(batches) {
            if let Some(batch) = &batch {
                store.account_adjacency_batch(batch)?;
            }
            let mut candidates = Vec::new();
            let mut scratch = super::super::mem_budget::ScopedCharge::for_budget(
                super::super::mem_budget::current_budget(),
            );
            for (id, row) in roots {
                let single;
                let neighbors = if let Some(batch) = &batch {
                    batch.neighbors(*id)
                } else {
                    single = store.adjacent_bounded(*id, step.direction, bounds)?;
                    single.as_slice()
                };
                scratch.add(std::mem::size_of::<(&Bindings<'_>, Neighbor)>() * neighbors.len())?;
                candidates.extend(neighbors.iter().map(|neighbor| (row, *neighbor)));
            }
            for window in candidates.chunks(1024) {
                let edges = edge_label
                    .map(|label| {
                        store.label_members(
                            false,
                            label,
                            window.iter().map(|(_, edge)| edge.edge.id).collect(),
                        )
                    })
                    .transpose()?;
                let has_edge_label = |edge: &Neighbor| {
                    edges
                        .as_ref()
                        .is_none_or(|members| members.contains(&edge.edge.id))
                };
                if let Some(field) = edge_field.filter(|_| window.len() >= 16) {
                    let rows = window
                        .iter()
                        .filter(|(_, edge)| has_edge_label(edge))
                        .map(|(_, edge)| edge.edge.row)
                        .collect();
                    store.preload_projection(rows, field)?;
                }
                let mut endpoints = Vec::new();
                for &(row, edge) in window {
                    if !has_edge_label(&edge) {
                        continue;
                    }
                    let row = if check_edge {
                        let Some(row) = match_element_with_proof(
                            store, atoms, row, &step.edge, edge.edge, edge_proof,
                        )?
                        else {
                            continue;
                        };
                        row
                    } else {
                        Cow::Borrowed(row)
                    };
                    endpoints.push((edge.node, row));
                }
                match_fixed_targets(
                    store,
                    atoms,
                    &step.node,
                    node_field,
                    allowed.as_ref(),
                    endpoints,
                    &mut out,
                )?;
            }
        }
    }
    if edge_field.is_some() || node_field.is_some() {
        store.clear_projection();
    }
    Ok(out)
}

fn expand_labeled_vertices<'p>(
    store: &mut GraphStore<'_>,
    atoms: &[Expr],
    starts: &[(u64, Bindings<'p>)],
    step: &'p Step,
) -> Result<Vec<(u64, Bindings<'p>)>, QueryError> {
    let allowed = endpoint_set(store, atoms, &step.node)?;
    let node_field = if allowed.is_some() {
        None
    } else {
        predicate_projection(&step.node)
    };
    let bounds = if starts.len() >= 16 {
        let Some(bounds) = store.adjacency_bounds(step.node.labels.first())? else {
            return Ok(Vec::new());
        };
        bounds
    } else {
        AdjacencyBounds::default()
    };
    let mut out = Vec::new();
    let (label, additional_labels) = step.edge.labels.split_first().expect("covering edge label");
    let range = match &step.edge.predicate {
        Some(Expression::Binary(
            left,
            op @ (Operator::Gt | Operator::Ge | Operator::Lt | Operator::Le),
            right,
        )) if matches!(right.as_ref(), Expression::Atom(_)) => match left.as_ref() {
            Expression::Property(name, field) if Some(name) == step.edge.variable.as_ref() => {
                eval(store, atoms, &Bindings::new(), right)
                    .ok()
                    .filter(|v| v.is_number())
                    .map(|cutoff| (field, *op, cutoff))
            }
            _ => None,
        },
        _ => None,
    };
    let batch_size = adjacency_batch_size(store);
    for roots in starts.chunks(batch_size) {
        let anchors = roots.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        let narrowed = if let Some((field, op, cutoff)) = &range {
            store.range_neighbors(&anchors, step.direction, label, field, *op, cutoff, bounds)?
        } else {
            None
        };
        let range_proven = narrowed.is_some();
        let neighbors = match narrowed {
            Some(neighbors) => neighbors,
            None => store.labeled_adjacency(&anchors, step.direction, label, bounds)?,
        };
        let mut scratch = super::super::mem_budget::ScopedCharge::for_budget(
            super::super::mem_budget::current_budget(),
        );
        let mut candidates = Vec::new();
        for (id, row) in roots {
            if let Some(neighbors) = neighbors.get(id) {
                scratch.add(
                    neighbors.len() * std::mem::size_of::<(LabeledNeighbor, &Bindings<'_>)>(),
                )?;
                candidates.extend(neighbors.iter().map(|edge| (*edge, row)));
            }
        }
        for window in candidates.chunks_mut(1024) {
            let mut end = window.len();
            for label in additional_labels {
                let members = store.label_members(
                    false,
                    label,
                    window[..end].iter().map(|(edge, _)| edge.edge).collect(),
                )?;
                let mut keep = 0;
                for i in 0..end {
                    if members.contains(&window[i].0.edge) {
                        window[keep] = window[i];
                        keep += 1;
                    }
                }
                end = keep;
            }
            let edges = &window[..end];
            let needs_edge = step.edge.variable.is_some()
                || !step.edge.properties.is_empty()
                || step.edge.predicate.is_some();
            let endpoints = if range_proven
                && additional_labels.is_empty()
                && step.edge.properties.is_empty()
            {
                let mut endpoints = Vec::with_capacity(edges.len());
                for &(edge, row) in edges {
                    let entry = ElementRef {
                        id: edge.edge,
                        role: edge.role,
                        row: edge.row,
                    };
                    if let Some(bound) = match_element_with_proof(
                        store,
                        atoms,
                        row,
                        &step.edge,
                        entry,
                        ElementProof {
                            label: Some(0),
                            property: None,
                            predicate: true,
                        },
                    )? {
                        endpoints.push((edge.node, bound));
                    }
                }
                endpoints
            } else if needs_edge {
                let ids = edges.iter().map(|(edge, _)| edge.edge).collect::<Vec<_>>();
                let mut roots = store.projected_members(
                    false,
                    label,
                    &ids,
                    predicate_projection(&step.edge).flatten(),
                )?;
                let missing: Vec<_> = edges
                    .iter()
                    .map(|(edge, _)| *edge)
                    .filter(|e| !roots.contains_key(&e.edge))
                    .collect();
                if !missing.is_empty() {
                    roots.extend(store.labeled_edge_roots(missing.into_iter()));
                }
                if let Some(field) = predicate_projection(&step.edge).filter(|_| roots.len() >= 16)
                {
                    store
                        .preload_projection(roots.values().map(|edge| edge.row).collect(), field)?;
                }
                let mut endpoints = Vec::with_capacity(end);
                for &(edge, row) in edges {
                    let entry = roots[&edge.edge];
                    if let Some(bound) = match_element_with_proof(
                        store,
                        atoms,
                        row,
                        &step.edge,
                        entry,
                        ElementProof {
                            label: Some(0),
                            property: None,
                            predicate: false,
                        },
                    )? {
                        endpoints.push((edge.node, bound));
                    }
                }
                endpoints
            } else {
                edges
                    .iter()
                    .map(|(edge, row)| (edge.node, Cow::Borrowed(*row)))
                    .collect()
            };
            match_fixed_targets(
                store,
                atoms,
                &step.node,
                node_field,
                allowed.as_ref(),
                endpoints,
                &mut out,
            )?;
        }
    }
    store.clear_projection();
    Ok(out)
}

/// A constant IN list on element identity or a typed unique key is a
/// semijoin. Resolve its build side once and reject endpoints before heap IO.
fn endpoint_set(
    store: &mut GraphStore<'_>,
    atoms: &[Expr],
    node: &Element,
) -> Result<Option<crate::util::fast_hash::AhHashSet<u64>>, QueryError> {
    let Some(Expression::In(needle, list)) = &node.predicate else {
        return Ok(None);
    };
    if !node.properties.is_empty() || !list.iter().all(|e| matches!(e, Expression::Atom(_))) {
        return Ok(None);
    }
    let key = match needle.as_ref() {
        Expression::ElementId(name) if Some(name) == node.variable.as_ref() => None,
        Expression::Property(name, key) if Some(name) == node.variable.as_ref() => {
            let [label] = node.labels.as_slice() else {
                return Ok(None);
            };
            let Some(kind) = store.indexed_kind(label, key, true)? else {
                return Ok(None);
            };
            Some((key, kind))
        }
        _ => return Ok(None),
    };
    store.charge(list.len().saturating_mul(32))?;
    let mut ids = crate::util::fast_hash::ah_hash_set();
    for item in list {
        let Ok(value) = eval(store, atoms, &Bindings::new(), item) else {
            // Keep row-dependent evaluation and short-circuit error behavior.
            return Ok(None);
        };
        if value.is_null() {
            continue;
        }
        if let Some((key, kind)) = key {
            if !(kind == crate::graph::IndexType::Int64 && value.as_i64().is_some()
                || kind == crate::graph::IndexType::String && value.is_string())
            {
                return Ok(None);
            }
            let (nodes, _, exact) = store.node_candidates(&node.labels, Some((key, &value)))?;
            if !exact {
                return Ok(None);
            }
            ids.extend(nodes.into_iter().map(|n| n.id));
        } else if let Some(text) = value.as_str() {
            if let Ok(id) = text.parse::<u64>() {
                if id.to_string() == text {
                    ids.insert(id);
                }
            }
        }
    }
    Ok(Some(ids))
}

fn match_fixed_targets<'p>(
    store: &mut GraphStore<'_>,
    atoms: &[Expr],
    node: &'p Element,
    field: Option<Option<&str>>,
    allowed: Option<&crate::util::fast_hash::AhHashSet<u64>>,
    mut endpoints: Vec<(u64, Cow<'_, Bindings<'p>>)>,
    out: &mut Vec<(u64, Bindings<'p>)>,
) -> Result<(), QueryError> {
    if let Some(ids) = allowed {
        endpoints.retain(|(id, _)| ids.contains(id));
    }
    let initial_len = out.len();
    let label = node.labels.first();
    if let Some(label) = label {
        let ids: Vec<_> = endpoints.iter().map(|(id, _)| *id).collect();
        let projected = store.projected_members(true, label, &ids, field.flatten())?;
        let unknown = ids
            .into_iter()
            .filter(|id| !projected.contains_key(id))
            .collect();
        let members = store.label_members(true, label, unknown)?;
        endpoints.retain(|(id, _)| projected.contains_key(id) || members.contains(id));
    }
    let check_node = node.variable.is_some()
        || node.labels.len() > 1
        || !node.properties.is_empty()
        || node.predicate.is_some();
    if check_node && endpoints.len() >= 16 {
        store.preload_reached_nodes(endpoints.iter().map(|(id, _)| *id))?;
    }
    if let Some(field) = field.filter(|_| endpoints.len() >= 16) {
        let mut row_ids = Vec::with_capacity(endpoints.len());
        for &(id, _) in &endpoints {
            if let Some(node) = store.lookup_reached_node(id)? {
                row_ids.push(node.row);
            }
        }
        store.preload_projection(row_ids, field)?;
    }
    let proof = ElementProof {
        label: label.map(|_| 0),
        property: None,
        predicate: allowed.is_some(),
    };
    for (id, row) in endpoints {
        let row = if check_node {
            let Some(entry) = store.lookup_reached_node(id)? else {
                continue;
            };
            let Some(matched) = match_element_with_proof(store, atoms, &row, node, entry, proof)?
            else {
                continue;
            };
            match matched {
                Cow::Borrowed(_) => row.into_owned(),
                Cow::Owned(row) => row,
            }
        } else {
            row.into_owned()
        };
        reserve_binding(store, &row)?;
        out.push((id, row));
    }
    store.record_survivors(out.len() - initial_len);
    Ok(())
}

fn optional_bind<'p>(row: &mut Bindings<'p>, variable: Option<&'p String>) {
    if let Some(name) = variable.filter(|name| !row.contains_key(name)) {
        row.insert(name, Bound::Null);
    }
}

#[derive(Clone)]
struct Walk<'p> {
    row: Bindings<'p>,
    node: u64,
    depth: usize,
    prefix: usize,
    cost: Option<Json>,
}

// A trailing filter runs after expansion. Moving it in front of fallible
// steps could suppress invalid weights, casts or predicate errors.
fn start_filter<'a>(
    pattern: &Pattern,
    predicate: Option<&'a Expression>,
) -> Option<&'a Expression> {
    if matches!(
        pattern.mode,
        PathMode::Ranked {
            weight: Some(_),
            ..
        }
    ) || pattern
        .steps
        .iter()
        .flat_map(|step| [&step.edge, &step.node])
        .any(|e| e.predicate.is_some() || !e.properties.is_empty())
    {
        None
    } else {
        predicate
    }
}

fn match_pattern<'p>(
    store: &mut GraphStore<'_>,
    atoms: &[Expr],
    row: Bindings<'p>,
    pattern: &'p Pattern,
    predicate: Option<&Expression>,
) -> Result<Vec<Bindings<'p>>, QueryError> {
    let (starts, proof) = start_nodes(
        store,
        atoms,
        &row,
        &pattern.start,
        start_filter(pattern, predicate),
    )?;
    let mut out = Vec::new();
    if pattern.steps.is_empty() && pattern.path.is_none() {
        // A plain node does not need a path arena, frontier or endpoint map.
        store.algorithm("node_match");
        for start in starts {
            let Some(matched) =
                match_element_with_proof(store, atoms, &row, &pattern.start, start, proof)?
            else {
                continue;
            };
            if passes(store, atoms, &matched, predicate)? {
                reserve_binding(store, &matched)?;
                out.push(matched.into_owned());
            }
        }
        return Ok(out);
    }
    for start in starts {
        let Some(row) = match_element_with_proof(store, atoms, &row, &pattern.start, start, proof)?
        else {
            continue;
        };
        if pattern.mode == PathMode::Walk
            && !pattern.shortest
            && pattern.path.is_none()
            && !pattern.steps.is_empty()
            && pattern
                .steps
                .iter()
                .all(|step| step.edge.variable.is_none())
        {
            let mut endpoints = vec![(start.id, row.into_owned())];
            for step in &pattern.steps {
                endpoints = expand_vertices(store, atoms, endpoints, step)?;
                if endpoints.is_empty() {
                    break;
                }
            }
            for (_, row) in endpoints {
                if passes(store, atoms, &row, predicate)? {
                    out.push(row);
                }
            }
            continue;
        }
        let (mode, count, weight) = match &pattern.mode {
            PathMode::Ranked {
                constraint,
                count,
                weight,
            } if pattern.steps.len() == 1 => {
                store.algorithm("ranked_search");
                ranked::search(
                    store,
                    atoms,
                    &row,
                    start,
                    pattern,
                    predicate,
                    constraint,
                    *count,
                    weight.as_deref(),
                    &mut out,
                )?;
                continue;
            }
            PathMode::Ranked {
                constraint,
                count,
                weight,
            } => (constraint.as_ref(), *count, weight.as_deref()),
            mode => (mode, 1, None),
        };
        let prebound_path = pattern
            .path
            .as_deref()
            .is_some_and(|name| row.contains_key(name));
        let shortcut = if prebound_path {
            None
        } else {
            shortest::bound_path(store, pattern, &row, start)?
        };
        if let Some(path) = shortcut {
            store.algorithm("bidirectional");
            if let Some(path) = path {
                let mut row = row.into_owned();
                if pattern
                    .path
                    .as_ref()
                    .is_none_or(|name| bind(&mut row, name, Bound::Path(path)))
                    && passes(store, atoms, &row, predicate)?
                {
                    reserve_binding(store, &row)?;
                    out.push(row);
                }
            }
            continue;
        }
        if pattern.shortest {
            store.algorithm(if pattern.steps.len() > 1 {
                "ranked_segments"
            } else {
                "shortest_walk"
            });
        }
        let mut arena = prefix::Arena::new(pattern, start.id)?;
        let mut frontier = vec![Walk {
            row: row.into_owned(),
            node: start.id,
            depth: 0,
            prefix: 0,
            cost: weight.map(|_| Json::from(0)),
        }];
        for step in &pattern.steps {
            // A group predicate or path equality can distinguish parallel
            // edges that reach the same node at the same depth.
            let simple_shortest = pattern.shortest
                && !prebound_path
                && step.edge.variable.is_none()
                && pattern.steps.len() == 1
                && pattern.mode == PathMode::Walk
                && step.quantified;
            frontier = expand(
                store,
                atoms,
                frontier,
                step,
                mode,
                weight,
                simple_shortest,
                &mut arena,
            )?;
            if frontier.is_empty() {
                break;
            }
        }
        if pattern.shortest {
            // Stable ordering makes the traversal order the last tie breaker.
            frontier.sort_by(|a, b| match (&a.cost, &b.cost) {
                (Some(x), Some(y)) => values::compare(x, y)
                    .expect("finite costs")
                    .then(a.depth.cmp(&b.depth)),
                _ => a.depth.cmp(&b.depth),
            });
        }
        let mut selected = crate::util::fast_hash::ah_hash_map();
        for mut walk in frontier {
            if pattern.shortest && selected.get(&walk.node).copied().unwrap_or(0u8) >= count {
                continue;
            }
            if let Some(name) = &pattern.path {
                let path = Bound::Path(prefix::materialize(
                    &arena.links,
                    walk.prefix,
                    walk.depth,
                    walk.cost.map(Box::new),
                ));
                if !bind(&mut walk.row, name, path) {
                    continue;
                }
            }
            // Trailing WHERE filters the selected path. It cannot nominate
            // another, longer path to the same destination.
            if pattern.shortest {
                *selected.entry(walk.node).or_insert(0u8) += 1;
            }
            if passes(store, atoms, &walk.row, predicate)? {
                reserve_binding(store, &walk.row)?;
                out.push(walk.row);
            }
        }
    }
    Ok(out)
}

#[derive(Clone, Copy, Default)]
struct ElementProof {
    label: Option<usize>,
    property: Option<usize>,
    predicate: bool,
}

fn in_candidates(
    store: &mut GraphStore<'_>,
    atoms: &[Expr],
    row: &Bindings<'_>,
    element: &Element,
    expr: &Expression,
    list: &[Expression],
) -> Result<Option<Vec<ElementRef>>, QueryError> {
    use crate::graph::IndexType;
    if let Expression::ElementId(name) = expr {
        if element.variable.as_ref() != Some(name)
            || list.len() > relational::MAX_IN_KEYS
            || !list.iter().all(|e| matches!(e, Expression::Atom(_)))
        {
            return Ok(None);
        }
        let mut scratch = super::super::mem_budget::ScopedCharge::new(0);
        scratch.add(list.len() * 48)?;
        let mut ids = Vec::new();
        for term in list {
            let Ok(value) = eval(store, atoms, row, term) else {
                return Ok(None);
            };
            if let Some(id) = value.as_str().and_then(|s| s.parse::<u64>().ok()) {
                ids.push(id);
            }
        }
        ids.sort_unstable();
        ids.dedup();
        let mut nodes = Vec::new();
        for id in ids {
            if let Some(t) = &mut store.trace {
                t.id_probes += 1;
            }
            if let Some(node) = store.lookup(id)? {
                nodes.push(node);
            }
        }
        return Ok(Some(nodes));
    }
    let Expression::Property(name, key) = expr else {
        return Ok(None);
    };
    let [label] = element.labels.as_slice() else {
        return Ok(None);
    };
    if element.variable.as_ref() != Some(name)
        || list.len() > relational::MAX_IN_KEYS
        || !list.iter().all(|e| matches!(e, Expression::Atom(_)))
    {
        return Ok(None);
    }
    let Some(kind) = store.indexed_kind(label, key, true)? else {
        return Ok(None);
    };
    let mut scratch = super::super::mem_budget::ScopedCharge::new(0);
    scratch.add(list.len() * 96)?;
    let mut keys = crate::util::fast_hash::ah_hash_set();
    for term in list {
        let Ok(value) = eval(store, atoms, row, term) else {
            return Ok(None);
        };
        if value.is_null() {
            continue;
        }
        match kind {
            IndexType::Int64 if value.as_i64().is_some() => (),
            IndexType::String
                if value
                    .as_str()
                    .is_some_and(|s| s.len() <= super::storage::MAX_KEY_BYTES) =>
            {
                ()
            }
            _ => return Ok(None),
        }
        scratch.add(json_size(&value))?;
        keys.insert(value);
    }
    let mut nodes = Vec::new();
    for value in keys {
        let (hits, _, exact) = store.node_candidates(&element.labels, Some((key, &value)))?;
        if !exact {
            return Ok(None);
        }
        nodes.extend(hits);
    }
    nodes.sort_unstable_by_key(|n| n.id);
    Ok(Some(nodes))
}

fn start_nodes<'p>(
    store: &mut GraphStore<'_>,
    atoms: &[Expr],
    row: &Bindings<'_>,
    element: &'p Element,
    predicate: Option<&'p Expression>,
) -> Result<(Vec<ElementRef>, ElementProof), QueryError> {
    let unconstrained = ElementProof::default();
    if let Some(bound) = element.variable.as_ref().and_then(|name| row.get(name)) {
        return match bound {
            Bound::Element(entry) if entry.node() => Ok((vec![*entry], unconstrained)),
            Bound::Null => Ok((Vec::new(), unconstrained)),
            _ => Err(invalid("Node pattern variable must bind a node")),
        };
    }
    // A literal IN set is a semijoin. Never turn repeated keys into
    // duplicate bindings or use it to bypass other predicate errors.
    if element.properties.is_empty() && !(element.predicate.is_some() && predicate.is_some()) {
        if let Some(Expression::In(expr, list)) = element.predicate.as_ref().or(predicate) {
            if let Some(nodes) = in_candidates(store, atoms, row, element, expr, list)? {
                store.algorithm("multi_seek");
                return Ok((nodes, unconstrained));
            }
        }
    }
    let mut best = None;
    let mut best_rank = 0;
    let mut composite = Map::new();
    let mut consider = |key: Option<&'p str>,
                        expr: &Expression,
                        slot: Option<usize>|
     -> Result<bool, QueryError> {
        // Never pre-evaluate a cast, a graph read or an expression with
        // observable errors. The ordinary evaluator owns short-circuiting.
        if !matches!(expr, Expression::Atom(_))
            && !matches!(expr, Expression::Variable(name) if matches!(row.get(name), Some(Bound::Scalar(_)|Bound::Null)))
            && !matches!(expr, Expression::Property(name,_) if matches!(row.get(name),Some(Bound::Scalar(Json::Object(_))|Bound::Null)))
        {
            return Ok(false);
        }
        let Ok(mut value) = eval(store, atoms, row, expr) else {
            return Ok(false);
        };
        if value.is_f64() {
            value = values::distinct_value(&value);
        }
        let rank = if let Some(key) = key {
            let rank = store.seek_rank(&element.labels, key, &value)?;
            if rank < 2 && best_rank < 2 && store.has_composite(&element.labels, key) {
                composite.insert(key.to_owned(), value.clone());
            }
            rank
        } else {
            3
        };
        if rank > best_rank {
            best_rank = rank;
            best = Some((key, value, slot));
        }
        Ok(true)
    };
    let mut safe = true;
    for (slot, (key, expr)) in element.properties.iter().enumerate() {
        if !consider(Some(key), expr, Some(slot))? {
            safe = false;
            break;
        }
    }
    if let Some(name) = element.variable.as_deref() {
        for expr in [element.predicate.as_ref(), predicate]
            .into_iter()
            .flatten()
        {
            if !safe {
                break;
            }
            safe = visit_equalities(expr, name, &mut consider)?;
        }
    }
    // For a missing property, UNKNOWN AND rhs still evaluates rhs.
    // Only property-map checks reject missing keys unconditionally.
    // A partial WHERE probe would hide any errors in the remaining terms.
    if !safe {
        if !best.as_ref().is_some_and(|(_, _, slot)| slot.is_some()) {
            best = None;
        }
        composite.clear();
    }
    if best_rank < 2 && composite.len() >= 2 {
        if let Some(nodes) = store.composite_candidates(&element.labels, &composite)? {
            return Ok((nodes, unconstrained));
        }
    }
    if let Some((key, value, slot)) = best {
        if let Some(key) = key {
            let (nodes, label, exact) =
                store.node_candidates(&element.labels, Some((key, &value)))?;
            return Ok((
                nodes,
                ElementProof {
                    label,
                    property: slot.filter(|_| exact),
                    predicate: false,
                },
            ));
        }
        if let Some(t) = &mut store.trace {
            t.id_probes += 1;
        }
        return if let Some(id) = value.as_str().and_then(|value| value.parse().ok()) {
            Ok((store.lookup(id)?.into_iter().collect(), unconstrained))
        } else {
            Ok((Vec::new(), unconstrained))
        };
    }
    let (nodes, label, _) = store.node_candidates(&element.labels, None)?;
    Ok((
        nodes,
        ElementProof {
            label,
            ..unconstrained
        },
    ))
}

// Stop at the first conjunct that may throw. Filtering on later terms could
// otherwise turn a required evaluation error into an empty result.
fn visit_equalities<'a>(
    expr: &'a Expression,
    variable: &str,
    consider: &mut impl FnMut(
        Option<&'a str>,
        &'a Expression,
        Option<usize>,
    ) -> Result<bool, QueryError>,
) -> Result<bool, QueryError> {
    match expr {
        Expression::Binary(a, Operator::And, b) => Ok(
            visit_equalities(a, variable, consider)? && visit_equalities(b, variable, consider)?
        ),
        Expression::Binary(a, Operator::Eq, b) => {
            for (lhs, rhs) in [(a, b), (b, a)] {
                match lhs.as_ref() {
                    Expression::Property(name, key) if name == variable => {
                        return consider(Some(key), rhs, None)
                    }
                    Expression::ElementId(name) if name == variable => {
                        return consider(None, rhs, None)
                    }
                    _ => (),
                }
            }
            Ok(false)
        }
        _ => Ok(false),
    }
}

fn expand_vertices<'p>(
    store: &mut GraphStore<'_>,
    atoms: &[Expr],
    starts: Vec<(u64, Bindings<'p>)>,
    step: &'p Step,
) -> Result<Vec<(u64, Bindings<'p>)>, QueryError> {
    let mut output = Vec::new();
    let match_edges = !step.edge.labels.is_empty()
        || !step.edge.properties.is_empty()
        || step.edge.predicate.is_some();
    let match_nodes = step.node.variable.is_some()
        || !step.node.labels.is_empty()
        || !step.node.properties.is_empty()
        || step.node.predicate.is_some();
    for (start, row) in starts {
        let mut frontier = vec![start];
        for depth in 0..=step.upper {
            if depth >= step.lower {
                if match_nodes && frontier.len() >= 16 {
                    store.preload_reached_nodes(frontier.iter().copied())?;
                }
                for &id in &frontier {
                    let matched = if match_nodes {
                        match store.lookup_reached_node(id)? {
                            Some(node) => match_element(store, atoms, &row, &step.node, node)?,
                            None => None,
                        }
                    } else {
                        Some(Cow::Borrowed(&row))
                    };
                    if let Some(matched) = matched {
                        reserve_binding(store, &matched)?;
                        output.push((id, matched.into_owned()));
                    }
                }
            }
            if depth == step.upper {
                break;
            }
            let before = store.examined();
            let mut next = Vec::new();
            let batch_size = adjacency_batch_size(store);
            for window in frontier.chunks(ADJACENCY_WINDOW_SIZE.min(4 * batch_size)) {
                if let [label] = step.edge.labels.as_slice() {
                    if store.has_labeled_adjacency()
                        && step.edge.properties.is_empty()
                        && step.edge.predicate.is_none()
                    {
                        for anchors in window.chunks(batch_size) {
                            let batch = store.labeled_adjacency(
                                anchors,
                                step.direction,
                                label,
                                AdjacencyBounds::default(),
                            )?;
                            for id in anchors {
                                if let Some(edges) = batch.get(id) {
                                    next.extend(edges.iter().map(|e| e.node));
                                }
                            }
                        }
                        continue;
                    }
                }
                let prefetched = store.adjacent_window(
                    window,
                    step.direction,
                    !match_edges,
                    batch_size,
                    AdjacencyBounds::default(),
                )?;
                for (anchors, batch) in window.chunks(batch_size).zip(prefetched) {
                    if let Some(batch) = &batch {
                        store.account_adjacency_batch(batch)?;
                    }
                    for &id in anchors {
                        let single;
                        let neighbors = if let Some(batch) = &batch {
                            if !match_edges {
                                batch.append_vertices(id, &mut next);
                                continue;
                            }
                            batch.neighbors(id)
                        } else {
                            single = store.adjacent(id, step.direction)?;
                            single.as_slice()
                        };
                        for neighbor in neighbors {
                            if !match_edges
                                || match_element(store, atoms, &row, &step.edge, neighbor.edge)?
                                    .is_some()
                            {
                                next.push(neighbor.node);
                            }
                        }
                    }
                }
            }
            store.hop(step, depth + 1, frontier.len(), next.len(), before);
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
    }
    Ok(output)
}

// Named, quantified and ranked paths need physical edge identity even
// when the label is proven by a directional index.
fn step_neighbors(
    store: &mut GraphStore<'_>,
    id: u64,
    step: &Step,
) -> Result<Vec<Neighbor>, QueryError> {
    if let [label] = step.edge.labels.as_slice() {
        if store.has_labeled_adjacency() {
            let mut batch = store.labeled_adjacency(
                &[id],
                step.direction,
                label,
                AdjacencyBounds::default(),
            )?;
            return Ok(batch
                .remove(&id)
                .unwrap_or_default()
                .into_iter()
                .map(|e| Neighbor {
                    node: e.node,
                    edge: ElementRef {
                        id: e.edge,
                        role: e.role,
                        row: e.row,
                    },
                })
                .collect());
        }
    }
    store.adjacent(id, step.direction)
}

fn expand<'p>(
    store: &mut GraphStore<'_>,
    atoms: &[Expr],
    walks: Vec<Walk<'p>>,
    step: &'p Step,
    mode: &PathMode,
    weight: Option<&str>,
    simple_shortest: bool,
    arena: &mut prefix::Arena,
) -> Result<Vec<Walk<'p>>, QueryError> {
    let mut output = Vec::new();
    for walk in walks {
        let mut visited = HashSet::new();
        if simple_shortest {
            visited.insert((walk.node, 0));
        }
        let target = step
            .node
            .variable
            .as_ref()
            .and_then(|name| match walk.row.get(name) {
                Some(Bound::Element(entry)) => Some(entry.id),
                _ => None,
            });
        let mut frontier = vec![walk];
        let bind_endpoint = step.node.variable.is_some()
            || !step.node.labels.is_empty()
            || !step.node.properties.is_empty()
            || step.node.predicate.is_some();
        for depth in 0..=step.upper {
            let mut next = Vec::new();
            let (before, input) = (store.examined(), frontier.len());
            if bind_endpoint && depth >= step.lower && frontier.len() >= 16 {
                store.preload_reached_nodes(frontier.iter().map(|walk| walk.node))?;
            }
            for walk in frontier {
                if depth >= step.lower {
                    // The group belongs to this depth only, not the walk
                    // that will be expanded at the next depth.
                    let mut endpoint = Cow::Borrowed(&walk.row);
                    let compatible = !step.quantified
                        || step.edge.variable.as_ref().is_none_or(|name| {
                            bind(
                                endpoint.to_mut(),
                                name,
                                Bound::Group(arena.group(walk.prefix, depth)),
                            )
                        });
                    if compatible {
                        let matched = if bind_endpoint {
                            match store.lookup(walk.node)? {
                                Some(node) => {
                                    match_element(store, atoms, &endpoint, &step.node, node)?
                                }
                                None => None,
                            }
                        } else {
                            Some(Cow::Borrowed(endpoint.as_ref()))
                        };
                        if let Some(row) = matched {
                            reserve_binding(store, &row)?;
                            let finished = simple_shortest && target == Some(walk.node);
                            output.push(Walk {
                                row: row.into_owned(),
                                node: walk.node,
                                prefix: walk.prefix,
                                depth: walk.depth,
                                cost: walk.cost.clone(),
                            });
                            if finished {
                                return Ok(output);
                            }
                        }
                    }
                }
                if depth == step.upper {
                    continue;
                }
                for neighbor in step_neighbors(store, walk.node, step)? {
                    if prefix::repeats(&arena.links, walk.prefix, mode, &neighbor) {
                        continue;
                    }
                    let Some(edge_row) =
                        match_element(store, atoms, &walk.row, &step.edge, neighbor.edge)?
                    else {
                        continue;
                    };
                    if simple_shortest
                        && !visited.insert((neighbor.node, (depth + 1).min(step.lower)))
                    {
                        continue;
                    }
                    // Edges are visible in this view and both endpoints are
                    // protected by the same graph transaction. Fetch a node
                    // only when the ending pattern actually consumes it.
                    let node = neighbor.node;
                    reserve_binding(store, &walk.row)?;
                    let row = if step.quantified {
                        walk.row.clone()
                    } else {
                        edge_row.into_owned()
                    };
                    next.push(Walk {
                        row,
                        node,
                        prefix: arena.push(walk.prefix, node, Some(neighbor.edge))?,
                        depth: walk.depth + 1,
                        cost: match (weight, &walk.cost) {
                            (Some(field), Some(cost)) => Some(ranked::advance(
                                cost,
                                store.property(neighbor.edge, field)?,
                            )?),
                            _ => None,
                        },
                    });
                }
            }
            if depth < step.upper {
                store.hop(step, depth + 1, input, next.len(), before);
            }
            frontier = next;
            if frontier.is_empty() {
                break;
            }
        }
    }
    Ok(output)
}

fn match_element<'a, 'p>(
    store: &GraphStore<'_>,
    atoms: &[Expr],
    row: &'a Bindings<'p>,
    pattern: &'p Element,
    entry: ElementRef,
) -> Result<Option<Cow<'a, Bindings<'p>>>, QueryError> {
    match_element_with_proof(store, atoms, row, pattern, entry, ElementProof::default())
}

fn match_element_with_proof<'a, 'p>(
    store: &GraphStore<'_>,
    atoms: &[Expr],
    row: &'a Bindings<'p>,
    pattern: &'p Element,
    entry: ElementRef,
    proof: ElementProof,
) -> Result<Option<Cow<'a, Bindings<'p>>>, QueryError> {
    let mut row = Cow::Borrowed(row);
    if let Some(name) = &pattern.variable {
        match row.get(name) {
            Some(Bound::Element(existing)) if existing == &entry => (),
            Some(_) => return Ok(None),
            None => {
                row.to_mut().insert(name, Bound::Element(entry));
            }
        }
    }
    for (slot, label) in pattern.labels.iter().enumerate() {
        if proof.label != Some(slot) && !store.has_label(entry, label)? {
            return Ok(None);
        }
    }
    if pattern.properties.len() > usize::from(proof.property.is_some()) {
        let props = store.properties(entry)?;
        for (slot, (key, expression)) in pattern.properties.iter().enumerate() {
            if proof.property == Some(slot) {
                continue;
            }
            let value = eval(store, atoms, &row, expression)?;
            if value.is_null()
                || !props.get(key).is_some_and(|property| {
                    values::compare(property, &value) == Some(Ordering::Equal)
                })
            {
                return Ok(None);
            }
        }
    }
    Ok((proof.predicate || passes(store, atoms, &row, pattern.predicate.as_ref())?).then_some(row))
}

fn passes(
    store: &GraphStore<'_>,
    atoms: &[Expr],
    row: &Bindings<'_>,
    predicate: Option<&Expression>,
) -> Result<bool, QueryError> {
    predicate.map_or(Ok(true), |expression| {
        Ok(values::truth(&eval(store, atoms, row, expression)?)? == Some(true))
    })
}

fn bind<'p>(row: &mut Bindings<'p>, name: &'p str, value: Bound) -> bool {
    if let Some(old) = row.get(name) {
        return old == &value;
    }
    row.insert(name, value);
    true
}

fn check_input(item: &Json) -> Result<(), QueryError> {
    crate::engine::cancel::check_cancelled()?;
    if let Json::Object(fields) = item {
        for value in fields.values() {
            check_scalar(Some(value))?;
        }
        Ok(())
    } else {
        check_scalar(Some(item))
    }
}

fn check_scalar(value: Option<&Json>) -> Result<(), QueryError> {
    if value.is_some_and(|value| value.is_array() || value.is_object()) {
        return Err(invalid("GQL properties must be scalar values"));
    }
    Ok(())
}

fn properties(
    store: &GraphStore<'_>,
    atoms: &[Expr],
    row: &Bindings<'_>,
    pattern: &Element,
) -> Result<Map<String, Json>, QueryError> {
    let mut props = Map::new();
    for (key, expression) in &pattern.properties {
        let value = eval(store, atoms, row, expression)?;
        check_scalar(Some(&value))?;
        if props.insert(key.clone(), value).is_some() {
            return Err(invalid("Duplicate GQL property"));
        }
    }
    Ok(props)
}

fn bind_inserted<'p>(
    row: &mut Bindings<'p>,
    pattern: &'p Element,
    entry: ElementRef,
) -> Result<(), QueryError> {
    if let Some(variable) = &pattern.variable {
        if !bind(row, variable, Bound::Element(entry)) {
            return Err(invalid("INSERT cannot replace a bound GQL variable"));
        }
    }
    Ok(())
}

fn insert_node<'p>(
    store: &mut GraphStore<'_>,
    atoms: &[Expr],
    row: &mut Bindings<'p>,
    pattern: &'p Element,
) -> Result<(ElementRef, bool), QueryError> {
    if let Some(value) = pattern.variable.as_ref().and_then(|name| row.get(name)) {
        return match value {
            Bound::Element(entry)
                if entry.node() && pattern.labels.is_empty() && pattern.properties.is_empty() =>
            {
                Ok((*entry, false))
            }
            _ => Err(invalid(
                "A bound INSERT endpoint requires a node variable without labels or properties",
            )),
        };
    }
    let props = properties(store, atoms, row, pattern)?;
    let node = store.insert_node(&pattern.labels, props)?;
    bind_inserted(row, pattern, node)?;
    Ok((node, true))
}
