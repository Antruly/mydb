//! Row goals for non-blocking, read-only projections. Enumerate nested
//! literal FOR inputs in lexical order without materializing their product.
use super::*;

pub(super) fn rows<'p>(
    store: &mut GraphStore<'_>,
    program: &'p Program,
    row_goal: Option<usize>,
) -> Result<Option<Vec<Bindings<'p>>>, QueryError> {
    let Some(projection) = program.result.as_ref() else {
        return Ok(None);
    };
    if projection.limit.is_none() && row_goal.is_none() {
        return Ok(None);
    }
    if projection.distinct
        || !projection.order.is_empty()
        || projection.items.iter().any(|(e, _)| e.is_aggregate())
    {
        return Ok(None);
    }
    let Some((
        Clause::Match {
            patterns,
            optional: false,
            predicate: None,
        },
        inputs,
    )) = program.clauses.split_last()
    else {
        return Ok(None);
    };
    let [pattern] = patterns.as_slice() else {
        return Ok(None);
    };
    let literal = |expr: &Expression| matches!(expr,Expression::Atom(i) if matches!(program.atoms[*i],Expr::Literal(_)));
    if pattern.steps.len() > 1
        || pattern.path.is_some()
        || pattern.shortest
        || pattern.start.predicate.is_some()
        || !pattern.start.properties.iter().all(|(_, e)| literal(e))
        || !inputs
            .iter()
            .all(|c| matches!(c,Clause::For(_,items) if items.iter().all(&literal)))
    {
        return Ok(None);
    }
    if let [step] = pattern.steps.as_slice() {
        if !inputs.is_empty()
            || pattern.mode != PathMode::Walk
            || step.quantified
            || step.edge.labels.len() != 1
            || step.edge.variable.is_some()
            || !step.edge.properties.is_empty()
            || step.edge.predicate.is_some()
            || !step.node.properties.is_empty()
            || step.node.predicate.is_some()
            || !store.has_labeled_adjacency()
            || step.node.variable.is_some() && step.node.variable == pattern.start.variable
            || crate::storage::lock_waits_nonblocking()
        {
            return Ok(None);
        }
    }
    // A row goal must not suppress conversion errors on later rows.
    for (item, _) in &projection.items {
        let total = match item {
            Expression::Property(n, _) => {
                pattern.start.variable.as_ref() == Some(n)
                    || pattern.steps.first().is_some_and(|s|s.node.variable.as_ref() == Some(n))
            }
            Expression::ElementId(_) | Expression::Variable(_) => true,
            Expression::Atom(_) => literal(item),
            Expression::Cast(inner, Cast::Int64) => match inner.as_ref() {
                Expression::Property(var, field) => {
                    pattern.start.variable.as_ref() == Some(var)
                        && store.seek_rank(&pattern.start.labels, field, &Json::from(0))? > 0
                }
                Expression::Variable(var) => inputs.iter().any(|c| {
                    let Clause::For(name, items) = c else { return false; };
                    name == var && items.iter().all(|item| {
                        matches!(item, Expression::Atom(i) if matches!(program.atoms[*i],Expr::Literal(crate::parser::Literal::Int(_))))
                    })
                }),
                _ => false,
            },
            _ => false,
        };
        if !total {
            return Ok(None);
        }
    }
    let limit = if let Some(goal) = row_goal {
        debug_assert!(projection.limit.is_none());
        goal
    } else {
        let Some(Expression::Atom(slot)) = projection.limit.as_ref() else {
            return Ok(None);
        };
        match &program.atoms[*slot] {
            Expr::Literal(crate::parser::Literal::Int(n)) if *n >= 0 => *n as usize,
            Expr::Literal(crate::parser::Literal::UInt(n)) => {
                usize::try_from(*n).unwrap_or(usize::MAX)
            }
            Expr::Placeholder(i) => match crate::engine::params::current_param_usize(*i) {
                Some(n) => n,
                None => return Ok(None),
            },
            _ => return Ok(None),
        }
    };
    if limit == 0
        || inputs
            .iter()
            .any(|c| matches!(c, Clause::For(_,v) if v.is_empty()))
    {
        return Ok(Some(Vec::new()));
    }
    let empty = Bindings::new();
    let (starts, proof) = if pattern.steps.is_empty()
        && pattern.start.labels.len() == 1
        && pattern.start.properties.is_empty()
        && !crate::storage::lock_waits_nonblocking()
    {
        (
            store.labeled_nodes(&pattern.start.labels[0], limit)?,
            ElementProof {
                label: Some(0),
                ..Default::default()
            },
        )
    } else {
        start_nodes(store, &program.atoms, &empty, &pattern.start, None)?
    };
    if let [step] = pattern.steps.as_slice() {
        let mut output = Vec::new();
        let before = store.examined();
        let mut consumed = 0;
        for entry in starts {
            let Some(root) = match_element_with_proof(
                store,
                &program.atoms,
                &empty,
                &pattern.start,
                entry,
                proof,
            )?
            else {
                continue;
            };
            consumed += 1;
            for node in store.first_neighbors(
                entry.id,
                step.direction,
                &step.edge.labels[0],
                &step.node.labels,
                limit - output.len(),
            )? {
                let mut row = root.as_ref().clone();
                if let Some(name) = &step.node.variable {
                    row.insert(name, Bound::Element(node));
                }
                reserve_binding(store, &row)?;
                output.push(row);
            }
            if output.len() == limit {
                break;
            }
        }
        store.hop(step, 1, consumed, output.len(), before);
        return Ok(Some(output));
    }
    let mut matches = Vec::new();
    for entry in starts {
        crate::engine::cancel::check_cancelled()?;
        if match_element_with_proof(store, &program.atoms, &empty, &pattern.start, entry, proof)?
            .is_some()
        {
            store.charge(2 * std::mem::size_of::<ElementRef>())?;
            matches.push(entry);
            if matches.len() == limit {
                break;
            }
        }
    }
    if matches.is_empty() {
        return Ok(Some(Vec::new()));
    }
    store.charge(std::mem::size_of_val(inputs))?;
    let mut positions = vec![0; inputs.len()];
    let mut output = Vec::new();
    loop {
        let mut row = Bindings::new();
        for (i, clause) in inputs.iter().enumerate() {
            let Clause::For(name, items) = clause else {
                unreachable!()
            };
            let value = eval(store, &program.atoms, &row, &items[positions[i]])?;
            row.insert(name, Bound::Scalar(value));
        }
        if let Some(t) = &mut store.trace {
            // Count consumed prefixes, not the (possibly truncated) output.
            for &position in positions.iter().rev() {
                t.seed_rows += 1;
                if position != 0 {
                    break;
                }
            }
        }
        for &entry in &matches {
            let mut out = row.clone();
            if let Some(name) = &pattern.start.variable {
                out.insert(name, Bound::Element(entry));
            }
            reserve_binding(store, &out)?;
            output.push(out);
            if output.len() == limit {
                return Ok(Some(output));
            }
        }
        let mut digit = inputs.len();
        loop {
            if digit == 0 {
                return Ok(Some(output));
            }
            digit -= 1;
            let Clause::For(_, items) = &inputs[digit] else {
                unreachable!()
            };
            positions[digit] += 1;
            if positions[digit] < items.len() {
                break;
            }
            positions[digit] = 0;
        }
    }
}
