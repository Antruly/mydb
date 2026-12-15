# Monitoring with Prometheus and PMM

wodenbase can be monitored through the MySQL protocol using `mysqld_exporter`
and Percona Monitoring and Management (PMM). The reference profile uses PMM
Server/Client **3.11.0** on Linux x86-64. It includes server configuration,
native Grafana panels, user-summary custom queries, and live acceptance checks.
It does not require changes to database files or transaction semantics.

PMM collects MySQL metrics into VictoriaMetrics and displays them in Grafana;
Query Analytics (QAN) ingests completed statements separately. A healthy exporter
does not by itself establish that QAN or every panel works. For standalone
Prometheus, point a MySQL exporter at the database and configure Prometheus to
scrape that exporter. The profile below uses the exporter shipped with PMM,
including its custom-query support; its flags are not interchangeable with every
upstream exporter version. See [Performance Schema](performance-schema.md) and
[SHOW STATUS](show-status.md) for the meanings of native observations.

## Files and prerequisites

The maintained assets are in [examples/monitoring/pmm](../examples/monitoring/pmm):

| File | Purpose |
| --- | --- |
| [compose.yml](../examples/monitoring/pmm/compose.yml) | Isolated PMM Server with a persistent `/srv` volume and loopback HTTPS |
| [version.json](../examples/monitoring/pmm/version.json) | Tested version and official AMD64 offline archive checksum |
| [wodenbase-native.json](../examples/monitoring/pmm/wodenbase-native.json) | Eleven native Grafana panels with a selectable Prometheus datasource |
| [wodenbase-users.yml](../examples/monitoring/pmm/wodenbase-users.yml) | Real foreground user observations from `sys.x$user_summary` |
| [service.example.json](../examples/monitoring/pmm/service.example.json) | PMM registration template, with a database password file |

Use Python 3.12+, Docker Compose v2 or Podman, a PMM Client matching the server,
and a running disposable database for workload acceptance. Read-only health and
provisioning commands use Python's standard library; workload verification also
uses PyMySQL from [scripts/requirements.txt](../scripts/requirements.txt).
The example server limit is 4 CPU and 8 GiB RAM, with 512 MiB shared memory;
size the persistent volume and retention for the intended workload. See
[Percona installation requirements](https://docs.percona.com/percona-monitoring-and-management/3/install-pmm/install-pmm-server/prerequisites.html).

All commands below run from the repository root. Keep generated credentials,
data and reports outside the checkout. The examples use `/tmp/mydb/pmm`; select
persistent private paths for a deployment that must survive host cleanup.

## Start PMM Server

Generate a random initial administrator password and a private environment file:

```bash
python3 scripts/pmm_monitoring.py prepare --directory /tmp/mydb/pmm/server
export PMM_SERVER_ENV_FILE=/tmp/mydb/pmm/server/server.env
export PMM_PORT=8443
docker compose -p wodenbase-pmm -f examples/monitoring/pmm/compose.yml up -d
```

The server listens on `127.0.0.1:8443`. Open `https://localhost:8443/` and log in
as `admin` using `/tmp/mydb/pmm/server/admin-password`. The files have mode 0600;
`prepare` refuses to replace existing credentials. The reference profile disables
telemetry and automatic update checks and pins an explicit image version. It
does not configure external access, production certificates, or host boot policy.
Use trusted certificates and a reachable hostname for remote clients. For a
remote loopback deployment, use an SSH forward for the UI.

If Docker Hub is unavailable, use the
[official offline installation procedure](https://docs.percona.com/percona-monitoring-and-management/3/install-pmm/install-pmm-server/deployment-options/docker/isolated_hosts.html):

```bash
mkdir -p /tmp/mydb/pmm/images
curl -fL --retry 3 --continue-at - \
  -o /tmp/mydb/pmm/images/pmm-server-3.11.0.docker \
  https://downloads.percona.com/downloads/pmm3/3.11.0/docker/pmm-server-3.11.0.docker
python3 scripts/pmm_monitoring.py verify-image \
  --archive /tmp/mydb/pmm/images/pmm-server-3.11.0.docker
docker load -i /tmp/mydb/pmm/images/pmm-server-3.11.0.docker
docker compose -p wodenbase-pmm -f examples/monitoring/pmm/compose.yml up -d --pull never
```

The verifier compares the entire archive with the reviewed official SHA-256 in
`version.json`. Transfer the archive to an offline host before loading it. For
Podman, use `podman load` and the equivalent container:

```bash
podman volume create wodenbase-pmm-data
podman run -d --name wodenbase-pmm --restart unless-stopped \
  --cpus=4 --memory=8g --shm-size=512m \
  -p 127.0.0.1:8443:8443 --env-file "$PMM_SERVER_ENV_FILE" \
  -v wodenbase-pmm-data:/srv docker.io/percona/pmm-server:3.11.0
```

Named volumes retain metrics and QAN across container replacement. Stop only the
container/project created for this deployment. Do not remove its volume as part
of a routine restart. When upgrading, review Percona's upgrade instructions,
back up `/srv`, update the version/checksum together, and repeat live acceptance.

## Configure the database and client

Install the matching [official PMM Client](https://docs.percona.com/percona-monitoring-and-management/3/install-pmm/install-pmm-client/binary_package.html)
using its documented package or tarball installer. Do not replace an existing
agent registration with `--force`. Create a dedicated monitoring account; choose
its host and password for the deployment:

```sql
CREATE USER 'pmm'@'127.0.0.1' IDENTIFIED BY 'replace-with-a-private-password';
GRANT SELECT, PROCESS, REPLICATION CLIENT ON *.* TO 'pmm'@'127.0.0.1';
```

`SHOW REPLICAS` inventory additionally requires `REPLICATION SLAVE`. Grant RELOAD
only if PMM will rotate the slow log. Use a separate privileged account on a
disposable instance for the validation workload; it creates and drops a unique
database. See [security deployment](security-deployment.md).

Enable Performance Schema statement collection for PFS QAN. For slowlog QAN,
the agent must run where it can read the database's slow-log file, and FILE
output must be enabled. For example, on the disposable database:

```sql
SET GLOBAL slow_query_log_file='/tmp/mydb/pmm/database/slow.log';
SET GLOBAL log_output='FILE,TABLE';
SET GLOBAL slow_query_log=ON;
```

Create the parent directory with appropriate ownership first. These are global
settings: record their existing values before changing them. The verifier never
changes them; only its own workload connection uses `long_query_time=0`.
PFS QAN is preferred when sort/scan/affected-row detail is needed. Standard FILE
logs do not contain all Percona extended slow-log fields. Enable log rotation
according to the intended operational policy; rotation is not covered by the
acceptance workload.

Before starting the client, install the collector directories and native query
under the agent's configured `paths_base` (usually `/usr/local/percona/pmm`):

```bash
python3 scripts/pmm_monitoring.py install-queries --agent-base /usr/local/percona/pmm
```

The command preserves unrelated files and refuses to overwrite a different
`wodenbase-users.yml` unless `--replace` is supplied. It creates the high/medium/low
textfile and MySQL custom-query directories, including for isolated tarball
installations. PMM 3.11 reloads custom queries during collection.

Register the node with `pmm-agent setup`. Pass the server password through its
environment, not a credential-bearing URL or command argument. For a packaged
client with a trusted PMM certificate:

```bash
umask 077
PMM_AGENT_SERVER_USERNAME=admin \
PMM_AGENT_SERVER_PASSWORD="$(cat /tmp/mydb/pmm/server/admin-password)" \
  pmm-agent setup --config-file=/usr/local/percona/pmm/config/pmm-agent.yaml \
  --server-address=localhost:8443 --metrics-mode=push \
  127.0.0.1 generic wodenbase-node
```

For a local self-signed test server, add `--server-insecure-tls` explicitly.
Start/restart the corresponding agent service using the installed client's
service instructions. Obtain its node ID and agent ID from PMM Inventory or
`pmm-admin list`. Isolated tarball layouts must set `--paths-base`,
`--paths-exporters_base`, tool paths and available listen/exporter ports for that
layout; the package installer normally supplies these. Do not run two agents
with the same local API port or modify another registration.

Copy `service.example.json` outside the checkout, set mode 0600, and fill in the
registered IDs, address/port and private database password file. Register through
the HTTPS API so the database password does not appear in process arguments:

```bash
python3 scripts/pmm_monitoring.py register --url https://localhost:8443 \
  --password-file /tmp/mydb/pmm/server/admin-password \
  --config /tmp/mydb/pmm/service.json --output /tmp/mydb/pmm/register.json
```

Use `--ca-file` for a private PMM CA, or `--insecure` for this self-signed test
server. Database TLS is configured independently in the registration JSON:
`tls: true`, `tls_ca_file`, and, for mTLS, `tls_cert_file`/`tls_key_file`. Match
`address` to the database certificate's hostname. `tls_skip_verify` is an explicit
test-only alternative; the default verifies identity. Private key/password files
must deny group/other access. The tool never prints raw registration responses.

`query_source` is `perfschema`, `slowlog`, or `none`. To compare both QAN paths,
register two distinct service names pointing to the same disposable instance,
one for each source. The default disabled collectors are `engine_tokudb_status`
(no such engine) and `heartbeat` (no pt-heartbeat deployment). Native replication
status remains enabled. Remove `heartbeat` from that list only when pt-heartbeat
is actually configured. Existing service names are rejected rather than silently
replaced; use Inventory to review changes to existing services.

## Install and interpret the native dashboard

```bash
python3 scripts/pmm_monitoring.py provision --url https://localhost:8443 \
  --password-file /tmp/mydb/pmm/server/admin-password \
  --datasource Metrics --output /tmp/mydb/pmm/provision.json
```

The command discovers the Prometheus datasource UID by name. No installation's
Grafana numeric ID or UID is embedded in the asset. Grafana's Import UI can also
import the JSON and select the datasource. Updating an existing dashboard
requires `--replace`; the tool only targets UID `wodenbase-native-monitoring`.
Open **Wodenbase Native Monitoring** from All dashboards.

The eleven panels show the native replica write guard, optional-observation
losses, active/queued tasks, WAL bytes/synchronizations, pool evictions, running
receiver channels, and per-account statements/latency/connections. The All
selection expands only services with native wodenbase flags. Zero is valid;
missing data is not converted to zero.

| Boundary | Interpretation |
| --- | --- |
| `wb_replica_read_only` | Native receiver local-DDL/DML guard; independent of MySQL `read_only` and `super_read_only` |
| `Wb_performance_schema_*_lost` | Optional observation admission losses; nonzero means telemetry may be incomplete |
| User counters | `sys.x$user_summary` foreground observations and their lifetime/reset boundary, not Percona USER_STATISTICS |
| WAL and workload | Native wodenbase behavior, not InnoDB redo or MySQL's worker implementation |
| InnoDB-named aliases | Native pool, I/O and lock observations with documented mapping; no InnoDB implementation claim |

Default PMM MyISAM/Aria, MyRocks, Aurora, Group Replication, InnoDB redo/AHI/
compression, USER_STATISTICS and QUERY_RESPONSE_TIME plugin panels are not
universal compatibility requirements. They can remain empty or display only
shared server statistics. Handler request/batch counts are not per-row timing;
`table_open_cache` advisory metadata is not a native hard cache-capacity denominator.
Original GTID commit microseconds unavailable in the existing relay format are
not fabricated. See [MySQL compatibility](mysql80-compatibility.md).
PMM 3.11's [Real-time Analytics](https://docs.percona.com/percona-monitoring-and-management/3/use/qan/QAN-realtime-analytics.html)
supports MongoDB; MySQL verification here concerns Stored metrics.

## Live acceptance and regression

Health-only verification reads the current inventory, connected agent, exporter
status, `mysql_up`, collector success and sample ages. It runs every deployed
native expression through that panel's Grafana datasource proxy, checks its
freshness, and rejects a missing datasource or an unscoped All variable:

```bash
python3 scripts/pmm_monitoring.py verify --url https://localhost:8443 \
  --password-file /tmp/mydb/pmm/server/admin-password \
  --service wodenbase-pfs --output /tmp/mydb/pmm/health.json
```

For full QAN acceptance, create a mode-0600 MySQL JSON file outside the checkout:

```json
{
  "host": "127.0.0.1",
  "port": 4837,
  "user": "validation_user",
  "password_file": "/absolute/private/path/validation-password"
}
```

It accepts PyMySQL connection options, including `ssl`. Both QAN services must
observe this same disposable database. Run:

```bash
python3 scripts/pmm_monitoring.py verify --url https://localhost:8443 \
  --password-file /tmp/mydb/pmm/server/admin-password \
  --pfs-service wodenbase-pfs --slowlog-service wodenbase-slowlog \
  --mysql-config /tmp/mydb/pmm/mysql.json \
  --duration 90 --timeout 240 --output /tmp/mydb/pmm/acceptance.json
```

Each run creates unique schema/table names, executes real 500-row queries,
checks updates and rollback, creates a two-second row-lock wait and a 1054 SQL
error, then waits for live QAN ingestion. It requires sort/examined/sent work,
lock timing, PFS error counts, query Details and real Examples. It invokes three
EXPLAIN formats and three table diagnostics for each QAN source. No historical
JSON or fixed service IDs can satisfy the gate. QAN's minute aggregation and
low-frequency metrics need time; `--timeout` bounds each polling stage.

The command drops only the database it created, including on ordinary failure.
Use `--keep-fixture` to inspect Examples/Explain/Tables afterwards; the result
contains its schema and table names. Forced termination can leave that unique
fixture. To check additional TLS, mTLS, PFS-off or replica services, repeat
`--service`. If a MySQL control service is selected, use `--native-service` for
each wodenbase target so native-panel checks exclude the control.

Success is exit 0 and `passed: true` in the newly written report; errors return
nonzero and replace an earlier success report. Credentials and raw API/SQL error
bodies are excluded. Reports include hashes of the tool and public assets.
Nonzero native observation-loss counters fail acceptance. Health and dashboard results are summaries, not a claim
that every optional PMM plugin is implemented. PMM server restart persistence,
UI rendering and certificate negative cases should also be checked when changing
the runtime or TLS deployment. Backups, notifications, Advisors, host reboot and
log rotation require their own validation.

Offline negative controls run automatically in the existing CI script gate:

```bash
python3 -m unittest discover -s scripts -p test_pmm_monitoring.py -v
python3 scripts/run_script_tests.py --output /tmp/mydb/pmm/script-tests.json
```

They reject down/stale/empty/non-finite metrics, failed collectors, disconnected
agents, unscoped or modified dashboard queries, empty QAN, missing work/locks/
examples/details, failed or empty actions, unsafe credential handling, accidental
configuration replacement, and corrupt offline images under `python -O`.
The full online gate is opt-in and requires actual PMM and database instances.
