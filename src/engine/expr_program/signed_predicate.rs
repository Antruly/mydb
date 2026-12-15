//! Speculative evaluation of signed integer predicates in bounded blocks.
//! Only pure, checked operations are admitted. A refusal discards the entire
//! mask before the ordered evaluator observes any rows or raises diagnostics.
use super::*;
use crate::engine::executor::vec::{
    batch::Batch, bitmap::Bitmap, hash_join::schema_column_uses_i64_lane,
};

const LANES: usize = 128;
const SLOTS: usize = 16;

impl ExprProgram {
    /// The leftmost AND operand is always evaluated. Predicates later in the
    /// tree cannot be moved across a diagnostic or a short-circuit boundary.
    pub(crate) fn leading_column_range(&self) -> Option<(usize, BinaryOp, usize)> {
        let mut node = &self.root;
        while let ExprNode::Binary {
            left,
            op: BinaryOp::And,
            ..
        } = node
        {
            node = left;
        }
        let ExprNode::Binary {
            left,
            op,
            right,
            semantics,
        } = node
        else {
            return None;
        };
        if semantics.comparison.needs_runtime_context()
            || !matches!(
                op,
                BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq
            )
        {
            return None;
        }
        let (ExprNode::Column(a), ExprNode::Column(b)) = (&**left, &**right) else {
            return None;
        };
        Some((*a, *op, *b))
    }

    pub(crate) fn try_signed_predicate(&self, batch: &Batch) -> Option<Bitmap> {
        let ExprNode::Binary { op, .. } = &self.root else {
            return None;
        };
        if !matches!(
            op,
            BinaryOp::And
                | BinaryOp::Or
                | BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Lt
                | BinaryOp::LtEq
                | BinaryOp::Gt
                | BinaryOp::GtEq
        ) {
            return None;
        }
        for &i in self.referenced_columns() {
            let column = batch.columns().get(i)?;
            if !schema_column_uses_i64_lane(batch.schema(), i)
                || column.as_i64_slice().is_none()
                || column
                    .nulls()
                    .is_some_and(|mask| mask.count_ones() != batch.num_rows())
            {
                return None;
            }
        }
        let truth = evaluate_blocks(&self.root, batch)?;
        record_column_eval_rows(batch.visible_rows() as u64);
        Some(truth)
    }
}

// Keep the fixed workspace out of the stack frames of ineligible predicates.
// The left subtree reuses its parent's output. Only right subtrees need a
// temporary, so left-associative chains need no extra space per operator.
#[inline(never)]
fn evaluate_blocks(root: &ExprNode, batch: &Batch) -> Option<Bitmap> {
    let mut slots = [[0i64; LANES]; SLOTS];
    let mut truth = Bitmap::new_all_invalid(batch.num_rows());
    for start in (0..batch.num_rows()).step_by(LANES) {
        let len = LANES.min(batch.num_rows() - start);
        evaluate(root, batch, start, len, &mut slots, 64)?;
        for (i, &v) in slots[0][..len].iter().enumerate() {
            if v != 0 {
                truth.set_true(start + i);
            }
        }
    }
    Some(truth)
}

fn evaluate(
    node: &ExprNode,
    batch: &Batch,
    start: usize,
    len: usize,
    slots: &mut [[i64; LANES]],
    depth: usize,
) -> Option<()> {
    let depth = depth.checked_sub(1)?;
    use BinaryOp::*;
    match node {
        ExprNode::Column(i) => {
            let data = batch.columns().get(*i)?.as_i64_slice()?;
            slots.first_mut()?[..len].copy_from_slice(&data[start..start + len]);
        }
        ExprNode::Const(Value::Int(v)) => slots.first_mut()?[..len].fill(*v),
        ExprNode::Placeholder(index) => {
            // Read the execution binding, never a value retained by a cached plan.
            let value = crate::engine::params::with_current_param(*index, |param| match param {
                Some(Value::Int(v)) => Some(*v),
                _ => None,
            })?;
            slots.first_mut()?[..len].fill(value);
        }
        ExprNode::Binary {
            left,
            op,
            right,
            semantics,
        } => {
            match op {
                Add | Sub | Mul if semantics.checked_integer_tree() => {}
                Eq | NotEq | Lt | LtEq | Gt | GtEq
                    if {
                        // Computed numeric provenance only affects mixed string
                        // coercion. Here both children must produce signed integers.
                        let mut provenance = semantics.comparison;
                        provenance.left_computed_numeric = false;
                        provenance.right_computed_numeric = false;
                        !provenance.needs_runtime_context()
                    } => {}
                And | Or => {}
                _ => return None,
            }
            evaluate(left, batch, start, len, slots, depth)?;
            let (out, rest) = slots.split_first_mut()?;
            evaluate(right, batch, start, len, rest, depth)?;
            let rhs = &rest[0][..len];
            let pairs = out[..len].iter_mut().zip(rhs);
            macro_rules! apply {
                (|$a:ident, $b:ident| $expr:expr) => {
                    for (slot, &$b) in pairs {
                        let $a = *slot;
                        *slot = $expr;
                    }
                };
            }
            // Dispatch once per block. Even for an inactive AND/OR lane an
            // overflow only declines speculation, never raises a SQL error.
            match op {
                Add => apply!(|a, b| a.checked_add(b)?),
                Sub => apply!(|a, b| a.checked_sub(b)?),
                Mul => apply!(|a, b| a.checked_mul(b)?),
                Eq => apply!(|a, b| i64::from(a == b)),
                NotEq => apply!(|a, b| i64::from(a != b)),
                Lt => apply!(|a, b| i64::from(a < b)),
                LtEq => apply!(|a, b| i64::from(a <= b)),
                Gt => apply!(|a, b| i64::from(a > b)),
                GtEq => apply!(|a, b| i64::from(a >= b)),
                And => apply!(|a, b| i64::from(a != 0 && b != 0)),
                Or => apply!(|a, b| i64::from(a != 0 || b != 0)),
                _ => unreachable!(),
            }
        }
        _ => return None,
    }
    Some(())
}
