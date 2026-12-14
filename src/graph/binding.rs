use super::*;
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Node,
    Edge,
    Group,
    Path,
    Input,
}

#[derive(Clone, Default)]
struct Scope<'a> {
    names: HashMap<&'a str, Kind>,
    seed: Option<(&'a str, &'a [crate::parser::SelectItem])>,
}

fn declare<'a>(scope: &mut Scope<'a>, name: &'a str, kind: Kind) -> Result<(), String> {
    if scope
        .names
        .get(name)
        .is_some_and(|previous| *previous != kind)
    {
        return Err(format!("Incompatible uses of GQL variable '{name}'"));
    }
    scope.names.insert(name, kind);
    Ok(())
}

fn validate_expr(scope: &Scope<'_>, expr: &Expression) -> Result<(), String> {
    let need = |name: &str, kinds: &[Kind]| match scope.names.get(name) {
        None => Err(format!("Unbound GQL variable '{name}'")),
        Some(kind) if kinds.is_empty() || kinds.contains(kind) => Ok(()),
        _ => Err(format!("Invalid type for GQL variable '{name}'")),
    };
    match expr {
        Expression::Reduce(_, expr) | Expression::CountDistinct(expr) => validate_expr(scope, expr),
        Expression::Count(arg) => arg
            .as_ref()
            .map_or(Ok(()), |expr| validate_expr(scope, expr)),
        Expression::Atom(_) => Ok(()),
        Expression::PerInputLimit(limit) => validate_expr(scope, limit),
        Expression::Coalesce(items) => items.iter().try_for_each(|e| validate_expr(scope, e)),
        Expression::Record(fields) => fields
            .iter()
            .try_for_each(|(_, value)| validate_expr(scope, value)),
        Expression::Variable(name) => need(name, &[]),
        Expression::Property(name, key) => {
            if let Some((var, columns)) = scope.seed {
                if name == var
                    && !columns
                        .iter()
                        .any(|c| syntax::seed_column(c) == Some(key.as_str()))
                {
                    return Err(format!("Unknown TABLE seed column '{name}.{key}'"));
                }
            }
            need(name, &[Kind::Node, Kind::Edge, Kind::Input])
        }
        Expression::PathElementId(name, index, _) => {
            need(name, &[Kind::Path])?;
            validate_expr(scope, index)
        }
        Expression::HasLabel(name, _) | Expression::ElementId(name) => {
            need(name, &[Kind::Node, Kind::Edge])
        }
        Expression::PathCost(name) | Expression::PathLength(name) => need(name, &[Kind::Path]),
        Expression::Cast(expr, _) | Expression::Not(expr) | Expression::IsNull(expr, _) => {
            validate_expr(scope, expr)
        }
        Expression::In(value, entries) => {
            validate_expr(scope, value)?;
            entries
                .iter()
                .try_for_each(|entry| validate_expr(scope, entry))
        }
        Expression::Binary(a, _, b) => {
            validate_expr(scope, a)?;
            validate_expr(scope, b)
        }
    }
}

fn element<'a>(
    scope: &mut Scope<'a>,
    element: &'a Element,
    kind: Kind,
    insert: bool,
) -> Result<(), String> {
    if !insert {
        if let Some(variable) = &element.variable {
            declare(scope, variable, kind)?;
        }
    }
    for (_, expr) in &element.properties {
        validate_expr(scope, expr)?;
    }
    if let Some(predicate) = &element.predicate {
        validate_expr(scope, predicate)?;
    }
    if insert {
        if let Some(variable) = &element.variable {
            if scope.names.contains_key(variable.as_str())
                && (kind == Kind::Edge
                    || !element.labels.is_empty()
                    || !element.properties.is_empty())
            {
                return Err(format!("INSERT cannot redefine GQL variable '{variable}'"));
            }
            declare(scope, variable, kind)?;
        }
    }
    Ok(())
}

fn pattern<'a>(scope: &mut Scope<'a>, pattern: &'a Pattern, insert: bool) -> Result<(), String> {
    element(scope, &pattern.start, Kind::Node, insert)?;
    for step in &pattern.steps {
        if insert {
            // The destination must exist before the edge can be constructed.
            element(scope, &step.node, Kind::Node, true)?;
            element(scope, &step.edge, Kind::Edge, true)?;
            continue;
        }
        if step.quantified {
            let mut inner = scope.clone();
            element(&mut inner, &step.edge, Kind::Edge, false)?;
            if let Some(variable) = &step.edge.variable {
                declare(scope, variable, Kind::Group)?;
            }
        } else {
            element(scope, &step.edge, Kind::Edge, insert)?;
        }
        element(scope, &step.node, Kind::Node, insert)?;
    }
    if let Some(name) = &pattern.path {
        declare(scope, name, Kind::Path)?;
    }
    Ok(())
}

pub(super) fn validate(program: &Program) -> Result<(), String> {
    let mut scope = Scope::default();
    for clause in &program.clauses {
        match clause {
            Clause::ForTable(name, slot) => {
                let Some(crate::parser::Expr::Subquery(seed)) = program.atoms.get(*slot) else {
                    return Err("Invalid GRAPH_TABLE seed SELECT".into());
                };
                if !scope.names.is_empty() {
                    return Err("TABLE seed must be the first input".into());
                }
                scope.seed = Some((name, &seed.projection));
                declare(&mut scope, name, Kind::Input)?;
            }
            Clause::ForJson(name, input) => {
                validate_expr(&scope, input)?;
                if scope.names.contains_key(name.as_str()) {
                    return Err(format!("Duplicate GQL binding '{name}'"));
                }
                declare(&mut scope, name, Kind::Input)?;
            }
            Clause::For(name, values) => {
                for expr in values {
                    validate_expr(&scope, expr)?;
                }
                if scope.names.contains_key(name.as_str()) {
                    return Err(format!("Duplicate GQL binding '{name}'"));
                }
                declare(&mut scope, name, Kind::Input)?;
            }
            Clause::Match {
                patterns,
                predicate,
                ..
            } => {
                for item in patterns {
                    pattern(&mut scope, item, false)?;
                }
                if let Some(expr) = predicate {
                    validate_expr(&scope, expr)?;
                }
            }
            Clause::Merge(node) => element(&mut scope, node, Kind::Node, true)?,
            Clause::MergeEdge { from, to, edge, .. } => {
                for name in [from, to] {
                    if scope.names.get(name.as_str()) != Some(&Kind::Node) {
                        return Err(format!("Edge MERGE requires a bound node '{name}'"));
                    }
                }
                element(&mut scope, edge, Kind::Edge, true)?;
            }
            Clause::Insert(patterns) => {
                for item in patterns {
                    pattern(&mut scope, item, true)?;
                }
            }
            Clause::Set(changes) | Clause::Remove(changes) => {
                for change in changes {
                    let name = match change {
                        Change::Label { variable, .. } => variable,
                        Change::Property {
                            variable, value, ..
                        } => {
                            if let Some(expr) = value {
                                validate_expr(&scope, expr)?;
                            }
                            variable
                        }
                    };
                    validate_mutation(&scope, name)?;
                }
            }
            Clause::Delete { variables, .. } => {
                for name in variables {
                    validate_mutation(&scope, name)?;
                }
            }
        }
    }
    if let Some(projection) = &program.result {
        for (expression, _) in &projection.items {
            validate_expr(&scope, expression)?;
        }
        for (expression, _) in &projection.order {
            if matches!(expression, Expression::Variable(name) if projection.items.iter().any(|(_, alias)| alias == name))
            {
                continue;
            }
            if (expression.is_aggregate()
                || projection.items.iter().any(|(item, _)| item.is_aggregate()))
                && !projection.items.iter().any(|(item, _)| item == expression)
            {
                return Err("Grouped ORDER BY requires a projected expression or alias".into());
            }
            validate_expr(&scope, expression)?;
        }
        if matches!(projection.limit, Some(Expression::PerInputLimit(_))) {
            let inputs = program.clauses.split_first();
            if !matches!(inputs,Some((Clause::For(..)|Clause::ForTable(..)|Clause::ForJson(..),rest))
                if !rest.is_empty() && rest.iter().all(|c|matches!(c,Clause::Match{..})))
                || projection.order.is_empty()
                || projection.distinct
                || projection.items.iter().any(|(e, _)| e.is_aggregate())
            {
                return Err("LIMIT PER INPUT requires one FOR, read-only MATCH and an ordered non-aggregate RETURN without DISTINCT".into());
            }
        }
        if let Some(limit) = &projection.limit {
            validate_expr(&Scope::default(), limit)?;
        }
    }
    Ok(())
}

fn validate_mutation(scope: &Scope<'_>, name: &str) -> Result<(), String> {
    if matches!(scope.names.get(name), Some(Kind::Node | Kind::Edge)) {
        Ok(())
    } else {
        Err(format!(
            "GQL mutation requires a bound node or edge variable, got '{name}'"
        ))
    }
}
