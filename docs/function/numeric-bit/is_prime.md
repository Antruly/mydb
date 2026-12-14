# `IS_PRIME`

## Description

Checks whether an integer is prime. This function is a wodenbase extension.

## Syntax

```sql
IS_PRIME(n [, algorithm [, rounds]])
```

## Return Value

Returns 0 for a composite or an integer below 2, 1 for a probable prime and 2 for a proven prime. Use a comparison with 2 when a proof is required. SQL NULL propagates.

## Examples

```sql
SELECT IS_PRIME(97);
```

Result:

```text
2
```

## Notes

See [Prime functions](../../prime-functions.md) for exact input types, algorithms,
probable-prime semantics, resource limits and cancellation.
