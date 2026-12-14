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

SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ;
START TRANSACTION READ ONLY;

-- Position is explicit because JSON array aggregation does not guarantee order.
SELECT COALESCE(CAST(JSON_ARRAYAGG(JSON_OBJECT(
    'pos', pos, 'id', doc_id, 'distance', distance)) AS CHAR), '[]')
INTO @seeds
FROM (
  SELECT doc_id, distance, ROW_NUMBER() OVER (ORDER BY distance, doc_id) AS pos
  FROM (
    SELECT doc_id, L2_DISTANCE(embedding, TO_VECTOR('[1,0]')) AS distance
    FROM seed_docs ORDER BY distance, doc_id LIMIT 2
  ) AS nearest
) AS ordered_seeds;

PREPARE expand_seeds FROM '
  SELECT pos, source_id, distance, passage_id, weight FROM (
    SELECT hits.*,
           ROW_NUMBER() OVER (
             PARTITION BY pos ORDER BY weight DESC, passage_id, edge_id
           ) AS rn
    FROM GRAPH_TABLE(seed_knowledge
      FOR s IN JSON(?)
      MATCH (a:Entity {doc_id:s.id})-[e:CITES]->(p:Passage)
      COLUMNS(CAST(s.pos AS INT64) AS pos, CAST(s.id AS INT64) AS source_id,
              CAST(s.distance AS FLOAT64) AS distance,
              CAST(p.doc_id AS INT64) AS passage_id,
              CAST(e.weight AS INT64) AS weight, ELEMENT_ID(e) AS edge_id)
    ) AS hits
  ) AS ranked
  WHERE rn <= ? ORDER BY pos, rn';
SET @per_seed = 1;
EXECUTE expand_seeds USING @seeds, @per_seed;
DEALLOCATE PREPARE expand_seeds;
COMMIT;
