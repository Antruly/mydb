# `PRIME_FACTORS`

## Description

Lists the prime factors of a positive integer. This function is a wodenbase extension.

## Syntax

```sql
PRIME_FACTORS(n [, algorithm])
```

## Return Value

Returns a comma-separated string in numeric order, repeating factors according to their multiplicity. Input 1 returns the empty string. SQL NULL propagates.

## Examples

```sql
SELECT PRIME_FACTORS(84);
```

Result:

```text
2,2,3,7
```

## Notes

See [Prime functions](../../prime-functions.md) for exact input types, algorithms,
probable-prime semantics, resource limits and cancellation.
