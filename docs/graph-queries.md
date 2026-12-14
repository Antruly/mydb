# Property graph queries and operations

Use the MySQL connection and transaction rules in the [graph guide](graph-rag.md).
The SQL examples on this page run in order in a fresh database. Graph writes
require session binary logging to be off. DDL and `ANALYZE GRAPH` require
autocommit outside a transaction.

## Merge by a unique key

```sql
CREATE GRAPH routes ANY PROPERTY GRAPH;
SESSION SET GRAPH routes;
CREATE UNIQUE GRAPH INDEX station_key ON routes NODE LABEL Station
  (network INT64, code STRING);
FOR s IN JSON('[{"code":"A","zone":1},{"code":"B","zone":2},{"code":"C","zone":3}]')
MERGE (n:Station {network:7, code:s.code})
SET n.zone=s.zone
RETURN CAST(n.code AS STRING) AS code ORDER BY code;
SHOW GRAPH INDEXES ON routes;
```

Replaying the batch updates the three existing stations. `MERGE` requires
`SELECT` and `INSERT`, plus `UPDATE` for `SET`. Supply exactly one label and
all properties of a published unique index in any order. Each value must be
non-null and match its declared type. Only list and JSON inputs may precede a
node `MERGE`. The optional `SET` assigns non-key properties. Use explicit replacement
values for retryable requests.

The executor locks the unique key and checks the current committed state
including the transaction's own changes. A write in a repeatable-read
transaction can see a newer value than a prior snapshot read. Contending
writers may receive a lock or changed-row error. Retry the transaction using
the original business key. A bad row rolls back the statement.

A composite index supports equality on the entire tuple. Use inline
properties or a conjunction of simple equalities. Other predicates still
apply to each candidate. A missing or null component excludes the tuple
from uniqueness checks. Strings use UTF-8 byte order with escaped zero bytes
and two-byte terminators. Signed integers occupy eight bytes. The total
encoded key limit is 512 bytes. `SHOW GRAPH INDEXES` returns parallel JSON
arrays as text in `Property` and `Type` for a composite key.

## Merge an edge between bound nodes

```sql
CREATE UNIQUE GRAPH INDEX service_key ON routes EDGE LABEL SERVICE (code STRING);
MATCH (a:Station {network:7,code:'A'}), (b:Station {network:7,code:'B'})
MERGE (a)-[s:SERVICE {code:'local'}]->(b)
SET s.minutes=4 RETURN ELEMENT_ID(s);
SHOW GRAPH EDGE INDEXES ON routes;
```

Repeat the `MATCH ... MERGE` statement to update the same edge. The key includes
the label, directed or undirected kind, both endpoints and the typed properties.
Reversing a directed edge creates a separate scope. An undirected edge has the
same key in either order. Distinct service codes permit parallel edges.
The property portion is limited to 495 encoded bytes, leaving 17 bytes for
the kind and endpoints. Null or incomplete keys remain outside the constraint
on ordinary writes. `MERGE` requires every component and rejects nulls.

Bind both endpoints using mandatory `MATCH`. A missing endpoint produces no
match. Use one directed or undirected step with one label. An optional
`SET` can change other properties of the merged edge. Index creation checks
existing edges and replays concurrent changes before publication. Property
and label changes, explicit edge deletion and `DETACH DELETE` maintain the
constraint in the same transaction. Use `DROP GRAPH INDEX service_key ON routes`
to remove it. Create edge constraints after offline import.

## Rank bounded paths

```sql
MATCH (a:Station {network:7, code:'A'}),
      (b:Station {network:7, code:'B'}),
      (c:Station {network:7, code:'C'})
INSERT (a)-[:LINK {minutes:8}]->(c),
       (a)-[:LINK {minutes:2}]->(b),
       (b)-[:LINK {minutes:3}]->(c);

MATCH p = CHEAPEST 2 BY minutes ACYCLIC
  (:Station {network:7, code:'A'})-[:LINK]->{1,3}(:Station {code:'C'})
RETURN CAST(PATH_COST(p) AS INT64) AS minutes, PATH_LENGTH(p) AS hops
ORDER BY minutes, hops;

MATCH p = SHORTEST 2 TRAIL
  (:Station {network:7, code:'A'})-[:LINK]->{1,3}(:Station {code:'C'})
RETURN PATH_LENGTH(p) AS hops ORDER BY hops;
```

The cheapest route costs 5 minutes in two hops. The direct route costs 8
minutes. `SHORTEST 2` puts the one-hop route first. Use `ANY CHEAPEST BY minutes`
for a single minimum-cost path per start and end node. Specify `WALK`
(default), `TRAIL` or `ACYCLIC` to control repetitions. Parallel edges are
distinct choices. The priority queue orders ties by hop count and discovery
order. Add a final `ORDER BY` for presentation. An inline predicate limits
candidates. A trailing `WHERE` can remove a selected path without backfilling
its rank.

For a reachability set, project only distinct endpoint IDs. In the example,
`MATCH (:Station {network:7, code:'A'})-[:LINK]->{1,3}(n) RETURN DISTINCT ELEMENT_ID(n)`
returns the IDs of B and C once each. Eligible walks can eliminate duplicate
endpoints before reading their properties.

For multiple steps add the explicit `PATH` keyword after the repetition mode.

```sql
MATCH p = CHEAPEST 2 BY minutes ACYCLIC PATH
  (:Station {code:'A'})-[:LINK]->{0,1}(via)-[:LINK]->(:Station {code:'C'})
RETURN PATH_NODE_ID(p,0) AS origin, PATH_EDGE_ID(p,-1) AS final_edge,
       CAST(PATH_COST(p) AS INT64) AS minutes ORDER BY minutes;
```

Both routes qualify. Each segment has its own lower and upper bounds.
Repetition checks, costs and ranking span the entire path. Segmented ranking
enumerates eligible prefixes and can require more memory than a single step.
The two ID functions return strings using zero-based positions. Negative
positions count from the end. An absent path, null position or out-of-range
position produces SQL NULL. A zero-hop path contains one node and no edges.

The sum of upper bounds is at most 16 hops. The literal rank count ranges
from 1 through 64. Every matching edge examined by a
weighted expansion needs a finite, nonnegative numeric property. Missing,
null, invalid and overflowing costs raise errors. Integer sums use checked
unsigned 64-bit addition. A floating weight switches the sum to double
precision. `PATH_COST` returns a JSON number, the hop count for unweighted
paths and zero for an empty path. Cast it for a typed SQL result. Traversals
remain subject to query memory and edge examination limits.

## Index an edge range

```sql
CREATE GRAPH RANGE INDEX ON routes EDGE OUT (minutes);
CREATE GRAPH RANGE INDEX ON routes EDGE IN (minutes);
SHOW GRAPH RANGE INDEXES ON routes;
MATCH (:Station {network:7, code:'A'})-[e:LINK WHERE e.minutes>4]->(n:Station)
RETURN CAST(n.code AS STRING) AS destination;
DROP GRAPH RANGE INDEX ON routes EDGE IN (minutes);
```

Each direction and property pair identifies one sparse numeric B-tree.
`INDEX` privilege is required. Builds use the online index builder. The
reader uses eligible published indexes for directed, labeled range probes
and checks the original property, edge label and visibility in its own
snapshot. An older snapshot can fall back to adjacency traversal. Dropping
the range preserves the edges and the opposite direction.

## Use SQL rows as traversal seeds

```sql
CREATE TABLE requests (pos INT PRIMARY KEY, station VARCHAR(8));
INSERT INTO requests VALUES (1,'A'), (2,'B'), (3,'A');
SELECT pos, destination FROM GRAPH_TABLE(routes
  FOR s IN TABLE (SELECT pos, station FROM requests ORDER BY pos LIMIT 3)
  MATCH (:Station {network:7, code:s.station})-[:LINK]->(n:Station)
  COLUMNS(CAST(s.pos AS INT64) AS pos, CAST(n.code AS STRING) AS destination)
) AS g ORDER BY pos, destination;
```

The result is B and C for request 1, C for request 2, and B and C for
request 3. Repeated inputs stay distinct. `FOR ... IN TABLE` must be the
first clause inside a read-only `GRAPH_TABLE`. Its independent `SELECT`
runs once per scan in the outer statement's read view. Use explicit,
uniquely named scalar columns and alias computed expressions. Null values
are preserved. Empty input produces no bindings. The seed source is
materialized under the query budget. Limit it early for expensive searches.
Outer references, locking reads, nested graph scans, historical table reads,
`SQL_CALC_FOUND_ROWS` and wildcard columns are unsupported.

Column references use the exact projected name, even for an empty seed set.
An unknown fixed field is an error. Dynamic JSON records still yield null for
a missing field. Integer and finite floating values become numbers. Exact
decimals and temporal values become text, preserving decimal scale and using
UTC for timestamps. Byte strings require valid UTF-8. Spatial values, vectors
and nested JSON values are unsupported.

```sql
SELECT pos, destination FROM GRAPH_TABLE(routes
  FOR s IN TABLE (SELECT pos, station FROM requests ORDER BY pos LIMIT 3)
  MATCH (:Station {network:7, code:s.station})-[:LINK]->(n:Station)
  RETURN CAST(s.pos AS INT64) AS pos, CAST(n.code AS STRING) AS destination
  ORDER BY destination LIMIT 1 PER INPUT
) AS g ORDER BY pos;
```

This returns B, C and B in request order. `LIMIT k PER INPUT` partitions by
the position of each input, including repeated values. Use exactly one leading
list, JSON or TABLE input followed by matching clauses and an ordered return
without grouping or DISTINCT. Use secondary sort keys to resolve ties.
Candidates for one input may need to be materialized under the query budget.
The SQL window form remains available for offsets and other partitions.

The caller needs read access to the graph and every seed relation. Bind
parameter markers in textual order, including any inside the seed query.
The [vector search example](../examples/graph-rag/table-seeds.sql) uses
a window function to choose a separate top passage for each retrieved document.

## Measure a graph scan

```sql
ANALYZE GRAPH routes;
EXPLAIN ANALYZE FORMAT=TREE
SELECT code FROM GRAPH_TABLE(routes
  MATCH (:Station {network:7, code:'A'})-[:LINK]->(n:Station)
  COLUMNS(CAST(n.code AS STRING) AS code)
) AS g;
```

`ANALYZE GRAPH` requires `SELECT` and `INDEX`. It scans the visible graph and
returns a JSON summary. Each node label and the overall population have
counts of non-null values, distinct values, maximum frequency, and degree
histograms for incoming, outgoing, undirected and either-direction traversals.
The `edge_labels` field retains up to 128 labels per population with counts
in outgoing, incoming, undirected and either-direction order. Multi-label
edges contribute once to each applicable label and once to the total.
Buckets cover 0, 1, 2–3, 4–7 and successively doubled intervals through
32768 and above. Analysis uses the query memory and traversal budgets.
For literal equality estimates the planner retains up to eight frequent
value fingerprints per property and averages the remaining population.
Successful results are cached per database, graph and generation. Writes can
make estimates stale. Rerun after bulk changes. Restart or cache eviction
restores the planner's default estimates. The statistics affect costing only.

Use `EXPLAIN ANALYZE FORMAT=JSON` for `graph_runtime` counters. They include
seed and output rows, property probes, cache and projection hits, overlay
batches, edges examined, filter seeks and fallbacks, memory reservations and
the query peak observed during materialization. Instrumented expansions
report input and output counts by step and local depth. Some specialized
shortcuts report only aggregate work. `algorithms` records selected execution
paths. `row_goal` is the requested SQL limit including offset. Check
`bounded_scans` to see whether early termination was enabled. At most eight
index names, 16 algorithms and 64 hop entries are retained. Check
`truncated` before relying on these lists.

`SHOW GRAPH RETIREMENTS ON routes` requires `SELECT` and `INDEX`. It returns
one row per queued retirement, including the retirement and oldest active
snapshot SCNs, completed batch count, retry count and pending error code.
A worker may temporarily remove a job while processing it. Counters are local
to the current process. `WAITING_FOR_SNAPSHOT` protects past readers.

## Copy a logical graph

Install `mysql-connector-python` for export and restore. Local connections
use `MYSQL_USER` and `MYSQL_PASSWORD`, both defaulting to `root`. Verification
runs offline using the Python standard library. Run from the repository root
with a new file path and a fresh target graph.

```bash
mkdir -p /tmp/mydb/routes-copy
python3 scripts/graph_snapshot.py export /tmp/mydb/routes-copy/routes.json --port 4837 --graph routes
python3 scripts/graph_snapshot.py verify /tmp/mydb/routes-copy/routes.json
python3 scripts/graph_snapshot.py restore /tmp/mydb/routes-copy/routes.json --port 4837 --graph routes_copy
```

Export reads a repeatable-read snapshot. Logical archive version 2 stores nodes,
labels, scalar properties, edge endpoints and direction, separate node and edge
index definitions, ranges and projections with counts and a SHA-256 checksum.
The tool requires archive version 2. Re-export a version 1 source before use. Parallel edges and
self-loops survive the copy. Restore assigns new element IDs and uses a
source-to-target ID map. Compare graphs by business keys. The tool rejects
existing output files, existing target graphs, unknown versions and damaged
archives. The default file limit is 64 MiB. Both the client and server must
be able to materialize the data. Use `--max-mib` for a different file limit.

Graph creation and each index definition commit separately. If a later step
fails, the newly created graph and earlier definitions can remain. Node and
edge insertion uses one transaction. The archive contains application data
in plaintext. It provides a single logical copy and carries no WAL positions,
users, grants or subsequent changes.
