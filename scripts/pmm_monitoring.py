#!/usr/bin/env python3
"""Provision PMM assets and verify live wodenbase metrics and Query Analytics."""
from __future__ import annotations

import argparse
import base64
import hashlib
import json
import math
import os
from pathlib import Path
import re
import secrets
import shutil
import ssl
import stat
import sys
import time
from datetime import datetime, timezone
import urllib.error
import urllib.parse
import urllib.request
import uuid

ASSETS = Path(__file__).resolve().parents[1] / 'examples/monitoring/pmm'
DASHBOARD_UID = 'wodenbase-native-monitoring'


class CheckFailed(RuntimeError):
    """A public diagnostic that contains no credentials or raw API bodies."""


def require(condition, message):
    if not condition:
        raise CheckFailed(message)


def private_text(path):
    path = Path(path)
    if os.name == 'posix':
        require(not stat.S_IMODE(path.stat().st_mode) & 0o077,
                'Credential files must deny group and other access (chmod 600)')
    value = path.read_text(encoding='utf-8').rstrip('\r\n')
    require(bool(value), 'Credential file is empty')
    return value


def write_json(path, data):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(path.name + '.' + uuid.uuid4().hex + '.tmp')
    try:
        with temporary.open('x', encoding='utf-8') as out:
            temporary.chmod(0o600)
            json.dump(data, out, indent=2, allow_nan=False)
            out.write('\n')
        temporary.replace(path)
    finally:
        temporary.unlink(missing_ok=True)


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        # Do not forward the Authorization header to a redirect destination.
        return None


class API:
    def __init__(self, url, username, password, ca_file=None, insecure=False):
        parsed = urllib.parse.urlsplit(url)
        require(parsed.scheme == 'https' and parsed.hostname and not parsed.username
                and not parsed.password and not parsed.query and not parsed.fragment
                and parsed.path in ('', '/'), 'PMM URL must be an HTTPS origin without credentials')
        require(not (ca_file and insecure), 'Choose CA verification or --insecure, not both')
        context = ssl.create_default_context(cafile=ca_file)
        if insecure:
            context.check_hostname = False
            context.verify_mode = ssl.CERT_NONE
        self.url = url.rstrip('/')
        self.authorization = 'Basic ' + base64.b64encode(
            (username + ':' + password).encode()).decode()
        self.opener = urllib.request.build_opener(
            NoRedirect(), urllib.request.HTTPSHandler(context=context))

    def call(self, path, body=None, method=None):
        require(path.startswith('/') and not path.startswith('//'), 'Invalid API path')
        request = urllib.request.Request(self.url + path, method=method,
            data=None if body is None else json.dumps(body, allow_nan=False).encode(),
            headers={'Authorization': self.authorization, 'Content-Type': 'application/json'})
        try:
            with self.opener.open(request, timeout=30) as response:
                return json.load(response)
        except urllib.error.HTTPError as error:
            error.close()
            raise CheckFailed(f'PMM HTTP {error.code} at {path.split("?")[0]}') from None
        except (urllib.error.URLError, TimeoutError, ValueError):
            raise CheckFailed(f'PMM connection or JSON failure at {path.split("?")[0]}') from None

    def prom(self, expression, datasource_uid=None):
        prefix = ('/graph/api/datasources/proxy/uid/' + urllib.parse.quote(datasource_uid, safe='')
                  if datasource_uid else '/prometheus')
        response = self.call(prefix + '/api/v1/query?' +
                             urllib.parse.urlencode({'query': expression, 'time': time.time()}))
        require(response.get('status') == 'success', 'Metrics query did not succeed')
        data = response.get('data', {})
        require(data.get('resultType') == 'vector', 'Expected an instant vector')
        return data.get('result', [])


def number(value):
    try:
        result = float(value)
    except (TypeError, ValueError):
        raise CheckFailed('Expected a finite numeric metric') from None
    require(math.isfinite(result), 'Non-finite metric cannot pass acceptance')
    return result


def vector_values(rows, nonempty=True):
    require(bool(rows) or not nonempty, 'Required metric has no samples')
    try:
        return [number(row['value'][1]) for row in rows]
    except (KeyError, IndexError, TypeError):
        raise CheckFailed('Malformed metric vector') from None


def selector(service):
    return '{service_name=' + json.dumps(service) + '}'


def panel_source(expression):
    # The reviewed profile contains selectors and rate(selector[1m]). Inspect
    # original samples: timestamp(rate(...)) or timestamp(label_replace(...))
    # can observe an implicit subquery's time instead of the original scrape.
    rate = re.fullmatch(r'rate\((.*)\[1m\]\)', expression)
    return rate[1] if rate else expression


def prepare(directory):
    directory = Path(directory)
    directory.mkdir(parents=True, exist_ok=True, mode=0o700)
    require(not any((directory / name).exists() for name in ('admin-password', 'server.env')),
            'Server credentials already exist; preserve them instead of reinitializing')
    password = secrets.token_urlsafe(32) + 'Aa1!'
    for name, value in [('admin-password', password), ('server.env',
            f'PMM_ADMIN_PASSWORD={password}\nDISABLE_TELEMETRY=1\nDISABLE_UPDATES=1\n')]:
        fd = os.open(directory / name, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, 'w', encoding='utf-8') as out:
            out.write(value)
    return {'credentials_directory': str(directory.resolve())}


def install_queries(agent_base, replace=False):
    root = Path(agent_base) / 'collectors'
    for resolution in ('high', 'medium', 'low'):
        (root / 'textfile-collector' / (resolution + '-resolution')).mkdir(parents=True, exist_ok=True)
        (root / 'custom-queries/mysql' / (resolution + '-resolution')).mkdir(parents=True, exist_ok=True)
    source = ASSETS / 'wodenbase-users.yml'
    target = root / 'custom-queries/mysql/high-resolution/wodenbase-users.yml'
    if target.exists():
        require(target.read_bytes() == source.read_bytes() or replace,
                'Existing custom query differs; review it and use --replace to update')
    shutil.copyfile(source, target)
    return {'query_file': str(target.resolve())}


def render_dashboard(datasource_uid):
    require(bool(datasource_uid), 'Missing Metrics datasource UID')
    source = json.loads((ASSETS / 'wodenbase-native.json').read_text(encoding='utf-8'))
    def replace(value):
        if isinstance(value, dict):
            return {key: replace(item) for key, item in value.items() if key != '__inputs'}
        if isinstance(value, list):
            return [replace(item) for item in value]
        return datasource_uid if value == '${DS_METRICS}' else value
    return replace(source)


def provision(api, datasource_name, replace=False):
    sources = [row for row in api.call('/graph/api/datasources')
               if row.get('name') == datasource_name and row.get('type') == 'prometheus']
    require(len(sources) == 1, 'Select one Prometheus datasource by its exact name')
    dashboard = render_dashboard(sources[0]['uid'])
    result = api.call('/graph/api/dashboards/db', {'dashboard': dashboard, 'overwrite': replace})
    require(result.get('status') == 'success' and result.get('uid') == DASHBOARD_UID,
            'Dashboard provisioning did not succeed')
    return {'dashboard_uid': DASHBOARD_UID, 'version': result.get('version')}


def registration(config):
    config = dict(config)
    require(all(config.get(key) for key in ('service_name', 'node_id', 'pmm_agent_id',
                                          'address', 'username', 'password_file')),
            'Registration requires service_name, node_id, pmm_agent_id, address, username and password_file')
    source = config.pop('query_source', 'perfschema')
    require(source in ('perfschema', 'slowlog', 'none'), 'Unsupported query_source')
    require(isinstance(config.get('port'), int) and not isinstance(config['port'], bool)
            and 0 < config['port'] < 65536, 'Invalid database port')
    config['password'] = private_text(config.pop('password_file'))
    for key in ('tls_ca', 'tls_cert', 'tls_key'):
        path = config.pop(key + '_file', None)
        if path:
            config[key] = private_text(path) if key == 'tls_key' else Path(path).read_text()
    config.update(qan_mysql_perfschema=source == 'perfschema', qan_mysql_slowlog=source == 'slowlog')
    config.setdefault('metrics_mode', 'METRICS_MODE_PUSH')
    config.setdefault('disable_collectors', ['engine_tokudb_status', 'heartbeat'])
    return config


def register(api, config):
    config = registration(config)
    existing = api.call('/v1/inventory/services').get('mysql', [])
    require(not any(row.get('service_name') == config['service_name'] for row in existing),
            'Service name already exists; update its Inventory settings instead')
    result = api.call('/v1/management/services', {'mysql': config})
    require(bool(result.get('mysql')), 'PMM did not register the MySQL service')
    return {'service_name': config['service_name']}


def verify_health(api, services, max_age):
    require(api.call('/v1/server/readyz') == {}, 'PMM Server is not ready')
    inventory = api.call('/v1/inventory/services').get('mysql', [])
    agents = api.call('/v1/inventory/agents')
    result = {}
    for service in services:
        matches = [row for row in inventory if row.get('service_name') == service]
        require(len(matches) == 1, f'Expected exactly one MySQL service: {service}')
        sid = matches[0]['service_id']
        exporters = [row for row in agents.get('mysqld_exporter', []) if row.get('service_id') == sid]
        require(len(exporters) == 1 and exporters[0].get('status') == 'AGENT_STATUS_RUNNING'
                and not exporters[0].get('disabled'), f'Exporter is not running: {service}')
        parents = [row for row in agents.get('pmm_agent', [])
                   if row.get('agent_id') == exporters[0].get('pmm_agent_id')]
        require(len(parents) == 1 and parents[0].get('connected') is True,
                f'PMM agent is disconnected: {service}')
        metric = 'mysql_up' + selector(service)
        require(all(value == 1 for value in vector_values(api.prom(metric))), f'MySQL is down: {service}')
        ages = vector_values(api.prom('time()-timestamp(' + metric + ')'))
        require(all(0 <= age <= max_age for age in ages), f'Stale MySQL samples: {service}')
        health = vector_values(api.prom('mysql_exporter_collector_success' + selector(service)))
        require(all(value == 1 for value in health), f'Failed collector: {service}')
        collector_ages = vector_values(api.prom('time()-timestamp(mysql_exporter_collector_success' +
                                               selector(service) + ')'))
        require(all(0 <= age <= max_age for age in collector_ages), f'Stale collector samples: {service}')
        result[service] = {'service_id': sid, 'collectors': len(health), 'maximum_age_seconds': max(ages)}
    return result


def verify_dashboard(api, services, max_age=120):
    dashboard = api.call('/graph/api/dashboards/uid/' + DASHBOARD_UID).get('dashboard', {})
    datasources = {row['uid'] for row in api.call('/graph/api/datasources') if row.get('type') == 'prometheus'}
    variables = dashboard.get('templating', {}).get('list', [])
    require(len(variables) == 1, 'Native dashboard service variable is missing or modified')
    variable = variables[0]
    reviewed = json.loads((ASSETS / 'wodenbase-native.json').read_text())
    query = variable.get('query')
    if isinstance(query, dict):
        query = query.get('query')
    require(variable.get('name') == 'service_name' and not variable.get('allValue')
            and query == reviewed['templating']['list'][0]['query'],
            'Native dashboard All selection is not scoped to native services')
    variable_source = variable.get('datasource', {}).get('uid')
    expected = reviewed['panels']
    require(len(dashboard.get('panels', [])) == len(expected), 'Native dashboard is missing panels')
    # Run the deployed expressions, not a local snapshot of previous results.
    results = []
    for panel, original in zip(dashboard['panels'], expected):
        uid = panel.get('datasource', {}).get('uid')
        require(uid in datasources and uid == variable_source,
                'Native dashboard datasource is missing or differs from its variable datasource')
        require(panel.get('title') == original['title'] and panel.get('targets') == original['targets'],
                'Native dashboard expressions differ from the reviewed asset')
        expressions = panel['targets']
        for service in services:
            # A JSON string literal safely embeds the escaped regular expression.
            literal = json.dumps(re.escape(service))[1:-1]
            for target in expressions:
                expression = target['expr'].replace('$service_name', literal)
                rows = api.prom(expression, uid)
                values = vector_values(rows)
                source = panel_source(expression)
                sources = rows if source == expression else api.prom(source, uid)
                names = {row.get('metric', {}).get('__name__') for row in sources}
                require(bool(names) and all(names), 'Native dashboard source metrics are missing')
                # timestamp removes __name__; query each metric family so the
                # wildcard panels cannot produce duplicate-label output.
                for name in names:
                    metric = '{__name__=' + json.dumps(name) + ',service_name=' + json.dumps(service) + '}'
                    ages = vector_values(api.prom('time()-timestamp(' + metric + ')', uid))
                    require(all(0 <= age <= max_age for age in ages), 'Native dashboard samples are stale')
                require(all(row.get('metric', {}).get('service_name') == service for row in rows),
                        'Dashboard query crossed its service filter')
                if panel['title'] == 'Performance Schema observation losses':
                    require(all(value == 0 for value in values), 'Native observations have admission losses')
                results.append({'panel': panel['title'], 'service': service, 'series': len(values)})
    return results


def connect_mysql(config):
    try:
        import pymysql
    except ImportError:
        raise CheckFailed('QAN workload requires PyMySQL; install scripts/requirements.txt') from None
    require(config.get('host') and config.get('user') and config.get('password_file'),
            'MySQL config requires host, user and password_file')
    options = dict(config)
    options['password'] = private_text(options.pop('password_file'))
    options.update(autocommit=True, charset='utf8mb4', connect_timeout=10, read_timeout=30)
    return pymysql.connect(**options)


def execute(connection, sql):
    with connection.cursor() as cursor:
        cursor.execute(sql)
        return cursor.fetchall() if cursor.description else ()


def workload(connection, duration):
    token = uuid.uuid4().hex[:12]
    schema, table = 'wb_pmm_' + token, 'orders_' + token
    execute(connection, f'CREATE DATABASE `{schema}`')
    try:
        execute(connection, f'USE `{schema}`')
        execute(connection, f'CREATE TABLE `{table}` (id INT PRIMARY KEY,score INT,label VARCHAR(40),'
                            'nullable INT NULL,INDEX(score))')
        with connection.cursor() as cursor:
            cursor.executemany(f'INSERT INTO `{table}` VALUES (%s,%s,%s,%s)',
                               [(i, i % 100, 'group-' + str(i % 12), None if i % 5 == 0 else i)
                                for i in range(1, 501)])
        execute(connection, 'SET SESSION long_query_time=0')
        start = datetime.now(timezone.utc).isoformat()
        deadline, cycles = time.monotonic() + duration, 0
        while time.monotonic() < deadline:
            for query in [f'SELECT id,label,nullable FROM `{table}` ORDER BY label DESC,id LIMIT 15',
                          f'SELECT SUM(score),COUNT(nullable) FROM `{table}` WHERE score BETWEEN 17 AND 61',
                          f'SELECT a.id,b.label FROM `{table}` a JOIN `{table}` b ON a.label=b.label WHERE a.id<3',
                          f'SELECT id,label FROM `{table}` WHERE id=37',
                          f'UPDATE `{table}` SET score=(score+1)%100 WHERE id=17', 'BEGIN',
                          f'UPDATE `{table}` SET score=101 WHERE id=21', 'ROLLBACK',
                          "SELECT 'monitor; café',NULL,SLEEP(0.01)"]:
                execute(connection, query)
            cycles += 1
            time.sleep(0.5)
        require(execute(connection, f'SELECT COUNT(*),SUM(nullable IS NULL) FROM `{table}`')[0] == (500, 100),
                'Workload row/NULL conservation failed')
        require([row[0] for row in execute(connection, f'SELECT score FROM `{table}` WHERE id IN (17,21) ORDER BY id')]
                == [(17 + cycles) % 100, 21], 'Workload update/rollback results differ')
        return {'schema': schema, 'table': table, 'start': start, 'cycles': cycles, 'queries': cycles * 9}
    except BaseException:
        execute(connection, 'ROLLBACK')
        execute(connection, f'DROP DATABASE `{schema}`')
        raise


def lock_and_error(connection, config, fixture):
    import concurrent.futures
    import pymysql
    owner = connect_mysql(config)
    try:
        execute(owner, f'USE `{fixture["schema"]}`')
        execute(owner, 'BEGIN')
        execute(owner, f'SELECT id FROM `{fixture["table"]}` WHERE id=31 FOR UPDATE')
        def blocked_update():
            return execute(connection, f'UPDATE `{fixture["table"]}` SET nullable=1 WHERE id=31')
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            blocked = pool.submit(blocked_update)
            try:
                time.sleep(2)
                require(not blocked.done(), 'Fixture did not encounter a real row lock')
            finally:
                # Release before ThreadPoolExecutor waits, including cancellation.
                execute(owner, 'ROLLBACK')
            blocked.result(timeout=15)
        try:
            execute(connection, f'SELECT nonexistent_column FROM `{fixture["table"]}`')
        except pymysql.MySQLError as error:
            require(error.args[0] == 1054, 'Expected unknown-column error 1054')
        else:
            raise CheckFailed('Invalid fixture SELECT unexpectedly succeeded')
    finally:
        execute(owner, 'ROLLBACK')
        owner.close()


def qan_report(api, service, fixture):
    # QAN timestamps are minute buckets. The unique schema/table isolate this
    # run, so include its first partial minute instead of silently losing it.
    bucket_start = datetime.fromisoformat(fixture['start']).replace(second=0, microsecond=0)
    period = {'period_start_from': bucket_start.isoformat(),
              'period_start_to': datetime.now(timezone.utc).isoformat()}
    labels = [{'key': 'service_name', 'value': [service]},
              {'key': 'schema', 'value': [fixture['schema']]}]
    response = api.call('/v1/qan/metrics:getReport', dict(period, labels=labels, group_by='queryid',
        columns=['query_time', 'rows_examined', 'rows_sent', 'lock_time', 'sort_rows', 'num_queries_with_errors'],
        main_metric='query_time', order_by='query_time', limit=100))
    rows = [row for row in response.get('rows', [])
            if fixture['table'] in row.get('fingerprint', '').lower()]
    sort = [row for row in rows if row.get('fingerprint', '').replace('`', '').upper().startswith('SELECT ID')
            and 'ORDER BY' in row['fingerprint'].upper()]
    require(len(sort) == 1 and sort[0].get('num_queries', 0) > 0, 'QAN has no fixture sort query')
    def total(row, metric):
        return number(row.get('metrics', {}).get(metric, {}).get('stats', {}).get('sum', 0))
    require(total(sort[0], 'query_time') > 0 and total(sort[0], 'rows_examined') > 0
            and total(sort[0], 'rows_sent') > 0, 'QAN fixture execution metrics are empty')
    count = number(sort[0]['num_queries'])
    require(math.isclose(total(sort[0], 'rows_examined') / count, 500, rel_tol=0.001)
            and math.isclose(total(sort[0], 'rows_sent') / count, 15, rel_tol=0.001),
            'QAN examined/sent rows do not match the actual fixture')
    lock = [row for row in rows if total(row, 'lock_time') > 1]
    require(bool(lock), 'QAN has not ingested the real lock wait')
    query_id = sort[0]['dimension']
    examples = api.call('/v1/qan/query:getExample', dict(period, labels=labels, group_by='queryid',
                                                       filter_by=query_id, limit=5)).get('query_examples', [])
    require(any(fixture['table'] in row.get('example', '') and row.get('schema') == fixture['schema']
                for row in examples), 'QAN has no real fixture query example')
    details = api.call('/v1/qan:getMetrics', dict(period, group_by='queryid', filter_by=query_id))
    require(number(details.get('metrics', {}).get('num_queries', {}).get('sum', 0)) > 0,
            'QAN query Details are empty')
    return {'query_id': query_id, 'sort_queries': sort[0]['num_queries'],
            'lock_seconds': max(total(row, 'lock_time') for row in lock),
            'sort_rows': total(sort[0], 'sort_rows'),
            'errors': sum(total(row, 'num_queries_with_errors') for row in rows)}


def wait_for(check, timeout, interval=5):
    deadline = time.monotonic() + timeout
    while True:
        try:
            return check()
        except CheckFailed:
            if time.monotonic() >= deadline:
                raise
            time.sleep(min(interval, max(0, deadline - time.monotonic())))


def actions(api, service_id, query_id, fixture):
    fingerprint = api.call('/v1/qan:explainFingerprint', {'serviceid': service_id, 'query_id': query_id})
    require(fixture['table'] in fingerprint.get('explain_fingerprint', ''),
            'PMM action fingerprint does not belong to this fixture')
    count = fingerprint.get('placeholders_count', 0)
    require(count in (0, 1), 'Unexpected fixture placeholder count')
    output = []
    for kind in ('mysql_explain', 'mysql_explain_json', 'mysql_explain_traditional_json',
                 'mysql_show_create_table', 'mysql_show_index', 'mysql_show_table_status'):
        params = {'service_id': service_id, 'database': fixture['schema']}
        if 'explain' in kind:
            params.update(query_id=query_id, placeholders=['15'] * count)
        else:
            params['table_name'] = fixture['table']
        started = api.call('/v1/actions:startServiceAction', {kind: params})
        action_id = started.get(kind, {}).get('action_id')
        require(bool(action_id), 'PMM did not start action: ' + kind)
        def completed():
            response = api.call('/v1/actions/' + urllib.parse.quote(action_id, safe=''))
            require(response.get('done') is True, 'PMM action has not completed: ' + kind)
            return response
        response = wait_for(completed, 60, interval=1)
        require(not response.get('error') and bool(response.get('output')),
                'PMM action failed or returned no output: ' + kind)
        validate_action(kind, response['output'], fixture)
        output.append({'action': kind, 'output_bytes': len(response['output'].encode())})
    return output


def validate_action(kind, output, fixture):
    """Check actual action payloads, including the base64-encoded EXPLAIN body."""
    table = fixture['table']
    try:
        if 'explain' in kind:
            envelope = json.loads(output)
            require(isinstance(envelope, dict), 'Malformed EXPLAIN envelope')
            require(table in envelope.get('explained_query', ''), 'EXPLAIN targeted a different fixture')
            decoded = base64.b64decode(envelope['explain_result'], validate=True).decode('utf-8')
            if kind == 'mysql_explain_json':
                plan = json.loads(decoded)
                require(isinstance(plan, dict), 'Malformed JSON EXPLAIN plan')
                def has_scan(value):
                    if isinstance(value, dict):
                        return (value.get('table_name') == table and
                                number(value.get('rows_examined_per_scan', 0)) == 500) or any(
                                    has_scan(item) for item in value.values())
                    return isinstance(value, list) and any(has_scan(item) for item in value)
                require('query_block' in plan and has_scan(plan), 'JSON EXPLAIN lacks the real 500-row scan')
            elif kind == 'mysql_explain':
                require(table in decoded and 'select_type' in decoded and
                        re.search(r'(?:\s|\|)500(?:\s|\|)', decoded), 'Classic EXPLAIN lacks the real scan')
            else:
                matrix = json.loads(decoded)
                require(isinstance(matrix, list) and len(matrix) > 1 and isinstance(matrix[0], list),
                        'Traditional JSON EXPLAIN is empty or malformed')
                require(any(row[matrix[0].index('table')] == table and
                            number(row[matrix[0].index('rows')]) == 500 for row in matrix[1:]),
                        'Traditional JSON EXPLAIN lacks the real scan')
        elif kind == 'mysql_show_create_table':
            require(f'CREATE TABLE `{table}`' in output and 'PRIMARY KEY' in output and
                    '`score`' in output, 'SHOW CREATE TABLE lacks the fixture definition')
        else:
            matrix = json.loads(output)
            require(isinstance(matrix, list) and len(matrix) > 1 and isinstance(matrix[0], list),
                    'Table diagnostic is empty or malformed')
            if kind == 'mysql_show_index':
                keys = {row[matrix[0].index('Key_name')] for row in matrix[1:]
                        if row[matrix[0].index('Table')] == table}
                require({'PRIMARY', 'score'} <= keys, 'SHOW INDEX lacks fixture indexes')
            else:
                require(any(row[matrix[0].index('Name')] == table and
                            number(row[matrix[0].index('Rows')]) == 500 for row in matrix[1:]),
                        'SHOW TABLE STATUS lacks the real fixture row count')
    except (ValueError, TypeError, KeyError, IndexError, UnicodeError):
        raise CheckFailed('Malformed PMM action payload: ' + kind) from None


def verify(api, args, report):
    services = list(dict.fromkeys(args.service + [s for s in (args.pfs_service, args.slowlog_service) if s]))
    require(bool(services), 'Supply at least one --service or QAN service')
    require(set(args.native_service) <= set(services), 'Native dashboard targets must also be selected services')
    report['services'] = wait_for(lambda: verify_health(api, services, args.max_age), args.timeout)
    report['dashboard'] = wait_for(lambda: verify_dashboard(api, args.native_service or services, args.max_age), args.timeout)
    if not (args.pfs_service or args.slowlog_service):
        return
    require(args.mysql_config is not None, 'QAN verification requires --mysql-config')
    config = json.loads(private_text(args.mysql_config))
    connection = connect_mysql(config)
    fixture = None
    try:
        if args.slowlog_service:
            settings = dict(execute(connection, "SHOW GLOBAL VARIABLES WHERE Variable_name IN ('slow_query_log','log_output')"))
            require(settings.get('slow_query_log', '').upper() == 'ON' and
                    'FILE' in settings.get('log_output', '').upper().split(','),
                    'Slowlog QAN requires slow_query_log=ON and a FILE destination')
        fixture = workload(connection, args.duration)
        report['fixture'] = fixture
        lock_and_error(connection, config, fixture)
        report['qan'] = {}
        for source, service in [('perfschema', args.pfs_service), ('slowlog', args.slowlog_service)]:
            if not service:
                continue
            def captured():
                value = qan_report(api, service, fixture)
                if source == 'perfschema':
                    require(math.isclose(value['sort_rows'] / value['sort_queries'], 15, rel_tol=0.001)
                            and value['errors'] >= 1,
                            'PFS QAN has not ingested sort work and the SQL error')
                return value
            result = wait_for(captured, args.timeout)
            result['actions'] = actions(api, report['services'][service]['service_id'], result['query_id'], fixture)
            report['qan'][source] = result
    finally:
        if fixture and not args.keep_fixture:
            execute(connection, f'DROP DATABASE `{fixture["schema"]}`')
        connection.close()


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)
    init = sub.add_parser('prepare', help='Generate private initial PMM Server credentials')
    init.add_argument('--directory', type=Path, required=True)
    image = sub.add_parser('verify-image', help='Verify the pinned official offline archive')
    image.add_argument('--archive', type=Path, required=True)
    install = sub.add_parser('install-queries', help='Install collector directories and native user query')
    install.add_argument('--agent-base', type=Path, required=True)
    install.add_argument('--replace', action='store_true')
    for name in ('provision', 'register', 'verify'):
        command = sub.add_parser(name)
        command.add_argument('--url', required=True)
        command.add_argument('--username', default='admin')
        command.add_argument('--password-file', type=Path, required=True)
        command.add_argument('--ca-file')
        command.add_argument('--insecure', action='store_true', help='Explicitly trust a test self-signed PMM certificate')
        command.add_argument('--output', type=Path, default=Path('/tmp/mydb/pmm-monitoring/report.json'))
        if name == 'provision':
            command.add_argument('--datasource', default='Metrics')
            command.add_argument('--replace', action='store_true')
        elif name == 'register':
            command.add_argument('--config', type=Path, required=True)
        else:
            command.add_argument('--service', action='append', default=[])
            command.add_argument('--native-service', action='append', default=[],
                                 help='Native dashboard targets; defaults to all selected services')
            command.add_argument('--pfs-service')
            command.add_argument('--slowlog-service')
            command.add_argument('--mysql-config', type=Path)
            command.add_argument('--duration', type=float, default=90)
            command.add_argument('--timeout', type=float, default=240)
            command.add_argument('--max-age', type=float, default=120)
            command.add_argument('--keep-fixture', action='store_true')
    args = parser.parse_args(argv)
    report = {'passed': False, 'command': args.command, 'started_at': datetime.now(timezone.utc).isoformat(),
              'tool_sha256': hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
              'asset_sha256': {path.name: hashlib.sha256(path.read_bytes()).hexdigest()
                               for path in sorted(ASSETS.glob('*')) if path.is_file()}}
    try:
        if hasattr(args, 'output'):
            write_json(args.output, report)
        if args.command == 'prepare':
            report.update(prepare(args.directory))
        elif args.command == 'verify-image':
            expected = json.loads((ASSETS / 'version.json').read_text())['archive_sha256']
            with args.archive.open('rb') as image_file:
                actual = hashlib.file_digest(image_file, 'sha256').hexdigest()
            require(actual == expected, 'Official offline image checksum mismatch')
            report['archive_sha256'] = actual
        elif args.command == 'install-queries':
            report.update(install_queries(args.agent_base, args.replace))
        else:
            api = API(args.url, args.username, private_text(args.password_file), args.ca_file, args.insecure)
            if args.command == 'provision':
                report.update(provision(api, args.datasource, args.replace))
            elif args.command == 'register':
                report.update(register(api, json.loads(private_text(args.config))))
            else:
                require(all(math.isfinite(n) and n > 0 for n in (args.duration, args.timeout, args.max_age)),
                        'Duration, timeout and maximum age must be positive finite values')
                require(not args.pfs_service or args.pfs_service != args.slowlog_service,
                        'PFS and slowlog QAN must use distinct service names')
                verify(api, args, report)
        report['passed'] = True
    except CheckFailed as error:
        report['error'] = str(error)
    except Exception as error:
        # Raw DB/API errors can contain passwords, SQL examples or private paths.
        report['error'] = 'Operation failed (' + type(error).__name__ + '); inspect the local configuration'
    if hasattr(args, 'output'):
        write_json(args.output, report)
    print(json.dumps(report, indent=2, allow_nan=False))
    return 0 if report['passed'] else 1


if __name__ == '__main__':
    raise SystemExit(main())
