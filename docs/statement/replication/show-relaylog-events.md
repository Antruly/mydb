# `SHOW RELAYLOG EVENTS`

## Description

Shows the event frames of a specified channel's relay log.

## Syntax

```ebnf
<show-relaylog-events> ::= 'SHOW RELAYLOG EVENTS'
                           [ 'IN' <string-literal> ]
                           [ 'FROM' <unsigned-integer> ]
                           [ 'LIMIT' ( <row-count> | <offset> ',' <row-count> ) ]
                           [ 'FOR CHANNEL' <string-literal> ]
```

## Behavior, Prerequisites, and Limitations

- `Pos` and `End_log_pos` are byte offsets within local binary frames. A frame includes the source position, version and CRCs for the header and payload. Adjacent rows can reference decoding metadata within a transaction. Recovery rejects complete corrupt frames and invalid applied offsets. It discards an incomplete tail only after locating the applied boundary.
- Returns a compatible empty result when the manager is not initialized.

## Relay backlog

The wodenbase extension `SHOW RELAYLOG STATUS [FOR CHANNEL 'name']` returns one row per selected channel. An empty name selects the default channel. It uses the same REPLICATION CLIENT privilege. It leaves the MySQL `SHOW REPLICA STATUS` columns unchanged.

| Field | Meaning |
| --- | --- |
| `Channel_name` | Configured channel name. |
| `Received_bytes` | Retained relay segment bytes plus the current writer buffer. This can include an unfinished transaction. |
| `Durable_bytes` | Last synchronized complete relay boundary. |
| `Applied_bytes` | SQL thread's applied boundary in the same file. |
| `Pending_bytes` | Durable bytes minus applied bytes, including rotation markers. |
| `Pending_transactions` | Pending commit, standalone DDL and XA boundaries. Rotation markers are excluded. A transactional CTAS counts once at commit. |
| `Oldest_pending_seconds` | Age of the next pending transaction by source timestamp. NULL when empty or the timestamp is unknown. |
| `Connection_compression` | Negotiated packet algorithm on the live IO connection, otherwise NULL. |
| `Relay_segments` | Retained file count, including the active segment. |
| `Reclaimed_bytes` | Absolute offset of the first retained segment since channel reset. |
| `Apply_workers` | Configured maximum number of apply workers for the channel. |
| `Parallel_waves` | Groups admitted to concurrent row execution in this runtime. |
| `Parallel_transactions` | Successfully committed transactions in those groups. |
| `Max_parallel_width` | Largest group admitted in this runtime. |

Offsets describe the retained logical stream and can decrease after reclamation or reset. Durability and backlog fields are NULL while a nonempty file awaits recovery. The command scans and checks the durable, unapplied window on demand. Cost scales with backlog. A change of relay generation during the scan requires a retry. Use [SHOW REPLICA STATUS](show-replica-status.md) for frequent sampling.

## Privileges, Results, and Operational Details

Requires REPLICATION CLIENT. Obtain the relay filename from `SHOW REPLICA STATUS`. The logical `.relay.jsonl` filename spans the retained physical segments. A scan pins its starting range while IO can append to later files. File contents use the binary format described in [Storage format versions](../../storage-format-versions.md). `FOR CHANNEL` selects the relay owner. Use recorded frame boundaries when paginating.

## Examples

```sql
SHOW RELAYLOG STATUS FOR CHANNEL 'main';
SHOW RELAYLOG EVENTS IN 'main.relay.jsonl'
FROM 0 LIMIT 100 FOR CHANNEL 'main';
```

## See Also

- [Replication and binlog index](README.md)
- [Native replication deployment](../../native-replication.md)
- [Syntax conventions](../syntax-conventions.md)
