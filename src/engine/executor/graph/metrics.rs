//! Bounded, statement-local counters. A scan owns its counters until the
//! result has been materialized. No trace is allocated for ordinary queries.
use crate::graph::Step;
use serde::Serialize;

#[derive(Debug, Default, Clone, Serialize)]
pub(in crate::engine::executor) struct GraphRuntime {
    pub scans: u64,
    pub source_rows: u64,
    pub edges_examined: u64,
    pub index_probes: u64,
    pub index_cache_hits: u64,
    pub label_scans: u64,
    pub node_scans: u64,
    pub id_probes: u64,
    pub projection_hits: u64,
    pub delta_batches: u64,
    pub heap_page_visits: u64,
    pub sql_filter_seeks: u64,
    pub sql_filter_fallbacks: u64,
    pub bounded_scans: u64,
    pub seed_rows: u64,
    pub query_peak_bytes: usize,
    pub graph_reserved_bytes: usize,
    pub indexes: Vec<String>,
    pub algorithms: Vec<&'static str>,
    pub row_goal: Option<usize>,
    pub hops: Vec<Hop>,
    pub truncated: bool,
    #[serde(skip)]
    pub steps: Vec<usize>,
    #[serde(skip)]
    pub owners: Vec<u64>,
}

#[derive(Debug, Default, Clone, Serialize)]
pub(in crate::engine::executor) struct Hop {
    /// Both offsets are one-based. Depth is local to a quantified step.
    step: usize,
    depth: u8,
    input: u64,
    output: u64,
    examined: u64,
}

impl GraphRuntime {
    pub(super) fn algorithm(&mut self, name: &'static str) {
        if !self.algorithms.contains(&name) {
            if self.algorithms.len() < 16 {
                self.algorithms.push(name);
            } else {
                self.truncated = true;
            }
        }
    }

    pub(super) fn index(&mut self, name: &str) {
        if !self.indexes.iter().any(|n| n == name) {
            if self.indexes.len() < 8 {
                self.indexes.push(name.to_owned());
            } else {
                self.truncated = true;
            }
        }
    }

    pub(super) fn hop(
        &mut self,
        step: &Step,
        depth: u8,
        input: usize,
        output: usize,
        examined: usize,
    ) {
        let Some(i) = self
            .steps
            .iter()
            .position(|p| *p == std::ptr::from_ref(step) as usize)
        else {
            self.truncated = true;
            return;
        };
        self.add_hop(Hop {
            step: i + 1,
            depth,
            input: input as u64,
            output: output as u64,
            examined: examined as u64,
        });
    }

    fn add_hop(&mut self, hop: Hop) {
        if let Some(entry) = self
            .hops
            .iter_mut()
            .find(|h| (h.step, h.depth) == (hop.step, hop.depth))
        {
            entry.input += hop.input;
            entry.output += hop.output;
            entry.examined += hop.examined;
        } else if self.hops.len() < 64 {
            self.hops.push(hop);
        } else {
            self.truncated = true;
        }
    }

    pub(in crate::engine::executor) fn merge(&mut self, other: Self) {
        if self.scans == 0 {
            self.row_goal = other.row_goal;
        } else if other.scans != 0 && other.row_goal != self.row_goal {
            self.row_goal = None;
        }
        self.scans += other.scans;
        for name in other.algorithms {
            self.algorithm(name);
        }
        self.source_rows += other.source_rows;
        self.edges_examined += other.edges_examined;
        self.index_probes += other.index_probes;
        self.index_cache_hits += other.index_cache_hits;
        self.label_scans += other.label_scans;
        self.node_scans += other.node_scans;
        self.id_probes += other.id_probes;
        self.projection_hits += other.projection_hits;
        self.delta_batches += other.delta_batches;
        self.heap_page_visits += other.heap_page_visits;
        self.sql_filter_seeks += other.sql_filter_seeks;
        self.sql_filter_fallbacks += other.sql_filter_fallbacks;
        self.bounded_scans += other.bounded_scans;
        self.seed_rows += other.seed_rows;
        self.query_peak_bytes = self.query_peak_bytes.max(other.query_peak_bytes);
        self.graph_reserved_bytes = self.graph_reserved_bytes.max(other.graph_reserved_bytes);
        self.truncated |= other.truncated;
        for name in other.indexes {
            self.index(&name);
        }
        for hop in other.hops {
            self.add_hop(hop);
        }
    }

    pub(in crate::engine::executor) fn tree(&self) -> String {
        use std::fmt::Write;
        let mut out=format!(" [graph rows={} edges={} indexes={:?} probes={} cache_hits={} labels={} scans={} projections={} delta_batches={} filter_seeks={} filter_fallbacks={} bounded={} seeds={} reserved={} query_peak={}",
            self.source_rows,self.edges_examined,self.indexes,self.index_probes,self.index_cache_hits,self.label_scans,self.node_scans,self.projection_hits,self.delta_batches,self.sql_filter_seeks,self.sql_filter_fallbacks,self.bounded_scans,self.seed_rows,self.graph_reserved_bytes,self.query_peak_bytes);
        let _ = write!(out, " algorithms={:?}", self.algorithms);
        if let Some(goal) = self.row_goal {
            let _ = write!(out, " row_goal={goal}");
        }
        for h in &self.hops {
            let _ = write!(
                out,
                " hop={}.{}:{}->{} examined={}",
                h.step, h.depth, h.input, h.output, h.examined
            );
        }
        if self.truncated {
            out.push_str(" truncated");
        }
        out.push(']');
        out
    }
}
