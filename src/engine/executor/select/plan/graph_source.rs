//! SQL row source backed by a read-only property graph program.
use super::*;

pub(super) struct GraphTableStream {
    rows: crate::engine::executor::graph::GraphRows,
    metas: Vec<ColMetaRef>,
    filter: Option<Expr>,
    charge: crate::engine::executor::mem_budget::ScopedCharge,
}

pub(super) fn open(
    db: &Arc<Database>,
    txn: TxnView,
    plan: &PhysicalPlan,
) -> Result<GraphTableStream, QueryError> {
    let PhysicalPlan::GraphTableScan {
        source,
        row_goal,
        descriptor,
        relation,
        columns,
        filter,
        ..
    } = plan
    else {
        unreachable!("expected GraphTableScan");
    };
    let (rows, charge) = crate::engine::executor::graph::read_table(
        db,
        descriptor,
        &source.program,
        txn,
        filter.as_ref(),
        columns,
        row_goal.map(|g| g.resolve()),
        crate::engine::executor::select::analyze_stats::plan_key(plan),
    )?;
    Ok(GraphTableStream {
        rows,
        metas: synthetic_plan_metas(relation, columns),
        filter: filter.clone(),
        charge,
    })
}

impl PlanStream for GraphTableStream {
    fn next(&mut self) -> Result<Option<PlanRow>, QueryError> {
        while let Some(values) = self.rows.next_row()? {
            crate::engine::cancel::check_cancelled()?;
            let row_bytes = crate::engine::executor::mem_budget::estimate_row_bytes(&values);
            let row = PlanRow::from_fields(
                self.metas
                    .iter()
                    .cloned()
                    .zip(values)
                    .map(|(meta, value)| PlanField { meta, value })
                    .collect(),
            );
            self.charge.release_bytes(
                self.charge
                    .charged()
                    .min(row_bytes - std::mem::size_of::<Vec<Value>>()),
            );
            if self
                .filter
                .as_ref()
                .map(|predicate| eval::eval_plan_bool(predicate, &row))
                .transpose()?
                .unwrap_or(true)
            {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }
}
