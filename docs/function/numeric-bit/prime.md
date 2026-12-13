# `PRIME`

## Description

Finds a nearby prime, the Nth prime or a prime of a specified bit length. This function is a wodenbase extension.

## Syntax

```sql
PRIME(n [, mode [, algorithm [, rounds]]])
```

## Return Value

Returns a decimal string. The default mode finds the next prime strictly above n. Other modes are `prev`, `nth` and `random`. A previous prime below 2 does not exist, so the result can be NULL. SQL NULL propagates.

## Examples

```sql
SELECT PRIME(10);
```

Result:

```text
11
```

## Notes

See [Prime functions](../../prime-functions.md) for exact input types, algorithms,
probable-prime semantics, resource limits and cancellation.
