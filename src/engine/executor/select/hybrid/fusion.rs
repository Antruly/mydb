//! Budgeted deterministic rank accumulation and final selection.
use super::*;

use crate::engine::executor::mem_budget::ScopedCharge;
use crate::engine::expr::InlineKeyBuf;
use std::mem::size_of;

#[derive(Default)]
struct Entry {
    identity: Vec<Value>,
    representation: InlineKeyBuf,
    score: f64,
    best: u64,
    seen: u8,
    // Empty unless this consumer observes the explanations.
    ordered: Vec<BranchMatch>,
}

#[derive(Default)]
struct BranchMatch {
    rank: u64,
    values: Vec<Value>,
}

fn value_bytes(values: &Vec<Value>) -> usize {
    (values.capacity() * size_of::<Value>())
        .saturating_add(values.iter().map(Value::heap_capacity).sum())
}

fn external_key_bytes(key: &InlineKeyBuf) -> usize {
    if key.spilled() {
        key.capacity()
    } else {
        0
    }
}

impl Entry {
    fn owned_bytes(&self) -> usize {
        value_bytes(&self.identity)
            + external_key_bytes(&self.representation)
            + self.ordered.capacity() * size_of::<BranchMatch>()
            + self
                .ordered
                .iter()
                .map(|item| value_bytes(&item.values))
                .sum::<usize>()
    }
}

fn allocation_error() -> QueryError {
    crate::error::catalog::ER_OUTOFMEMORY.error("RRF candidate allocation failed")
}

type State = crate::util::fast_hash::AhHashMap<InlineKeyBuf, Entry>;

/// This insert-only hashbrown table starts at four buckets and doubles
/// when full. Admit both generations until the resize has completed.
fn grow(
    state: &mut State,
    charge: &mut ScopedCharge,
    map_bytes: &mut usize,
    peak: &mut usize,
) -> Result<(), QueryError> {
    let buckets = state
        .capacity()
        .next_power_of_two()
        .saturating_mul(2)
        .max(4);
    let bytes = buckets
        .saturating_mul(size_of::<(InlineKeyBuf, Entry)>() + 1)
        .saturating_add(32);
    charge.add_non_spillable(bytes)?;
    *peak = (*peak).max(charge.charged());
    state.try_reserve(1).map_err(|_| allocation_error())?;
    charge.release_bytes(*map_bytes);
    *map_bytes = bytes;
    Ok(())
}

struct FusionStream {
    rows: std::vec::IntoIter<super::super::plan::PlanRow>,
    _charge: crate::engine::executor::mem_budget::ScopedCharge,
}
impl super::super::plan::PlanStream for FusionStream {
    fn next(&mut self) -> Result<Option<super::super::plan::PlanRow>, QueryError> {
        crate::engine::cancel::check_cancelled()?;
        Ok(self.rows.next())
    }
}

pub(in crate::engine::executor::select) fn open_plan(
    db: &Arc<Database>,
    txn: TxnView,
    plan: &PhysicalPlan,
) -> Result<Box<dyn super::super::plan::PlanStream>, QueryError> {
    use super::super::plan::{intern_col_meta, ColMeta, PlanField, PlanRow};
    use crate::util::fast_hash::ah_hash_map;
    let PhysicalPlan::RrfFusion {
        inputs,
        spec,
        collect_score_details,
        output_window,
        columns,
        ..
    } = plan
    else {
        unreachable!()
    };
    let (constant, weights) = bind_options(spec)?;
    // Every FULLTEXT branch reads corpus statistics at this same TxnView;
    // no live row-count estimate needs to be frozen ahead of branch startup.
    let width = columns.len() - 3 - usize::from(spec.score_details);
    let window = output_window
        .as_ref()
        .map(|window| {
            let limit = super::super::limit_value_or_zero(Some(&window.limit))?;
            let offset = super::super::limit_value_or_zero(window.offset.as_ref())?;
            Ok::<usize, QueryError>(if limit == 0 {
                0
            } else {
                offset.saturating_add(limit)
            })
        })
        .transpose()?;
    // Check every limit before opening even the first local spool.
    let mut work = super::super::analyze_stats::RrfWork {
        branches: inputs.len() as u8,
        zero_window: window == Some(0),
        ..Default::default()
    };
    for (i, branch) in spec.branches.iter().enumerate() {
        if super::sources::branch_limit(&branch.query)? == 0 {
            work.zero_limit |= 1 << i;
        }
        if weights[i] == 0.0 {
            work.disabled |= 1 << i;
        }
    }
    if work.zero_window {
        super::super::analyze_stats::add_rrf_work(plan, &work);
        return Ok(Box::new(FusionStream {
            rows: Vec::new().into_iter(),
            _charge: ScopedCharge::new(0),
        }));
    }
    let collations = columns[..width]
        .iter()
        .map(|column| column.source.collation_id)
        .collect::<Vec<_>>();
    let has_collations = collations.iter().any(Option::is_some);
    let binary_collations = vec![Some(crate::charset::BINARY_COLLATION_ID); width];
    let mut state: State = ah_hash_map();
    let recording = super::super::analyze_stats::is_recording();
    let mut charge = ScopedCharge::new(0);
    let mut map_bytes = 0;
    let mut peak = 0;
    for (branch_index, input) in inputs.iter().enumerate() {
        crate::engine::cancel::check_cancelled()?;
        let bit = 1u8 << branch_index;
        if (work.disabled | work.zero_limit) & bit != 0 {
            continue;
        }
        let branch_start = recording.then(std::time::Instant::now);
        with_branch_scope(db, txn, &spec.branches[branch_index].query, |select| {
            if let Some(start) = branch_start {
                work.source_ns[branch_index] = start.elapsed().as_nanos() as u64;
            }
            // Scalar branch streams need their own ANALYZE metrics even when
            // the surrounding query uses the batch execution mode.
            let _metrics_mode = recording.then(|| {
                crate::engine::executor::vec::config::enter_mode(
                    crate::engine::executor::vec::config::VecMode::Off,
                )
            });
            let mut stream = super::super::plan::execute_plan_stream(db, txn, input)?;
            let mut rank = 0u64;
            let projection =
                super::super::vec_bridge::final_projection(input).unwrap_or(&select.projection);
            if projection.len() != width {
                return Err(invalid("planned identity width changed"));
            }
            if projection
                .iter()
                .any(|item| !matches!(item, SelectItem::Expr { .. }))
            {
                return Err(invalid("explicit identity expressions are required"));
            }
            // Each input stream has a stable row schema. Compile once, retaining
            // the shared projection evaluator's aggregate and scalar fallbacks.
            let mut identity_program = None;
            let order_projection = collect_score_details.then(|| {
                select
                    .order_by
                    .iter()
                    .map(|order| SelectItem::Expr {
                        expr: order.expr.clone(),
                        alias: None,
                    })
                    .collect::<Vec<_>>()
            });
            let mut order_program = None;
            // The sort already published its diagnostics. Keep the optional
            // readback of expression values isolated from other workers.
            let replay_sink = order_projection
                .as_ref()
                .filter(|_| {
                    select.order_by.iter().any(|o| {
                        !matches!(o.expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
                    })
                })
                .map(|_| crate::engine::api::StatementWarningSink::default());
            while let Some(row) = stream.next()? {
                let start = recording.then(std::time::Instant::now);
                crate::engine::cancel::check_cancelled()?;
                work.input[branch_index] += 1;
                rank = rank
                    .checked_add(1)
                    .ok_or_else(|| invalid("rank overflow"))?;
                let program = identity_program.get_or_insert_with(|| {
                    super::super::eval::PlanProjectionProgram::compile_once(&row, projection)
                });
                let mut identity = program.project_row_values_with_capacity(&row, width)?;
                for (value, column) in identity.iter_mut().zip(&columns[..width]) {
                    *value = coerce_identity(std::mem::replace(value, Value::Null), column)?;
                    match value {
                        Value::Null => {
                            return Err(invalid(
                                "identity components must not be NULL; filter NULL explicitly",
                            ))
                        }
                        Value::Float(n) if !n.is_finite() => {
                            return Err(invalid("identity must be finite"))
                        }
                        Value::Double(n) if !n.is_finite() => {
                            return Err(invalid("identity must be finite"))
                        }
                        Value::Float(n) if *n == 0.0 => *n = 0.0,
                        Value::Double(n) if *n == 0.0 => *n = 0.0,
                        _ => {}
                    }
                }
                let key = crate::engine::executor::dispatch::set_row_key(&collations, &identity);
                let representation = if has_collations {
                    crate::engine::executor::dispatch::set_row_key(&binary_collations, &identity)
                } else {
                    key.clone()
                };
                let key_bytes = external_key_bytes(&key);
                if state.len() == state.capacity() && !state.contains_key(&key) {
                    grow(&mut state, &mut charge, &mut map_bytes, &mut peak)?;
                }
                let entry = match state.entry(key) {
                    hashbrown::hash_map::Entry::Vacant(vacant) => {
                        let slots = if *collect_score_details {
                            inputs.len()
                        } else {
                            0
                        };
                        charge.add_non_spillable(
                            value_bytes(&identity)
                                + key_bytes
                                + external_key_bytes(&representation)
                                + slots * size_of::<BranchMatch>(),
                        )?;
                        let mut ordered = Vec::new();
                        ordered
                            .try_reserve_exact(slots)
                            .map_err(|_| allocation_error())?;
                        ordered.resize_with(slots, BranchMatch::default);
                        vacant.insert(Entry {
                            identity,
                            representation,
                            score: 0.0,
                            best: u64::MAX,
                            seen: 0,
                            ordered,
                        })
                    }
                    hashbrown::hash_map::Entry::Occupied(occupied) => {
                        let entry = occupied.into_mut();
                        if representation < entry.representation {
                            let old = value_bytes(&entry.identity)
                                + external_key_bytes(&entry.representation);
                            let new = value_bytes(&identity) + external_key_bytes(&representation);
                            charge.add_non_spillable(new.saturating_sub(old))?;
                            entry.identity = identity;
                            entry.representation = representation;
                            charge.release_bytes(old.saturating_sub(new));
                        }
                        entry
                    }
                };
                if entry.seen & bit == 0 {
                    work.unique[branch_index] += 1;
                    if entry.seen.count_ones() == 1 {
                        work.overlap += 1;
                    }
                    entry.seen |= bit;
                    entry.score += weights[branch_index] / (constant + rank as f64);
                    entry.best = entry.best.min(rank);
                    if let Some(projection) = &order_projection {
                        let program = order_program.get_or_insert_with(|| {
                            super::super::eval::PlanProjectionProgram::compile_once(
                                &row, projection,
                            )
                        });
                        let evaluate =
                            || program.project_row_values_with_capacity(&row, projection.len());
                        let values = if let Some(sink) = &replay_sink {
                            let result = crate::engine::api::with_statement_warning_sink(
                                sink.clone(),
                                evaluate,
                            );
                            sink.lock().clear();
                            result?
                        } else {
                            evaluate()?
                        };
                        charge.add_non_spillable(value_bytes(&values))?;
                        entry.ordered[branch_index] = BranchMatch { rank, values };
                    }
                }
                if let Some(start) = start {
                    work.fusion_ns += start.elapsed().as_nanos();
                }
            }
            Ok(())
        })
        .map_err(|error| {
            let message = format!(
                "RRF branch '{}': {}",
                spec.branches[branch_index].name,
                error.message()
            );
            error.with_message(message)
        })?;
        if let Some(start) = branch_start {
            work.elapsed_ns[branch_index] = start.elapsed().as_nanos() as u64;
        }
        #[cfg(test)]
        if let Some(hook) = branch_hook() {
            hook(branch_index);
        }
    }
    let start = recording.then(std::time::Instant::now);
    work.union = state.len() as u64;
    let k = window.unwrap_or(state.len()).min(state.len());
    let selection_bytes = k.saturating_mul(size_of::<HeapEntry<'_>>());
    charge.add_non_spillable(selection_bytes)?;
    peak = peak.max(charge.charged());
    let mut entries = if k < state.len() {
        let mut heap = std::collections::BinaryHeap::<HeapEntry<'_>>::new();
        heap.try_reserve_exact(k).map_err(|_| allocation_error())?;
        for entry in state.into_values() {
            crate::engine::cancel::check_cancelled()?;
            if heap.len() < k {
                heap.push(HeapEntry {
                    entry,
                    collations: &collations,
                });
            } else if heap
                .peek()
                .is_some_and(|worst| compare_entries(&entry, &worst.entry, &collations).is_lt())
            {
                *heap.peek_mut().expect("nonempty fusion heap") = HeapEntry {
                    entry,
                    collations: &collations,
                };
            }
        }
        heap.into_vec()
    } else {
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(k)
            .map_err(|_| allocation_error())?;
        for entry in state.into_values() {
            crate::engine::cancel::check_cancelled()?;
            entries.push(HeapEntry {
                entry,
                collations: &collations,
            });
        }
        entries
    };
    // The table and all losing candidates have now been dropped.
    let live = selection_bytes
        + entries
            .iter()
            .map(|item| item.entry.owned_bytes())
            .sum::<usize>();
    charge.release_bytes(charge.charged().saturating_sub(live));
    let mut order = Vec::new();
    if k > 1024 {
        charge.add_non_spillable(k * size_of::<usize>())?;
        order.try_reserve_exact(k).map_err(|_| allocation_error())?;
        order.extend(0..k);
        crate::engine::executor::dispatch::cancellable_window_sort(&mut order, |a, b| {
            entries[a].cmp(&entries[b])
        })?;
    } else {
        entries.sort_unstable();
    }
    let metas = columns
        .iter()
        .map(|column| {
            intern_col_meta(ColMeta {
                table: "$rrf".into(),
                alias: None,
                column: column.name.clone(),
                column_type: column.column_type,
                source: column.source.clone(),
                invisible: false,
            })
        })
        .collect::<Vec<_>>();
    let mut output = charge.sibling();
    output.add_non_spillable(
        k.saturating_mul(size_of::<PlanRow>() + columns.len() * size_of::<PlanField>()),
    )?;
    let mut rows = Vec::new();
    rows.try_reserve_exact(k).map_err(|_| allocation_error())?;
    let mut details = if *collect_score_details && k != 0 {
        Some(super::metadata::Details::new(
            db,
            spec,
            &weights,
            &mut charge,
        )?)
    } else {
        None
    };
    peak = peak.max(charge.charged() + output.charged());
    for i in 0..k {
        crate::engine::cancel::check_cancelled()?;
        let index = order.get(i).copied().unwrap_or(i);
        let entry = std::mem::take(&mut entries[index].entry);
        let owned = entry.owned_bytes();
        let payload = entry
            .identity
            .iter()
            .map(Value::heap_capacity)
            .sum::<usize>();
        let mut fields = Vec::new();
        fields
            .try_reserve_exact(columns.len())
            .map_err(|_| allocation_error())?;
        let mut push = |value| {
            fields.push(PlanField {
                meta: metas[fields.len()].clone(),
                value,
            })
        };
        for value in entry.identity {
            push(value);
        }
        push(Value::Double(entry.score));
        push(Value::UInt(entry.best));
        push(Value::UInt(entry.seen.count_ones() as u64));
        if let Some(details) = &mut details {
            let bytes = details.encode(
                entry.ordered.iter().map(|m| (m.rank, m.values.as_slice())),
                &weights,
                constant,
                &mut output,
            )?;
            push(Value::Json(bytes));
        } else if spec.score_details {
            push(Value::Null);
        }
        rows.push(PlanRow::from_fields(fields));
        peak = peak.max(charge.charged() + output.charged());
        output.absorb(&mut charge.split(payload));
        charge.release_bytes(owned - payload);
    }
    if let Some(start) = start {
        work.fusion_ns += start.elapsed().as_nanos();
    }
    super::super::analyze_stats::add_peak_memory(plan, peak as u64);
    super::super::analyze_stats::add_rrf_work(plan, &work);
    Ok(Box::new(FusionStream {
        rows: rows.into_iter(),
        _charge: output,
    }))
}

fn compare_entries(left: &Entry, right: &Entry, collations: &[Option<u16>]) -> std::cmp::Ordering {
    use crate::engine::executor::sort::{compare_value_for_sort, SortField};
    right
        .score
        .total_cmp(&left.score)
        .then_with(|| left.best.cmp(&right.best))
        .then_with(|| {
            left.identity
                .iter()
                .zip(&right.identity)
                .zip(collations)
                .map(|((left, right), collation)| {
                    compare_value_for_sort(
                        left,
                        right,
                        SortField {
                            ascending: true,
                            nulls_first: true,
                            collation_id: *collation,
                        },
                    )
                })
                .find(|order| !order.is_eq())
                .unwrap_or_else(|| left.representation.cmp(&right.representation))
        })
}
struct HeapEntry<'a> {
    entry: Entry,
    collations: &'a [Option<u16>],
}
impl PartialEq for HeapEntry<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for HeapEntry<'_> {}
impl PartialOrd for HeapEntry<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HeapEntry<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        compare_entries(&self.entry, &other.entry, self.collations)
    }
}
