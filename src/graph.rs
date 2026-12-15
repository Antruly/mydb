//! The GQL syntax and graph namespace shared by the parser and executor.

use crate::parser::Expr;
use serde::{Deserialize, Serialize};

mod binding;
pub(crate) mod layout;
mod syntax;
pub(crate) use syntax::{parse, parse_table, valid_seed_select};

pub(crate) const TABLE_PREFIX: &str = "__wb_graph_";
pub(crate) const STORAGE_TYPE: &str = "GRAPH STORAGE";
pub(crate) const MAX_HOPS: u8 = 16;
pub(crate) const GRAPH_NAME_ERROR: &str =
    "Graph names must be ASCII identifiers of at most 51 bytes";

pub(crate) fn valid_name(name: &str) -> bool {
    (1..=51).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub(crate) fn is_storage_table(name: &str) -> bool {
    name.get(..TABLE_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(TABLE_PREFIX))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Command {
    Create {
        graph: String,
        conditional: bool,
    },
    Drop {
        graph: String,
        conditional: bool,
    },
    SetGraph(String),
    ResetGraph,
    CreateProjection {
        graph: String,
        name: String,
        spec: ReadProjection,
    },
    DropProjection {
        graph: String,
        name: String,
    },
    CreateIndex {
        graph: String,
        name: String,
        spec: PropertyIndex,
    },
    DropIndex {
        graph: String,
        name: String,
    },
    Program(Program),
    ShowGraphs,
    ShowIndexes(String),
    ShowEdgeIndexes(String),
    ShowRetirements(String),
    ShowProjections(String),
    Analyze(String),
    RangeIndex {
        graph: String,
        incoming: bool,
        property: String,
        create: bool,
    },
    ShowRanges(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReadProjection {
    pub node: bool,
    pub label: String,
    pub fields: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "StoredPropertyIndex")]
pub struct PropertyIndex {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub edge: bool,
    pub label: String,
    pub property: String,
    pub kind: IndexType,
    pub unique: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<(String, IndexType)>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredPropertyIndex {
    #[serde(default)]
    edge: bool,
    label: String,
    property: String,
    kind: IndexType,
    unique: bool,
    #[serde(default)]
    parts: Vec<(String, IndexType)>,
}

impl TryFrom<StoredPropertyIndex> for PropertyIndex {
    type Error = String;

    fn try_from(raw: StoredPropertyIndex) -> std::result::Result<Self, String> {
        let StoredPropertyIndex {
            label,
            property,
            kind,
            unique,
            edge,
            parts,
        } = raw;
        let valid = if kind == IndexType::Composite {
            property.is_empty()
                && (2..=8).contains(&parts.len())
                && parts.iter().enumerate().all(|(i, (key, kind))| {
                    !key.is_empty()
                        && *kind != IndexType::Composite
                        && !parts[..i].iter().any(|(previous, _)| previous == key)
                })
        } else {
            !property.is_empty() && parts.is_empty()
        };
        if edge && !unique {
            return Err("Edge indexes must be UNIQUE".into());
        }
        if !valid || label.is_empty() {
            return Err(
                "Invalid graph index definition (expected 1 to 8 distinct typed properties)".into(),
            );
        }
        Ok(Self {
            label,
            property,
            kind,
            unique,
            edge,
            parts,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum IndexType {
    String,
    Int64,
    Composite,
}

pub use crate::engine::executor::graph::import_database;

#[derive(Debug, Default, Serialize)]
pub struct GraphImportStatistics {
    pub nodes: u64,
    pub edges: u64,
    pub inputs: Vec<GraphImportInput>,
    pub heap_bytes: u64,
    pub indexes: Vec<GraphImportIndex>,
    pub write_seconds: f64,
    pub publish_seconds: f64,
}

#[derive(Debug, Serialize)]
pub struct GraphImportIndex {
    pub name: String,
    pub keys: u64,
    pub estimated_sort_bytes: Option<usize>,
    pub bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct GraphImportInput {
    pub path: std::path::PathBuf,
    pub rows: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Program {
    // SQL atoms are retained in source order for normal protocol parameter binding.
    pub atoms: Vec<Expr>,
    pub clauses: Vec<Clause>,
    pub result: Option<Projection>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Clause {
    For(String, Vec<Expression>),
    Match {
        optional: bool,
        patterns: Vec<Pattern>,
        predicate: Option<Expression>,
    },
    Insert(Vec<Pattern>),
    Set(Vec<Change>),
    Remove(Vec<Change>),
    Delete {
        detach: bool,
        variables: Vec<String>,
    },
    ForJson(String, Expression),
    // Index of a SELECT expression in the SQL visitor's ordinary atom list.
    ForTable(String, usize),
    Merge(Element),
    MergeEdge {
        from: String,
        to: String,
        direction: Direction,
        edge: Element,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Projection {
    pub distinct: bool,
    pub items: Vec<(Expression, String)>,
    pub order: Vec<(Expression, bool)>,
    pub limit: Option<Expression>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Change {
    Property {
        variable: String,
        key: String,
        value: Option<Expression>,
    },
    Label {
        variable: String,
        label: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pattern {
    pub path: Option<String>,
    pub mode: PathMode,
    pub shortest: bool,
    pub start: Element,
    pub steps: Vec<Step>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PathMode {
    Walk,
    Trail,
    Acyclic,
    Ranked {
        constraint: Box<PathMode>,
        count: u8,
        weight: Option<String>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Element {
    pub variable: Option<String>,
    pub labels: Vec<String>,
    pub properties: Vec<(String, Expression)>,
    pub predicate: Option<Expression>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Step {
    pub edge: Element,
    pub direction: Direction,
    pub lower: u8,
    pub upper: u8,
    pub quantified: bool,
    pub node: Element,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum Direction {
    Out,
    In,
    Either,
    Undirected,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Expression {
    Count(Option<Box<Expression>>),
    CountDistinct(Box<Expression>),
    Atom(usize),
    Record(Vec<(String, Expression)>),
    Variable(String),
    Property(String, String),
    ElementId(String),
    HasLabel(String, String),
    PathLength(String),
    Cast(Box<Expression>, Cast),
    Not(Box<Expression>),
    IsNull(Box<Expression>, bool),
    In(Box<Expression>, Vec<Expression>),
    Binary(Box<Expression>, Operator, Box<Expression>),
    Reduce(Reduction, Box<Expression>),
    PathCost(String),
    PathElementId(String, Box<Expression>, bool),
    Coalesce(Vec<Expression>),
    PerInputLimit(Box<Expression>),
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Cast {
    String,
    Int64,
    Float64,
    Boolean,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Operator {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Reduction {
    Min,
    Max,
    Sum,
    Avg,
}

impl Expression {
    pub(crate) fn is_aggregate(&self) -> bool {
        matches!(
            self,
            Self::Count(_) | Self::CountDistinct(_) | Self::Reduce(..)
        )
    }
}

impl Program {
    pub(crate) fn explain_shape(&self) -> String {
        let mut parts = Vec::new();
        for clause in &self.clauses {
            match clause {
                Clause::For(_, values) => parts.push(format!("FOR({})", values.len())),
                Clause::ForJson(..) => parts.push("FOR(JSON)".into()),
                Clause::ForTable(..) => parts.push("FOR(TABLE)".into()),
                Clause::Match {
                    optional, patterns, ..
                } => {
                    for p in patterns {
                        let kind = if *optional { "OPTIONAL" } else { "MATCH" };
                        let start = if !p.start.properties.is_empty() {
                            "property"
                        } else if p.start.labels.is_empty() {
                            "node"
                        } else {
                            "label"
                        };
                        parts.push(format!("{kind}({start})"));
                        for s in &p.steps {
                            let shortest = if p.shortest { "SHORTEST " } else { "" };
                            parts.push(format!(
                                "{shortest}{:?} {:?} {}..{}",
                                p.mode, s.direction, s.lower, s.upper
                            ));
                        }
                    }
                }
                _ => (),
            }
        }
        if let Some(p) = &self.result {
            if p.items.iter().any(|(e, _)| e.is_aggregate()) {
                parts.push("GROUP".into());
            }
            if p.distinct {
                parts.push("DISTINCT".into());
            }
            if !p.order.is_empty() {
                parts.push("ORDER".into());
            }
            if matches!(p.limit, Some(Expression::PerInputLimit(_))) {
                parts.push("LIMIT PER INPUT".into());
            } else if p.limit.is_some() {
                parts.push("LIMIT".into());
            }
        }
        parts.join(" -> ")
    }

    // The executor also requires a visible unique anchor and caps traversal
    // before attempting a read on a shared connection reactor.
    pub(crate) fn may_inline_read(&self) -> bool {
        let [Clause::Match {
            optional: false,
            patterns,
            predicate: None,
        }] = self.clauses.as_slice()
        else {
            return false;
        };
        let [pattern] = patterns.as_slice() else {
            return false;
        };
        let [step] = pattern.steps.as_slice() else {
            return false;
        };
        let [(_, Expression::Atom(_))] = pattern.start.properties.as_slice() else {
            return false;
        };
        let plain = |element: &Element| {
            element.labels.is_empty()
                && element.properties.is_empty()
                && element.predicate.is_none()
        };
        fn scalar(expr: &Expression) -> bool {
            match expr {
                Expression::Atom(_) | Expression::Property(..) | Expression::ElementId(_) => true,
                Expression::Cast(expr, _) => scalar(expr),
                _ => false,
            }
        }
        pattern.mode == PathMode::Walk
            && !pattern.shortest
            && pattern.path.is_none()
            && !pattern.start.labels.is_empty()
            && pattern.start.predicate.is_none()
            && step.upper <= 1
            && step.edge.variable.is_none()
            && plain(&step.edge)
            && plain(&step.node)
            && self.result.as_ref().is_some_and(|projection| {
                projection.items.len() <= 8
                    && projection.order.len() <= 8
                    && projection.items.iter().all(|(expr, _)| scalar(expr))
                    && projection.order.iter().all(|(expr, _)| {
                        scalar(expr)
                            || matches!(expr, Expression::Variable(name)
                            if projection.items.iter().any(|(_, alias)| alias == name))
                    })
                    && projection
                        .limit
                        .as_ref()
                        .is_none_or(|expr| matches!(expr, Expression::Atom(_)))
            })
    }

    pub(crate) fn writes(&self) -> bool {
        self.clauses.iter().any(|clause| {
            !matches!(
                clause,
                Clause::For(..) | Clause::ForJson(..) | Clause::ForTable(..) | Clause::Match { .. }
            )
        })
    }
}

impl Command {
    pub(crate) fn ddl(&self) -> bool {
        matches!(
            self,
            Self::Create { .. }
                | Self::Drop { .. }
                | Self::CreateIndex { .. }
                | Self::DropIndex { .. }
                | Self::CreateProjection { .. }
                | Self::DropProjection { .. }
                | Self::RangeIndex { .. }
        )
    }
    pub(crate) fn writes(&self) -> bool {
        self.ddl() || matches!(self, Self::Program(program) if program.writes())
    }
}
