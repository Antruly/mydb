# `BM25F`

## Description

Scores a document with separate field weights and length normalization.

## Syntax

```sql
BM25F(query, field, weight, field, weight [, field, weight ...])
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `query` | Yes | String | Natural-language query in the index tokenizer |
| `field` | Yes | Indexed text column | At least two fields matching a composite FULLTEXT index in order |
| `weight` | Yes | Numeric | Finite non-negative value for the preceding column, with at least one positive weight |

## Return Value

Returns a DOUBLE score. A NULL field contributes zero tokens. A NULL query or weight returns SQL NULL.

## Examples

```sql
CREATE TABLE articles (
  id INT PRIMARY KEY, title TEXT, body TEXT,
  FULLTEXT ft (title, body)
);
INSERT INTO articles VALUES (1,'Rust','Rust <guide>'),(2,'Other',NULL);
SELECT id FROM articles ORDER BY BM25F('rust',title,2,body,1) DESC, id LIMIT 1;
```

The query returns

```text
1
```

## Notes

The score combines normalized term frequencies before applying saturation. Document frequency counts each matching document once. Field averages use the selected partitions of one base table. Use a consistent read without row security. See the scoring formula and corpus scan costs in the full-text guide.

## Related Functions

[`FT_EXPLAIN`](ft_explain.md), [`FT_HIGHLIGHT`](ft_highlight.md), [`FT_TOKENS`](ft_tokens.md), [`FT_TOKEN_TRACE`](ft_token_trace.md), [Full-text search](../../fulltext-search.md).
