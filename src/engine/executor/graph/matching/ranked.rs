//! Bounded uniform-cost search. The arena shares prefixes, but membership
//! for TRAIL/ACYCLIC is local to a path. A zero-cost cycle still consumes a hop.
use super::prefix::{materialize, repeats, Prefix};
use super::*;
use std::cmp::Reverse;
use std::collections::BinaryHeap;

#[derive(Eq, PartialEq)]
struct Candidate {
    cost: Json,
    depth: u8,
    id: usize,
}

impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> Ordering {
        values::compare(&self.cost, &other.cost)
            .expect("finite numeric path cost")
            .then(self.depth.cmp(&other.depth))
            .then(self.id.cmp(&other.id))
    }
}
impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub(super) fn advance(cost: &Json, weight: Json) -> Result<Json, QueryError> {
    let w = weight
        .as_f64()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .ok_or_else(|| {
            invalid("CHEAPEST requires a nonnegative numeric weight on each matching edge")
        })?;
    if let (Some(c), Some(n)) = (cost.as_u64(), weight.as_u64()) {
        return c
            .checked_add(n)
            .map(Json::from)
            .ok_or_else(|| invalid("GQL path cost overflow"));
    }
    let n = cost.as_f64().expect("numeric cost") + w;
    if !n.is_finite() {
        return Err(invalid("GQL path cost overflow"));
    }
    Ok(Json::from(n))
}

pub(super) fn search<'p>(
    store: &mut GraphStore<'_>,
    atoms: &[Expr],
    row: &Bindings<'p>,
    start: ElementRef,
    pattern: &'p Pattern,
    predicate: Option<&Expression>,
    mode: &PathMode,
    k: u8,
    weight: Option<&str>,
    out: &mut Vec<Bindings<'p>>,
) -> Result<(), QueryError> {
    let [step] = pattern.steps.as_slice() else {
        return Err(invalid("Ranked paths require one edge pattern"));
    };
    let mut scratch = super::super::super::mem_budget::ScopedCharge::new(0);
    // Includes the heap item, arena node, hash slots and growth slack.
    scratch.add(512)?;
    let mut arena = vec![Prefix {
        parent: 0,
        node: start.id,
        edge: None,
    }];
    let mut queue = BinaryHeap::new();
    queue.push(Reverse(Candidate {
        cost: Json::from(0),
        depth: 0,
        id: 0,
    }));
    let mut selected = crate::util::fast_hash::ah_hash_map::<u64, u8>();
    let mut expanded = crate::util::fast_hash::ah_hash_map();
    let mut candidates = Vec::new();
    // At the same depth identical WALK states have identical continuations.
    // An endpoint predicate can observe a bound edge group, so keep such
    // prefixes separate. Finish the search even for a pre-bound target:
    // invalid weights on another reachable edge must be reported.
    let prune = *mode == PathMode::Walk
        && step.edge.variable.is_none()
        && !pattern
            .path
            .as_deref()
            .is_some_and(|name| row.contains_key(name));
    while let Some(Reverse(candidate)) = queue.pop() {
        crate::engine::cancel::check_cancelled()?;
        let node = arena[candidate.id].node;
        if prune {
            // Equal costs in different representations do not have
            // identical continuations (checked integer vs floating addition).
            let class = if weight.is_none() {
                (false, 0)
            } else if let Some(n) = candidate.cost.as_u64() {
                (false, n)
            } else {
                (true, candidate.cost.as_f64().unwrap().to_bits())
            };
            let n = expanded
                .entry((node, candidate.depth, class))
                .or_insert(0u8);
            if *n == k {
                continue;
            }
            *n += 1;
        }
        if candidate.depth >= step.lower {
            // Accounted together with the arena slot. Retain only the
            // ordering key until all competing prefixes have been expanded.
            candidates.push(Candidate {
                cost: candidate.cost.clone(),
                depth: candidate.depth,
                id: candidate.id,
            });
        }
        if candidate.depth == step.upper {
            continue;
        }
        let before = store.examined();
        let old = arena.len();
        for n in step_neighbors(store, node, step)? {
            if repeats(&arena, candidate.id, mode, &n)
                || match_element(store, atoms, row, &step.edge, n.edge)?.is_none()
            {
                continue;
            }
            let cost = match weight {
                Some(name) => advance(&candidate.cost, store.property(n.edge, name)?)?,
                None => Json::from(candidate.depth + 1),
            };
            scratch.add(384)?;
            let id = arena.len();
            arena.push(Prefix {
                parent: candidate.id,
                node: n.node,
                edge: Some(n.edge),
            });
            queue.push(Reverse(Candidate {
                cost,
                depth: candidate.depth + 1,
                id,
            }));
        }
        store.hop(step, candidate.depth + 1, 1, arena.len() - old, before);
    }
    // A floating edge can round an integer prefix above 2^53 down.
    // The first k queue pops then need not be the cheapest k endpoints.
    if weight.is_some() && !candidates.is_sorted() {
        candidates.sort_unstable();
    }
    for candidate in candidates {
        crate::engine::cancel::check_cancelled()?;
        let node = arena[candidate.id].node;
        if selected.get(&node).copied().unwrap_or(0) < k {
            let mut endpoint = Cow::Borrowed(row);
            let mut path = None;
            let compatible = if let Some(name) = &step.edge.variable {
                let value = if step.quantified {
                    let p = materialize(
                        &arena,
                        candidate.id,
                        candidate.depth as usize,
                        weight.map(|_| Box::new(candidate.cost.clone())),
                    );
                    let group = Bound::Group(p.edges.clone());
                    path = Some(p);
                    group
                } else {
                    Bound::Element(arena[candidate.id].edge.expect("one hop"))
                };
                bind(endpoint.to_mut(), name, value)
            } else {
                true
            };
            if compatible {
                if let Some(entry) = store.lookup_reached_node(node)? {
                    if let Some(matched) =
                        match_element(store, atoms, &endpoint, &step.node, entry)?
                    {
                        let mut result = matched.into_owned();
                        let compatible = pattern.path.as_ref().is_none_or(|name| {
                            let path = path.unwrap_or_else(|| {
                                materialize(
                                    &arena,
                                    candidate.id,
                                    candidate.depth as usize,
                                    weight.map(|_| Box::new(candidate.cost.clone())),
                                )
                            });
                            bind(&mut result, name, Bound::Path(path))
                        });
                        if compatible {
                            *selected.entry(node).or_default() += 1;
                            if passes(store, atoms, &result, predicate)? {
                                reserve_binding(store, &result)?;
                                out.push(result);
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}
