//! Score providers for row-based locking reads, shared with FulltextScan.
use super::super::*;
use super::plan::{build_fulltext_match_runtime, fulltext_runtime_score, FtMatchRuntime};
use std::cell::RefCell;
thread_local! {static SCORES:RefCell<Vec<(u64,f64)>>=const {RefCell::new(Vec::new())};}
pub(in crate::engine::executor) struct RowScope(Vec<(u64, f64)>);
impl Drop for RowScope {
    fn drop(&mut self) {
        SCORES.with(|s| *s.borrow_mut() = std::mem::take(&mut self.0));
    }
}
pub(crate) fn current_score(expr: &Expr) -> Option<Value> {
    let id = crate::engine::expr_program::expr_fingerprint(expr);
    SCORES.with(|s| {
        s.borrow()
            .iter()
            .find(|(key, _)| *key == id)
            .map(|(_, score)| Value::Double(*score))
    })
}
pub(in crate::engine::executor) struct Providers {
    snapshot_scn: u64,
    runtimes: Vec<FtMatchRuntime>,
    documents: Option<HashMap<crate::storage::DmlRowRef, crate::storage::RowId>>,
    _charge: crate::engine::executor::mem_budget::ScopedCharge,
}
impl Providers {
    pub(in crate::engine::executor) fn empty() -> Self {
        Self {
            snapshot_scn: 0,
            runtimes: Vec::new(),
            documents: None,
            _charge: crate::engine::executor::mem_budget::ScopedCharge::new(0),
        }
    }

    pub(in crate::engine::executor) fn new(
        db: &Arc<Database>,
        txn: TxnView,
        table: &Arc<TableSchema>,
        stmt: &Select,
    ) -> Result<Self, QueryError> {
        let expressions = crate::planner::collect_fulltext_matches_in_select(stmt);
        if expressions.is_empty() {
            return Ok(Self::empty());
        }
        // Locking reads and writes require the current published version
        // even when the session holds an older consistent RR view.
        let (txn, _guard) =
            db.session_statement_view_with_guard(txn.txn_id, txn.isolation, None, false);
        Self::at_snapshot(db, txn, table, stmt, expressions)
    }

    pub(in crate::engine::executor) fn at_snapshot(
        db: &Arc<Database>,
        txn: TxnView,
        table: &Arc<TableSchema>,
        stmt: &Select,
        expressions: Vec<Expr>,
    ) -> Result<Self, QueryError> {
        if expressions.is_empty() {
            return Ok(Self::empty());
        }
        let _partial = crate::storage::schema::PartialIndexScope::new(
            table,
            stmt.selection.as_ref(),
            stmt.from.first().and_then(|s| s.alias.as_deref()),
        );
        let mut result = Vec::new();
        let mut plan_table = crate::planner::PlanTable::new(
            table.id,
            table.clone(),
            stmt.from.first().and_then(|t| t.alias.clone()),
        );
        plan_table.live_row_delta = db.table_live_row_delta(table.id);
        let mut charge = crate::engine::executor::mem_budget::ScopedCharge::new(0);
        let mut heap_rows = Vec::new();
        let mut documents = None;
        plan_table.explicit_partition_storage_ids =
            super::super::partition_clause::explicit_write_partitions(table.id);
        if let Some(source) = stmt.from.first().filter(|s| !s.partitions.is_empty()) {
            plan_table.explicit_partition_storage_ids =
                super::super::partition_clause::resolve_partition_clause(
                    db,
                    &source.name,
                    &source.partitions,
                )?;
        }
        let mut needs_heap = txn.historical || table.is_partitioned();
        if !needs_heap {
            for expression in &expressions {
                if let Some((mode, _, _, columns)) =
                    crate::planner::fulltext_match_parts(expression)
                {
                    if let Some(index) =
                        crate::planner::locking_fulltext_index(table, &columns, mode, stmt)
                    {
                        if (mode == crate::parser::FtMode::QueryExpansion
                            && index.predicate.is_some())
                            || !db.fulltext_index_covers_snapshot(index, txn)?
                            || (index.predicate.is_some()
                                && !table
                                    .iter_queryable_indexes()
                                    .any(|i| i.index_id == index.index_id && i.name == index.name))
                        {
                            needs_heap = true;
                            break;
                        }
                    }
                }
            }
        }
        if !expressions.is_empty() && needs_heap {
            let _scope = match &plan_table.explicit_partition_storage_ids {
                Some(ids) => super::super::partition_router::push_pruned_partitions(ids.clone()),
                None => super::super::partition_router::suspend_pruned_partitions(),
            };
            let mut ids = HashMap::new();
            for (storage_id, row) in
                db.scan_rows_with_storage(&db.storage_key_for_table(table), txn)?
            {
                charge.add_non_spillable(
                    crate::engine::executor::mem_budget::estimate_row_bytes(&row.values)
                        .saturating_mul(2)
                        .saturating_add(128),
                )?;
                let ordinal = heap_rows.len();
                let page = u32::try_from(ordinal >> 16).map_err(|_| {
                    crate::error::catalog::ER_OUTOFMEMORY.error("Too many FULLTEXT documents")
                })?;
                ids.insert(
                    crate::storage::DmlRowRef {
                        storage_id,
                        row_id: row.row_id,
                    },
                    crate::storage::RowId::new(page, ordinal as u16),
                );
                heap_rows.push(row.values);
            }
            documents = Some(ids);
        }
        for expr in expressions {
            let (mode, query, param, columns) = crate::planner::fulltext_match_parts(&expr)
                .ok_or_else(|| {
                    crate::error::catalog::ER_NOT_SUPPORTED_YET
                        .error("Unsupported MATCH expression")
                })?;
            let index = crate::planner::locking_fulltext_index(table, &columns, mode, stmt)
                .ok_or_else(|| {
                    crate::error::catalog::ER_FT_MATCHING_KEY_NOT_FOUND
                        .error("Can't find FULLTEXT index matching the column list")
                })?;
            let fingerprint = crate::engine::expr_program::expr_fingerprint(&expr);
            result.push(build_fulltext_match_runtime(
                db,
                txn,
                &plan_table,
                &plan_table,
                index,
                mode,
                &query,
                param,
                &index.columns,
                fingerprint,
                false,
                crate::planner::locking_fulltext_needs_score(stmt, fingerprint),
                documents.as_ref().map(|_| heap_rows.as_slice()),
            )?);
        }
        Ok(Self {
            snapshot_scn: txn.snapshot_scn,
            runtimes: result,
            documents,
            _charge: charge,
        })
    }
    pub(in crate::engine::executor) fn is_empty(&self) -> bool {
        self.runtimes.is_empty()
    }
    pub(in crate::engine::executor) fn stale(&self, db: &Database) -> bool {
        !self.is_empty() && self.snapshot_scn != db.visible_scn()
    }

    pub(in crate::engine::executor) fn append_scores(
        &self,
        row: crate::storage::DmlRowRef,
        out: &mut Vec<Value>,
    ) {
        if self.is_empty() {
            return;
        }
        let id = match &self.documents {
            Some(ids) => ids.get(&row).copied(),
            None => Some(row.row_id),
        };
        out.extend(
            self.runtimes
                .iter()
                .map(|p| Value::Double(id.map_or(0.0, |id| fulltext_runtime_score(p, id)))),
        );
    }

    pub(in crate::engine::executor) fn enter(
        &self,
        row: crate::storage::DmlRowRef,
    ) -> Option<RowScope> {
        if self.is_empty() {
            return None;
        }
        let id = match &self.documents {
            Some(ids) => ids.get(&row).copied(),
            None => Some(row.row_id),
        };
        let scores = self
            .runtimes
            .iter()
            .map(|p| {
                (
                    p.fingerprint,
                    id.map_or(0.0, |id| fulltext_runtime_score(p, id)),
                )
            })
            .collect();
        Some(RowScope(SCORES.with(|s| s.replace(scores))))
    }
}
