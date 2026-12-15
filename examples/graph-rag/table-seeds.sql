-- Run in a fresh database. Rank two vector seeds and take one passage per seed.
CREATE TABLE seed_docs (
    doc_id INT PRIMARY KEY,
    embedding VECTOR(2) NOT NULL
);
INSERT INTO seed_docs VALUES
  (1, TO_VECTOR('[1,0]')), (2, TO_VECTOR('[0,1]')), (3, TO_VECTOR('[0,2]'));
CREATE GRAPH seed_knowledge ANY PROPERTY GRAPH;
SESSION SET GRAPH seed_knowledge;
CREATE UNIQUE GRAPH INDEX entity_id ON seed_knowledge NODE LABEL Entity (doc_id INT64);
INSERT (a:Entity {doc_id:1}), (b:Entity {doc_id:2}),
       (x:Passage {doc_id:10}), (y:Passage {doc_id:11}),
       (a)-[:CITES {weight:4}]->(x), (a)-[:CITES {weight:9}]->(y),
       (b)-[:CITES {weight:7}]->(x);

-- Evaluate the seed SELECT once in the graph scan's statement snapshot.
SELECT source_id, distance, passage_id, weight
FROM (
    SELECT hits.*,
           ROW_NUMBER() OVER (
               PARTITION BY source_id ORDER BY weight DESC, passage_id, edge_id
           ) AS rn
    FROM GRAPH_TABLE(seed_knowledge
        FOR s IN TABLE (
            SELECT doc_id, L2_DISTANCE(embedding, TO_VECTOR('[1,0]')) AS distance
            FROM seed_docs ORDER BY distance, doc_id LIMIT 2
        )
        MATCH (a:Entity {doc_id:s.doc_id})-[e:CITES]->(p:Passage)
        COLUMNS(CAST(s.doc_id AS INT64) AS source_id,
                CAST(s.distance AS FLOAT64) AS distance,
                CAST(p.doc_id AS INT64) AS passage_id,
                CAST(e.weight AS INT64) AS weight,
                ELEMENT_ID(e) AS edge_id)
    ) AS hits
) AS ranked
WHERE rn = 1 ORDER BY distance, source_id;
