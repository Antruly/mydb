//! Search states share immutable ancestors. A group observes only the
//! suffix belonging to its quantified step, while TRAIL and ACYCLIC
//! inspect the whole path, including earlier steps.
use super::*;

pub(super) struct Prefix {
    pub(super) parent: usize,
    pub(super) node: u64,
    pub(super) edge: Option<ElementRef>,
}

pub(super) fn repeats(arena: &[Prefix], mut id: usize, mode: &PathMode, n: &Neighbor) -> bool {
    if *mode == PathMode::Walk {
        return false;
    }
    loop {
        let p = &arena[id];
        if (*mode == PathMode::Acyclic && p.node == n.node)
            || (*mode == PathMode::Trail && p.edge == Some(n.edge))
        {
            return true;
        }
        if p.edge.is_none() {
            return false;
        }
        id = p.parent;
    }
}

pub(super) fn materialize(
    arena: &[Prefix],
    mut id: usize,
    depth: usize,
    cost: Option<Box<Json>>,
) -> Path {
    let mut nodes = Vec::with_capacity(depth + 1);
    let mut edges = Vec::with_capacity(depth);
    loop {
        let current = &arena[id];
        nodes.push(current.node);
        let Some(edge) = current.edge else { break };
        edges.push(edge);
        id = current.parent;
    }
    nodes.reverse();
    edges.reverse();
    Path { nodes, edges, cost }
}

pub(super) struct Arena {
    pub(super) links: Vec<Prefix>,
    charge: super::super::super::mem_budget::ScopedCharge,
    retain: bool,
}

impl Arena {
    pub(super) fn new(pattern: &Pattern, start: u64) -> Result<Self, QueryError> {
        let retain = pattern.path.is_some()
            || pattern.mode != PathMode::Walk
            || pattern
                .steps
                .iter()
                .any(|s| s.quantified && s.edge.variable.is_some());
        let mut arena = Self {
            links: Vec::new(),
            charge: super::super::super::mem_budget::ScopedCharge::new(0),
            retain,
        };
        arena.push(0, start, None)?;
        Ok(arena)
    }

    pub(super) fn push(
        &mut self,
        parent: usize,
        node: u64,
        edge: Option<ElementRef>,
    ) -> Result<usize, QueryError> {
        if !self.retain {
            return Ok(0);
        }
        let id = self.links.len();
        if id == self.links.capacity() {
            let additional = id.max(4);
            self.charge
                .add(additional * std::mem::size_of::<Prefix>())?;
            self.links.reserve_exact(additional);
        }
        self.links.push(Prefix { parent, node, edge });
        Ok(id)
    }

    pub(super) fn group(&self, mut id: usize, length: u8) -> Vec<ElementRef> {
        let mut edges = Vec::with_capacity(length as usize);
        for _ in 0..length {
            let link = &self.links[id];
            edges.push(link.edge.expect("quantified step has a parent"));
            id = link.parent;
        }
        edges.reverse();
        edges
    }
}
