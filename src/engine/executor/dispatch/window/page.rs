//! Stable final-page selection after complete window evaluation.
use super::*;

pub(super) struct Order {
    fields: Vec<crate::engine::executor::sort::SortField>,
    keys: Vec<Expr>,
    positions: Vec<Option<usize>>,
    schema: crate::storage::TableSchema,
}

impl Order {
    pub(super) fn bind(
        columns: &[Column],
        order_by: &[OrderBy],
        order_key_map: &[(Expr, String)],
    ) -> Self {
        let final_schema = synthetic_set_op_schema(&columns);
        let output_index: std::collections::HashMap<String, usize> = columns
            .iter()
            .enumerate()
            .map(|(idx, col)| (col.name.to_ascii_lowercase(), idx))
            .collect();
        let order_keys: Vec<Expr> = order_by
            .iter()
            .map(|item| {
                let mut e = item.expr.clone();
                rebind_expr_to_output_columns(&mut e, &order_key_map);
                e
            })
            .collect();
        let direct_order_positions: Vec<Option<usize>> = order_keys
            .iter()
            .enumerate()
            .map(|(index, expr)| {
                // Qualified expressions retain their projection slot even
                // when two output columns have the same display name.
                if let Some(position) = order_key_map
                    .iter()
                    .position(|(source, _)| source == &order_by[index].expr)
                {
                    return Some(position);
                }
                match expr {
                    Expr::Literal(crate::parser::Literal::Int(n)) if *n > 0 => {
                        Some(*n as usize - 1)
                    }
                    Expr::Literal(crate::parser::Literal::UInt(n)) if *n > 0 => {
                        Some(*n as usize - 1)
                    }
                    _ => crate::planner::expr_column_name(expr)
                        .and_then(|name| output_index.get(&name.to_ascii_lowercase()).copied()),
                }
            })
            .collect();
        let mut fields = crate::engine::executor::sort::fields_from_order_by(&order_by);
        for (index, (field, expr)) in fields.iter_mut().zip(&order_keys).enumerate() {
            field.collation_id = direct_order_positions[index]
                .and_then(|pos| columns.get(pos))
                .and_then(|c| c.source.collation_id)
                .or_else(|| {
                    crate::engine::expr::expr_collation(expr, &final_schema)
                        .map(|info| info.collation_id)
                });
        }

        Self {
            fields,
            keys: order_keys,
            positions: direct_order_positions,
            schema: final_schema,
        }
    }

    fn key(&self, row: &[Value]) -> Result<Vec<Value>, QueryError> {
        self.keys
            .iter()
            .enumerate()
            .map(|(idx, e)| match self.positions[idx] {
                Some(pos) => row.get(pos).cloned().ok_or_else(|| {
                    crate::storage::error(
                        crate::error::catalog::ER_BAD_FIELD_ERROR,
                        "Unknown column in window order clause",
                    )
                }),
                None => crate::engine::expr::eval_expr(e, &self.schema, row),
            })
            .collect()
    }

    pub(super) fn select_before_projection(
        &self,
        rows: &mut Vec<Vec<Value>>,
        projection: &[WindowFinalCol],
        window: (usize, usize),
    ) -> Result<bool, QueryError> {
        // Pure slot copies have no diagnostics or side effects to preserve on
        // discarded rows. Computed projections must still evaluate every row.
        if !projection
            .iter()
            .all(|p| matches!(p, WindowFinalCol::Index(_)))
        {
            return Ok(false);
        }
        let Some(positions) = self
            .positions
            .iter()
            .map(|position| {
                let WindowFinalCol::Index(source) = projection.get((*position)?)? else {
                    return None;
                };
                Some(*source)
            })
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(false);
        };
        self.apply_columns(rows, &positions, Some(window))?;
        Ok(true)
    }

    /// The materialized producer may already be above the soft spill
    /// watermark. Borrow its values and charge only a single permutation
    /// alongside the mandatory result buffers, including during paging.
    fn apply_columns(
        &self,
        rows: &mut Vec<Vec<Value>>,
        positions: &[usize],
        window: Option<(usize, usize)>,
    ) -> Result<(), QueryError> {
        use crate::engine::executor::{mem_budget, sort::compare_value_for_sort};
        use std::cmp::Ordering;
        let n = rows.len();
        let (offset, limit) = window.unwrap_or((0, n));
        if offset >= n || limit == 0 {
            rows.clear();
            return Ok(());
        }
        let end = offset.saturating_add(limit).min(n);
        if positions
            .iter()
            .max()
            .is_some_and(|&last| rows.iter().any(|row| row.len() <= last))
        {
            return Err(crate::storage::error(
                crate::error::catalog::ER_BAD_FIELD_ERROR,
                "Unknown column in window order clause",
            ));
        }
        let _charge =
            mem_budget::force_charge_scoped(n.saturating_mul(std::mem::size_of::<usize>()))?;
        let mut order = mem_budget::try_vec_with_capacity(n, "window result order")?;
        order.extend(0..n);
        let compare = |&a: &usize, &b: &usize| {
            for (&pos, &field) in positions.iter().zip(&self.fields) {
                let cmp = compare_value_for_sort(&rows[a][pos], &rows[b][pos], field);
                if cmp != Ordering::Equal {
                    return cmp;
                }
            }
            a.cmp(&b)
        };
        if end < n {
            order.select_nth_unstable_by(end, compare);
        }
        if offset > 0 {
            order[..end].select_nth_unstable_by(offset, compare);
        }
        order[offset..end].sort_unstable_by(compare);
        // Destination -> source cycles. Mark visited slots in the same array.
        for start in 0..n {
            if start % 1024 == 0 {
                crate::engine::cancel::check_cancelled()?;
            }
            let mut i = start;
            while order[i] != start {
                let next = order[i];
                rows.swap(i, next);
                order[i] = i;
                i = next;
            }
            order[i] = i;
        }
        rows.truncate(end);
        rows.drain(..offset);
        Ok(())
    }

    pub(super) fn apply(
        &self,
        rows: &mut Vec<Vec<Value>>,
        window: Option<(usize, usize)>,
    ) -> Result<(), QueryError> {
        if let Some(columns) = self.positions.iter().copied().collect::<Option<Vec<_>>>() {
            return self.apply_columns(rows, &columns, window);
        }
        use crate::engine::executor::memory_footprint::AllocatedBytes;
        let mut charge = crate::engine::executor::mem_budget::ScopedCharge::new(0);
        let mut prepared = Vec::new();
        for row in rows.iter() {
            let key = self.key(row)?;
            charge.add_non_spillable(key.allocated_bytes() + std::mem::size_of_val(&key) + 16)?;
            prepared.push(key);
        }
        let mut keys = prepared.into_iter();
        if let Some((offset, limit)) = window {
            crate::engine::executor::sort::sort_window_by_cached_keys(
                rows,
                &self.fields,
                offset,
                limit,
                |_| keys.next().expect("one prepared key per row"),
            );
        } else {
            crate::engine::executor::sort::sort_by_cached_keys(rows, &self.fields, |_| {
                keys.next().expect("one prepared key per row")
            });
        }
        Ok(())
    }
}
