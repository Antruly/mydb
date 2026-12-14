# `FT_EXPLAIN`

## Description

Breaks down one row’s natural-language MATCH score.

## Syntax

```sql
FT_EXPLAIN(column [, column ...], query)
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `column` | Yes | Indexed text column | Use all columns of the FULLTEXT index in order |
| `query` | Yes | String | Natural-language query in the index tokenizer |

## Return Value

Returns a JSON object with the index name, corpus size, length, average length, BM25 parameters, score and per-term contributions. A NULL query returns SQL NULL.

## Examples

```sql
CREATE TABLE articles (
  id INT PRIMARY KEY, title TEXT, body TEXT,
  FULLTEXT ft (title, body)
);
INSERT INTO articles VALUES (1,'Rust','Rust <guide>'),(2,'Other',NULL);
SELECT JSON_EXTRACT(FT_EXPLAIN(title,body,'rust'),'$.terms[0].tf')
FROM articles WHERE id=1;
```

The query returns

```text
2
```

## Notes

Repeated query terms contribute once. The object explains unweighted BM25. WHERE filters select rows without changing the corpus. Use one base table and a consistent read without row security.

## Related Functions

[`BM25F`](bm25f.md), [`FT_HIGHLIGHT`](ft_highlight.md), [`FT_TOKENS`](ft_tokens.md), [`FT_TOKEN_TRACE`](ft_token_trace.md), [Full-text search](../../fulltext-search.md).
