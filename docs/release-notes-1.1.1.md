# wodenbase 1.1.1

Released on December 15, 2026. See the
[official release](https://github.com/yzsind/wodenbase/releases/tag/v1.1.1)
for downloads. The release tag identifies source commit `83f10353`.

These notes cover changes after [v1.1.0](release-notes-1.1.0.md) through
source commit `daac2c09`. The MySQL compatibility baseline remains **8.0.46**.

This release adds MySQL collations, extends unique indexes and DDL previews,
and improves view restores, point-in-time recovery and monitoring. MySQL
replicas can now retry transient row transaction failures. Before upgrading,
review the [new defaults and rollback considerations](#moving-from-110-to-111).

## Downloads

| Platform | GitHub | China download acceleration |
| --- | --- | --- |
| macOS Apple Silicon | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.1.1/wodenbase-1.1.1-macos-arm64.tar.gz) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.1.1/wodenbase-1.1.1-macos-arm64.tar.gz) |
| Linux x86_64 (glibc 2.17+) | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.1.1/wodenbase-1.1.1-linux-x86_64.tar.gz) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.1.1/wodenbase-1.1.1-linux-x86_64.tar.gz) |
| Linux ARM64 (glibc 2.17+) | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.1.1/wodenbase-1.1.1-linux-arm64.tar.gz) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.1.1/wodenbase-1.1.1-linux-arm64.tar.gz) |
| Windows x64 | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.1.1/wodenbase-1.1.1-windows-x86_64.zip) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.1.1/wodenbase-1.1.1-windows-x86_64.zip) |
| Build information | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.1.1/wodenbase-1.1.1-build-info.json) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.1.1/wodenbase-1.1.1-build-info.json) |
| SHA-256 checksums | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.1.1/SHA256SUMS) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.1.1/SHA256SUMS) |

Verify the selected archive against `SHA256SUMS` before extracting it.

## MySQL applications and imports

- [Character sets and collations](character-sets.md) now include
  `utf8mb4_0900_as_cs` for accent- and case-sensitive comparisons and base
  `*_unicode_520_ci` collations, including `utf8mb4_unicode_520_ci` for
  WordPress. Existing collation keys stay unchanged.
- Quoted SQL literals preserve raw bytes when written to binary columns.
  Invalid client text still produces warning 1300 and strict text assignments
  reject invalid data. This lets PyMySQL and mysqlclient store BLOBs with
  their default settings.
- `LOCATE`, `INSTR` and `POSITION` use the searched string's collation and
  compare windows of the search term's encoded byte length. Nested queries
  resolve bare `ORDER BY` names against their own output columns first,
  including columns projected by `table.*`.
- View restores preserve column ownership in joins and handle projection
  aliases that shadow source columns. `SHOW CREATE VIEW` and
  `information_schema.VIEWS` render common definitions from the stored query,
  including views created by earlier versions. Complex definitions can
  still produce different checksums.
- For new mydumper exports, use `--table-engine-for-view-dependency=InnoDB`.
  For eligible existing dumps, the [view preparation tool](../scripts/prepare_mydumper_views.py)
  changes only dependency placeholders in a separate copy. Keep strict
  checksum verification enabled. See [view restore instructions](mysql80-compatibility.md#view-dependencies-in-mydumper-dumps).
- A new [JDBC example](../examples/java/JdbcGraphDemo.java) demonstrates
  graph operations through the MySQL client protocol.

## Table definitions and indexes

- [Unique B-tree indexes](statement/ddl/create-index.md) can store
  `INCLUDE` columns without adding them to the uniqueness check. A unique
  multi-valued index checks distinct non-NULL keys across rows and counts
  repeated array elements within a row once. Multi-valued indexes cannot
  carry `INCLUDE` columns.
- Persistent partitioned [CREATE TABLE ... AS SELECT](statement/ddl/create-table-as-select.md)
  supports `GLOBAL` indexes. A global unique key checks all partitions during
  the load. Direct column projections can inherit default expressions.
- [EXPLAIN FORMAT=JSON ALTER TABLE](statement/ddl/alter-table.md#previewing-an-alter)
  shows the plan reason, build and publication locks, source partition
  counts and an estimated heap size for whole-table copies. The preview
  does not scan rows or validate existing data.
- A `VARCHAR` or `VARBINARY` column used by a functional index can widen
  without rebuilding the table when its encoding and column attributes stay
  compatible and the functional key keeps its type, collation and nullability.
- Session temporary tables support `ALTER TABLE ... FORCE` and
  `CONVERT TO CHARACTER SET` through a private copy. Both generations count
  toward the storage limit. A conversion that creates duplicate unique keys
  leaves the original rows and collation intact.
- `ALTER TABLE`, `CREATE INDEX`, `DROP INDEX` and `TRUNCATE` on temporary
  tables implicitly commit preceding DML. A later execution error, such as
  an unsupported build algorithm, can leave those writes committed.
- [CHECK TABLE ... EXTENDED](statement/admin/check-table.md) detects missing
  index columns, nullable primary key columns, overlong index names and
  incompatible stored partition bounds. Inspect each result row for errors.

## Query execution and Zone Maps

- Eligible signed integer predicates run in batches with checked arithmetic.
  Ordered range joins can skip impossible pairs before fetching payloads.
  The executor retains the full join condition and preserves duplicates.
- [Zone Maps](zone-maps.md) track physical column identity across a drop and
  re-add of the same name. Pruning preserves NULL behavior, warnings and
  errors. Exact bounds cover wide DECIMAL values and eligible `NOT BETWEEN`
  and `NOT IN` filters. Runtime join filters can use multiple key columns.
- Planning limits sampling across partition heaps. `WB_ZONE_MAPS.COVERAGE_REASON`
  explains gaps in coverage. The [repair helper](zone-maps.md#preview-and-batch-repair)
  previews affected ranges by default and starts paced repairs with `--apply`.

## Replication and recovery

- Serial and parallel MySQL appliers can [retry row transactions](statement/replication/start-replica.md#transaction-retries)
  after deadlocks (1213) or lock wait timeouts (1205). The applier rolls
  back and rereads the transaction from the relay log. Parallel workers
  preserve source commit order. DDL, XA decisions and commit or durability
  failures remain outside automatic retry. ROW/FULL is still required.
- A new [native replica](native-replication.md) can see online indexes
  covered by the base backup snapshot even if the source stays idle.
  During vector maintenance, affected replica queries scan visible rows
  exactly so catalog replay can proceed.
- An active [WAL archive](backup-and-recovery.md) checks both the repository
  address and UUID. A missing or replaced repository blocks a full backup
  to that address. Restore access to the original repository before retrying.
  If a source file disappears during live capture, the server makes up to
  three attempts to inventory the files.
- Time-based preflight, restore and export validate WAL through the first
  confirmed range or time fence covering the target. Repository-wide
  `verify` still checks later ranges. Restore accepts a read-only local
  repository. A dry run reports unresolved XA branches at the target and
  checks known spool limits. Include `--resume` when planning a resumable restore.
- On Unix, [binlog startup checks](configuration.md) fingerprint retained
  binlog and WAL contents to detect same-size changes within a filesystem
  timestamp interval. Startup I/O grows with the amount of retained history.

## Monitoring and platform fixes

- [Performance Schema](performance-schema.md) reports statement work, table
  and index I/O, file activity and replica worker state. Prepared statements
  account for cursor fetches. File-based slow logs use timestamps with a
  time-zone offset and numeric durations in seconds.
- The [Prometheus and PMM guide](monitoring-pmm.md) includes a PMM 3.11.0
  profile, eleven native Grafana panels and checks for Query Analytics.
  [SHOW STATUS](show-status.md) explains the scope of native counters exposed
  under MySQL names.
- Windows fixes cover online index rebuilds, COPY publication and connection
  resets. When an open file blocks removal of an unpublished index, the
  server records the pending cleanup for later retry. Temporary table
  operations also invalidate stale index handles on Linux.

## Moving from 1.1.0 to 1.1.1

The [recorded format versions](storage-format-versions.md) are unchanged
from 1.1.0, including catalog 80, WAL 45 and native replication protocol 5.
For earlier versions, follow [changing versions](changing-versions.md).

1. Finish pending DDL and recovery on 1.1.0. Take and verify a full backup,
   retain the original binary, configuration and keys, and stop cleanly.
   Rehearse the upgrade on a separate copy before switching writers.
2. Review [resource settings](configuration-resources.md).
   `innodb_buffer_pool_size` now resizes the native pool in multiples of
   16 KiB. InnoDB-only settings such as `innodb_redo_log_capacity` are
   unsupported. Check startup logs for rejected overrides and remove
   obsolete ones with `RESET PERSIST IF EXISTS variable_name`.
3. Review MySQL channels. New channels default to a [60-second reconnect interval](statement/replication/change-replication-source.md#source-options),
   up from one second. Existing channels keep their saved interval.
   Independently, `replica_transaction_retries` defaults to **10 retries**
   after the initial attempt. Set it to `0` to stop on the first error.
4. Check `SELECT VERSION()`, representative queries, replica progress and
   backup status. Review substring searches and view checksums before
   cutover. Keep the original stopped instance for rollback. A 1.1.0 binary
   rejects the new collations, so moving affected tables back requires
   logical transfer with supported collations. Reconcile any writes made
   after cutover before returning to the original instance.

## Distribution

All four platform packages use profile-guided optimization (PGO) for the server,
CLI, backup launcher and their Rust dependencies. Builds use Rust 1.95.0 and
the release profile, with a separate training pass on an isolated SQL workload.
Each archive contains the server, CLI, backup launcher and license materials
in one top-level directory. Linux packages include the systemd installer.

Linux x86_64 and ARM64 packages are built on the designated Ubuntu x86_64
build server for glibc 2.17 or newer. ARM64 runtime validation uses user-mode
emulation. macOS Apple Silicon and Windows x64 packages are built and checked
on their native platforms. Build information records source identity, compiler
flags, PGO profiles, archive contents and validation results. GitHub and the
OSS China download links serve identical files.
