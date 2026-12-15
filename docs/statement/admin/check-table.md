# `CHECK TABLE`

## Description

Checks the implemented table definition, LOB and index consistency invariants for the named tables.

## Syntax

```ebnf
<check-table> ::= 'CHECK TABLE' <table-list>
                  { 'QUICK' | 'FAST' | 'MEDIUM' | 'EXTENDED'
                    | 'CHANGED' | 'FOR UPGRADE'
                    | 'LOCAL' | 'NO_WRITE_TO_BINLOG' }
```

## Behavior, Privileges, and Limitations

- Returns `Table`, `Op`, `Msg_type`, and `Msg_text`. A clean table produces a status/OK row. Each detected problem produces an error row, so one table can produce multiple rows.
- Index scans allow concurrent writes and retry when their mutation generation changes. After bounded retries, persistent write pressure produces an explicit error row; retry after writes subside. LOB structure uses bounded page-lock batches, and row/chain checks pin an MVCC snapshot.
- wodenbase is a transactional MVCC engine; tables do not accumulate MyISAM-style repairable corruption. For severe damage, recover with replica rebuilds or PITR.
- `EXTENDED` checks the published definition for missing index columns, nullable primary key columns, index names over 64 characters and incompatible stored RANGE COLUMNS or LIST COLUMNS bounds. A diagnostic identifies the affected key or partition. Compare the original DDL and a verified backup before rebuilding a legacy table. This check cannot reconstruct values lost during an earlier conversion or certify row placement after EXCHANGE WITHOUT VALIDATION.
- `EXTENDED` also regenerates local index entries from a stable heap snapshot. It uses the index definitions, including functional keys, array membership, partial predicates and INCLUDE values. The check compares ordered entries and row identifiers and reports discrepancies such as a missing entry, an extra entry, a duplicate non-NULL unique key or a changed original string. Active global members are checked against the same snapshot. An open write transaction alone does not block this comparison. The check accounts for newer row versions and verifies the retirement of displaced keys against the writer and row identifier. The operation can use temporary files for sorting. It stops at the first content discrepancy and leaves data and statistics unchanged.
- `EXTENDED` also checks public FULLTEXT posting keys, payloads, document counts, total token counts and term document frequencies against an MVCC snapshot of the visible documents. Budget exhaustion can produce an error row. See [full-text diagnostics](../../fulltext-search.md#execution-diagnostics).
- Other options retain the base checks. Trailing LOCAL and NO_WRITE_TO_BINLOG suppress the logical binlog event.

## Privileges, Transaction, and Result Details

Requires SELECT and implicitly commits the caller's earlier DML. Per-table failures are reported in the four-column result; inspect every Msg_type, because a successful protocol result set can contain error rows. CHECK reports inconsistencies without repairing data. See [REPAIR TABLE](repair-table.md) for online rebuilding of FULLTEXT data from a readable heap. Coverage is limited to the checks described above.

## Examples

```sql
CHECK TABLE orders EXTENDED;
CHECK TABLE customer, orders QUICK;
```

## See Also

- [Maintenance and administration index](README.md)
- [Syntax conventions](../syntax-conventions.md)
