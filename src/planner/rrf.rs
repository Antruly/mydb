//! N-ary RRF planning. Retrieval windows are never reduced by outer LIMIT.
use super::*;
use crate::engine::executor::select::hybrid;
use crate::parser::{Literal, QueryExpr, RrfFusion};

fn normalize(db: &Database, select: &mut Select, details: bool) -> Result<(), QueryError> {
    crate::engine::params::validate_limit(select.limit.as_ref())?;
    crate::engine::params::validate_limit(select.offset.as_ref())?;
    if limit_usize(select.offset.as_ref()).unwrap_or(0) != 0 {
        return Err(
            crate::error::catalog::ER_NOT_SUPPORTED_YET.error("RRF branch OFFSET must be zero")
        );
    }

    // The parser has already replaced positional references. Bind remaining
    // aliases once in this branch's own FROM/CTE scope, including expressions.
    resolve_order_by_output_refs(db, select)?;
    for item in &select.projection {
        if let SelectItem::Expr { expr, .. } = item {
            if !expr_is_deterministic(expr) {
                return Err(crate::error::catalog::ER_NOT_SUPPORTED_YET
                    .error("RRF identity expressions must be repeatable"));
            }
            if !select.order_by.iter().any(|order| order.expr == *expr) {
                select.order_by.push(OrderBy {
                    names_bound: true,
                    expr: expr.clone(),
                    asc: true,
                    nulls_first: None,
                });
            }
        }
    }
    // Details can evaluate an order value again after Top-K. This proof
    // includes subquery bodies, even across query-block boundaries.
    if details
        && select.order_by.iter().any(|order| {
            crate::parser::visit::any_expr(&order.expr, |node| match node {
                Expr::Function { name, .. } => !expr_is_deterministic(&Expr::Function {
                    name: name.clone(),
                    args: Vec::new(),
                    distinct: false,
                }),
                Expr::UserVariable(_) | Expr::SystemVariable { .. } => true,
                _ => false,
            })
        })
    {
        return Err(crate::error::catalog::ER_NOT_SUPPORTED_YET
            .error("RRF SCORE_DETAILS requires repeatable ordering expressions"));
    }
    Ok(())
}

fn input(db: &Database, query: &mut QueryExpr, details: bool) -> Result<PhysicalPlan, QueryError> {
    match query {
        QueryExpr::Select(select) => {
            normalize(db, select, details)?;
            if crate::engine::expr::session_only_full_group_by() {
                check_only_full_group_by(db, select)?;
            }
            hybrid::plan_branch(db, select)
        }
        QueryExpr::WithCte(with) => {
            let stubs = crate::engine::executor::cte::describe_definitions(&with.ctes, |query| {
                crate::engine::executor::select::describe_subquery_columns(db, query)
            })?;
            crate::engine::executor::cte::with_cte_registry_extended(stubs, || {
                input(db, &mut with.body, details)
            })
        }
        _ => Err(crate::error::catalog::ER_NOT_SUPPORTED_YET
            .error("RRF requires ordered SELECT branches")),
    }
}

pub(super) fn build(db: &Database, rrf: &RrfFusion) -> Result<PhysicalPlan, QueryError> {
    let columns = hybrid::describe_columns(db, rrf)?;
    let mut spec = rrf.clone();
    let mut inputs = Vec::with_capacity(spec.branches.len());
    let mut cost = crate::engine::cbo::Cost::scalar(0.0);
    let mut input_rows = 0.0;
    for (i, branch) in spec.branches.iter_mut().enumerate() {
        crate::parser::rrf::validate_branch(&branch.query)
            .map_err(|error| error.spec.error(error.message))?;
        let mut plan = input(db, &mut branch.query, spec.score_details)?;
        plan.walk_mut(|node| {
            if let PhysicalPlan::VectorIndexScan { order_by, .. } = node {
                if order_by.len() == 1 {
                    order_by.push(OrderBy {
                        names_bound: false,
                        expr: Expr::Literal(Literal::Int(0)),
                        asc: true,
                        nulls_first: None,
                    });
                }
            }
        });
        // Plan and validate every branch. Only known literal zeros can
        // eliminate work from the estimate of a reusable plan.
        let zero_limit = matches!(
            branch
                .query
                .leftmost_select()
                .and_then(|s| s.limit.as_ref()),
            Some(crate::parser::LimitValue::Rows(0))
        );
        let zero_weight = matches!(
            spec.weights[i],
            Expr::Literal(Literal::Int(0) | Literal::UInt(0) | Literal::Float(0.0))
        );
        if !zero_limit && !zero_weight {
            input_rows += estimated_rows(&plan);
            cost = cost.add(&plan_cost(&plan));
        }
        inputs.push(plan);
    }
    let collect_score_details = spec.score_details && hybrid::score_details_required();
    let output_window = hybrid::current_output_window();
    let window_rows = output_window.as_ref().and_then(|w| {
        let n = limit_usize(Some(&w.limit))?;
        let offset = match &w.offset {
            Some(o) => limit_usize(Some(o))?,
            None => 0,
        };
        Some(if n == 0 { 0 } else { n.saturating_add(offset) })
    });
    let rows = window_rows.map_or(input_rows, |n| input_rows.min(n as f64));
    // The window bounds only final output. Without distinct-key statistics
    // retain the sum of active inputs as the upper estimate for map entries.
    let state_bytes = 512.0
        + columns.len() as f64 * 32.0
        + if collect_score_details {
            inputs.len() as f64 * 64.0
        } else {
            0.0
        };
    if window_rows == Some(0) {
        cost = crate::engine::cbo::Cost::scalar(0.0);
    } else {
        let work = input_rows
            + rows * rows.max(1.0).log2()
            + if collect_score_details {
                rows * inputs.len() as f64
            } else {
                0.0
            };
        cost.total += work * 0.02;
        cost.cpu_units += work;
        cost.mem_bytes = cost.mem_bytes.max(input_rows * state_bytes);
    }
    cost.startup = cost.total;
    Ok(PhysicalPlan::RrfFusion {
        inputs,
        collect_score_details,
        spec: Arc::new(spec),
        output_window,
        columns,
        estimated_rows: rows,
        cost,
    })
}
