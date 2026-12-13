# `FT_HIGHLIGHT`

## Description

Highlights query terms in the original text and escapes HTML special characters.

## Syntax

```sql
FT_HIGHLIGHT(column, query [, context])
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `column` | Yes | Indexed text column | Source text |
| `query` | Yes | String | Natural-language query in the index tokenizer |
| `context` | No | Non-negative integer | Characters to keep on each side of the first hit |

## Return Value

Returns a string with `<mark>` tags around matching spans. SQL NULL input returns SQL NULL.

## Examples

```sql
CREATE TABLE articles (
  id INT PRIMARY KEY, title TEXT, body TEXT,
  FULLTEXT ft (title, body)
);
INSERT INTO articles VALUES (1,'Rust','Rust <guide>'),(2,'Other',NULL);
SELECT FT_HIGHLIGHT(body,'rust') FROM articles WHERE id=1;
```

The query returns

```text
<mark>Rust</mark> &lt;guide&gt;
```

## Notes

Overlapping and adjacent hits merge. A context limit truncates the string with an ellipsis and shows the initial characters if no term matches. Without a limit the function returns the full escaped text.

## Related Functions

[`BM25F`](bm25f.md), [`FT_EXPLAIN`](ft_explain.md), [`FT_TOKENS`](ft_tokens.md), [`FT_TOKEN_TRACE`](ft_token_trace.md), [Full-text search](../../fulltext-search.md).
