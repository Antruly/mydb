"""Negative controls for live PMM acceptance and portable monitoring assets."""
import contextlib
import base64
import copy
import io
import json
import os
from pathlib import Path
import re
import ssl
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

import yaml

import pmm_monitoring as pmm


class MonitoringTests(unittest.TestCase):
    def setUp(self):
        Path('/tmp/mydb').mkdir(exist_ok=True)
        self.directory = tempfile.TemporaryDirectory(dir='/tmp/mydb')
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)

    def private(self, name, text):
        path = self.root / name
        path.write_text(text)
        path.chmod(0o600)
        return path

    @staticmethod
    def vector(value, service='native'):
        return [{'metric': {'service_name': service, '__name__': 'fixture_metric'}, 'value': [12345, str(value)]}]

    def health_api(self):
        api = Mock()
        api.call.side_effect = lambda path: {
            '/v1/server/readyz': {},
            '/v1/inventory/services': {'mysql': [{'service_name': 'native', 'service_id': 's'}]},
            '/v1/inventory/agents': {
                'mysqld_exporter': [{'service_id': 's', 'pmm_agent_id': 'p', 'status': 'AGENT_STATUS_RUNNING'}],
                'pmm_agent': [{'agent_id': 'p', 'connected': True}]}}[path]
        api.prom.side_effect = lambda q: self.vector(5 if q.startswith('time()') else 1)
        return api

    def test_credentials_created_once_private_and_never_printed(self):
        directory = self.root / 'server'
        with contextlib.redirect_stdout(io.StringIO()) as output:
            self.assertEqual(pmm.main(['prepare', '--directory', str(directory)]), 0)
        password = (directory / 'admin-password').read_text()
        self.assertNotIn(password, output.getvalue())
        self.assertIn('PMM_ADMIN_PASSWORD=' + password, (directory / 'server.env').read_text())
        if os.name == 'posix':
            self.assertEqual((directory / 'server.env').stat().st_mode & 0o777, 0o600)
        with self.assertRaises(pmm.CheckFailed):
            pmm.prepare(directory)
        self.assertEqual((directory / 'admin-password').read_text(), password)

    def test_yaml_assets_are_valid_and_keep_persistence_and_private_loopback_defaults(self):
        compose = yaml.safe_load((pmm.ASSETS / 'compose.yml').read_text())
        service = compose['services']['pmm']
        version = json.loads((pmm.ASSETS / 'version.json').read_text())
        self.assertIn(version['image'], service['image'])
        self.assertEqual(service['ports'], ['${PMM_BIND:-127.0.0.1}:${PMM_PORT:-8443}:8443'])
        self.assertIn('pmm_data:/srv', service['volumes'])
        self.assertIn('PMM_SERVER_ENV_FILE:?', service['env_file'][0])
        self.assertNotIn('environment', service)
        queries = yaml.safe_load((pmm.ASSETS / 'wodenbase-users.yml').read_text())
        query = queries['mysql_wodenbase_users']
        self.assertIn('sys.x$user_summary', query['query'])
        self.assertIn('1000000000000.0', query['query'])
        metrics = {key: value['usage'] for metric in query['metrics'] for key, value in metric.items()}
        self.assertEqual(metrics, dict(user_name='LABEL', statements='COUNTER',
                                      statement_seconds='COUNTER', current_connections='GAUGE'))

    def test_install_is_idempotent_but_preserves_different_existing_query(self):
        pmm.install_queries(self.root)
        pmm.install_queries(self.root)
        for resolution in ['high', 'medium', 'low']:
            self.assertTrue((self.root / 'collectors/textfile-collector' / (resolution + '-resolution')).is_dir())
            self.assertTrue((self.root / 'collectors/custom-queries/mysql' / (resolution + '-resolution')).is_dir())
        target = self.root / 'collectors/custom-queries/mysql/high-resolution/wodenbase-users.yml'
        target.write_text('user custom SQL')
        with self.assertRaises(pmm.CheckFailed):
            pmm.install_queries(self.root)
        self.assertEqual(target.read_text(), 'user custom SQL')
        pmm.install_queries(self.root, replace=True)
        self.assertIn('sys.x$user_summary', target.read_text())

    def test_portable_dashboard_has_native_semantics_and_scoped_all(self):
        first = pmm.render_dashboard('datasource-in-installation-a')
        second = pmm.render_dashboard('datasource-in-installation-b')
        self.assertNotIn('datasource-in-installation-a', json.dumps(second))
        self.assertNotIn('${DS_METRICS}', json.dumps(first))
        self.assertNotIn('__inputs', first)
        self.assertIsNone(first['id'])
        self.assertEqual(len(first['panels']), 11)
        guard = first['panels'][0]
        self.assertIn('wb_replica_read_only', guard['targets'][0]['expr'])
        self.assertIn('Independent', guard['description'])
        self.assertNotIn('allValue', first['templating']['list'][0])
        self.assertIn('mysql_global_variables_wb_replica_read_only', first['templating']['list'][0]['query'])

    def test_datasource_selection_and_failed_import_are_not_success(self):
        api = Mock()
        api.call.return_value = [{'name': 'Metrics', 'type': 'postgres', 'uid': 'wrong'}]
        with self.assertRaises(pmm.CheckFailed):
            pmm.provision(api, 'Metrics')
        api.call.side_effect = [[{'name': 'Metrics', 'type': 'prometheus', 'uid': 'correct'}],
                                {'status': 'error'}]
        with self.assertRaises(pmm.CheckFailed):
            pmm.provision(api, 'Metrics')

    def test_api_rejects_credential_urls_http_and_redirects(self):
        for url in ['http://127.0.0.1:8443', 'https://admin:secret@example.com',
                    'https://example.com/private', 'https://example.com/?password=x']:
            with self.subTest(url=url), self.assertRaises(pmm.CheckFailed):
                pmm.API(url, 'admin', 'secret')
        self.assertIsNone(pmm.NoRedirect().redirect_request(None, None, 302, '', {}, 'https://elsewhere'))
        with patch.object(pmm.urllib.request, 'build_opener') as opener:
            api = pmm.API('https://example.com', 'admin', 'secret')
            self.assertEqual(opener.call_args.args[1]._context.verify_mode, ssl.CERT_REQUIRED)
            api.opener.open.side_effect = pmm.urllib.error.HTTPError(
                'https://example.com', 400, 'secret from response', {}, None)
            with self.assertRaises(pmm.CheckFailed) as error:
                api.call('/v1/actions', {'password': 'secret'})
            self.assertNotIn('secret', str(error.exception))
        with self.assertRaises(pmm.CheckFailed):
            pmm.API('https://example.com', 'admin', 'secret', ca_file='missing', insecure=True)

    def test_finite_metrics_required_even_if_zero_or_one_otherwise_pass(self):
        for value in ['NaN', 'Inf', '-Inf', None, 'not a number']:
            with self.subTest(value=value), self.assertRaises(pmm.CheckFailed):
                pmm.vector_values(self.vector(value))
        with self.assertRaises(pmm.CheckFailed):
            pmm.vector_values([])
        self.assertEqual(pmm.vector_values(self.vector(0)), [0])

    def test_live_health_rejects_missing_stale_down_and_collector_failures(self):
        api = self.health_api()
        self.assertEqual(pmm.verify_health(api, ['native'], 120)['native']['collectors'], 1)
        for bad in ['missing', 'stale', 'down', 'collector', 'collector-stale']:
            def prom(q):
                if bad == 'missing':
                    return []
                if q.startswith('time()'):
                    return self.vector(180 if bad == 'stale' or
                                       (bad == 'collector-stale' and 'collector_success' in q) else 5)
                return self.vector(0 if (bad == 'down' and q.startswith('mysql_up')) or
                                   (bad == 'collector' and q.startswith('mysql_exporter_collector_success')) else 1)
            api.prom.side_effect = prom
            with self.subTest(bad=bad), self.assertRaises(pmm.CheckFailed):
                pmm.verify_health(api, ['native'], 120)

    def test_inventory_running_and_parent_connection_are_required(self):
        for status, connected in [('AGENT_STATUS_DONE', True), ('AGENT_STATUS_RUNNING', False)]:
            api = self.health_api()
            old_call = api.call.side_effect
            def call(path):
                value = old_call(path)
                if path.endswith('agents'):
                    value['mysqld_exporter'][0]['status'] = status
                    value['pmm_agent'][0]['connected'] = connected
                return value
            api.call.side_effect = call
            with self.assertRaises(pmm.CheckFailed):
                pmm.verify_health(api, ['native'], 120)

    def test_dashboard_queries_live_deployed_asset_and_filters_exact_service(self):
        api = Mock()
        dashboard = pmm.render_dashboard('some-real-uid')
        api.call.side_effect = lambda path: ([{'type': 'prometheus', 'uid': 'some-real-uid'}]
            if path == '/graph/api/datasources' else {'dashboard': dashboard})
        api.prom.return_value = self.vector(0, 'database.with-special-name')
        self.assertEqual(len(pmm.verify_dashboard(api, ['database.with-special-name'])), 11)
        dashboard['templating']['list'][0]['allValue'] = '.*'
        with self.assertRaises(pmm.CheckFailed):
            pmm.verify_dashboard(api, ['database.with-special-name'])
        dashboard['templating']['list'][0].pop('allValue')
        expressions = [c.args[0] for c in api.prom.call_args_list]
        self.assertTrue(all(c.args[1] == 'some-real-uid' for c in api.prom.call_args_list))
        encoded = re.search(r'service_name=~("(?:\\.|[^"])*")', expressions[0]).group(1)
        pattern = json.loads(encoded)
        self.assertIsNotNone(re.fullmatch(pattern, 'database.with-special-name'))
        self.assertIsNone(re.fullmatch(pattern, 'databaseXwith-special-name'))
        self.assertNotIn('$service_name', ''.join(expressions))
        api.prom.side_effect = lambda q, uid: self.vector(180 if q.startswith('time()') else 0,
                                                      'database.with-special-name')
        with self.assertRaises(pmm.CheckFailed):
            pmm.verify_dashboard(api, ['database.with-special-name'])
        api.prom.side_effect = None
        api.prom.return_value = self.vector(1, 'different-service')
        with self.assertRaises(pmm.CheckFailed):
            pmm.verify_dashboard(api, ['database.with-special-name'])
        api.prom.return_value = []
        with self.assertRaises(pmm.CheckFailed):
            pmm.verify_dashboard(api, ['database.with-special-name'])
        api.prom.return_value = self.vector(1, 'database.with-special-name')
        with self.assertRaises(pmm.CheckFailed):
            pmm.verify_dashboard(api, ['database.with-special-name'])
        dashboard['panels'][0]['datasource']['uid'] = 'missing-datasource'
        with self.assertRaises(pmm.CheckFailed):
            pmm.verify_dashboard(api, ['native'])

    def test_wildcard_panel_freshness_retains_metric_names_for_timestamp(self):
        api = Mock()
        dashboard = pmm.render_dashboard('some-real-uid')
        api.call.side_effect = lambda path: ([{'type': 'prometheus', 'uid': 'some-real-uid'}]
            if path == '/graph/api/datasources' else {'dashboard': dashboard})
        def prom(expression, uid):
            # Three loss counters share every label except __name__. PromQL's
            # timestamp drops it; relabelling before timestamp can also reset
            # sample time and falsely make stale source data appear fresh.
            if expression.startswith('time()'):
                if '__name__=~' in expression or 'label_replace(' in expression or 'rate(' in expression:
                    raise pmm.CheckFailed('duplicate or recomputed timestamp')
                return self.vector(0)
            return [{'metric': {'service_name': 'native', '__name__': name}, 'value': [12345, '0']}
                    for name in ['wb_io_lost', 'wb_work_lost', 'wb_workers_lost']]
        api.prom.side_effect = prom
        self.assertEqual(len(pmm.verify_dashboard(api, ['native'])), 11)
        dashboard['panels'][0]['datasource']['uid'] = 'some-real-uid'
        dashboard['panels'][0]['targets'][0]['expr'] = 'mysql_up'
        with self.assertRaises(pmm.CheckFailed):
            pmm.verify_dashboard(api, ['native'])

    def qan_api(self):
        api = Mock()
        def stat(value):
            return {'stats': {'sum': value}}
        sort = {'fingerprint': 'SELECT id FROM orders_token ORDER BY label LIMIT ?',
                'dimension': 'fixture-id', 'num_queries': 5,
                'metrics': {key: stat(value) for key, value in
                            [('query_time', 0.1), ('rows_examined', 2500), ('rows_sent', 75), ('sort_rows', 75)]}}
        lock = {'fingerprint': 'UPDATE orders_token SET nullable=? WHERE id=?',
                'metrics': {'lock_time': stat(1.9)}}
        responses = {'/v1/qan/metrics:getReport': {'rows': [sort, lock]},
                     '/v1/qan/query:getExample': {'query_examples': [
                         {'example': 'SELECT id FROM orders_token ORDER BY label LIMIT 15', 'schema': 'wb_pmm_token'}]},
                     '/v1/qan:getMetrics': {'metrics': {'num_queries': {'sum': 5}}}}
        api.call.side_effect = lambda path, body: responses[path]
        return api, responses

    def test_qan_requires_actual_work_metrics_lock_examples_and_details(self):
        fixture = {'table': 'orders_token', 'schema': 'wb_pmm_token', 'start': '2026-12-01T00:00:00Z'}
        api, responses = self.qan_api()
        original = copy.deepcopy(responses)
        self.assertEqual(pmm.qan_report(api, 'native', fixture)['lock_seconds'], 1.9)
        fixture['start'] = '2026-12-01T00:00:55.123456+00:00'
        pmm.qan_report(api, 'native', fixture)
        reports = [call.args[1] for call in api.call.call_args_list if call.args[0].endswith('getReport')]
        self.assertEqual(reports[-1]['period_start_from'], '2026-12-01T00:00:00+00:00')
        for bad in ['no-query', 'no-time', 'no-rows', 'wrong-rows', 'no-lock', 'no-example', 'wrong-schema', 'no-details']:
            responses.clear(); responses.update(copy.deepcopy(original))
            rows = responses['/v1/qan/metrics:getReport']['rows']
            if bad == 'no-query':
                rows.clear()
            elif bad == 'no-time':
                rows[0]['metrics']['query_time']['stats']['sum'] = 0
            elif bad == 'no-rows':
                rows[0]['metrics']['rows_examined']['stats']['sum'] = 0
            elif bad == 'wrong-rows':
                rows[0]['metrics']['rows_examined']['stats']['sum'] = 5
            elif bad == 'no-lock':
                rows[1]['metrics']['lock_time']['stats']['sum'] = 0
            elif bad == 'no-example':
                responses['/v1/qan/query:getExample']['query_examples'].clear()
            elif bad == 'wrong-schema':
                responses['/v1/qan/query:getExample']['query_examples'][0]['schema'] = 'unrelated'
            else:
                responses['/v1/qan:getMetrics']['metrics'].clear()
            with self.subTest(bad=bad), self.assertRaises(pmm.CheckFailed):
                pmm.qan_report(api, 'native', fixture)

    def test_actions_use_literal_or_placeholder_contract_and_reject_failures(self):
        fixture = {'schema': 'wb_pmm_token', 'table': 'orders_token'}
        for count in [0, 1]:
            api = Mock()
            active = {}
            def call(path, body=None):
                if path.endswith('explainFingerprint'):
                    return {'explain_fingerprint': 'SELECT * FROM orders_token LIMIT 15', 'placeholders_count': count}
                if path.endswith('startServiceAction'):
                    kind = next(iter(body)); active['kind'] = kind; return {kind: {'action_id': 'a'}}
                return {'done': True, 'output': self.action_payload(active['kind'])}
            api.call.side_effect = call
            self.assertEqual(len(pmm.actions(api, 's', 'q', fixture)), 6)
            starts = [c.args[1] for c in api.call.call_args_list if c.args[0].endswith('startServiceAction')]
            self.assertEqual(starts[0]['mysql_explain']['placeholders'], ['15'] * count)
            for response in [{'done': True, 'error': 'failed', 'output': 'partial'}, {'done': True, 'output': ''}]:
                api.call.side_effect = lambda path, body=None: response if path == '/v1/actions/a' else call(path, body)
                with self.assertRaises(pmm.CheckFailed):
                    pmm.actions(api, 's', 'q', fixture)

    @staticmethod
    def action_payload(kind):
        table = 'orders_token'
        if kind == 'mysql_show_create_table':
            return f'CREATE TABLE `{table}` (`id` INT PRIMARY KEY,`score` INT)'
        if kind == 'mysql_show_index':
            return json.dumps([['Table', 'Key_name'], [table, 'PRIMARY'], [table, 'score']])
        if kind == 'mysql_show_table_status':
            return json.dumps([['Name', 'Rows'], [table, 500]])
        if kind == 'mysql_explain':
            body = f'id |select_type |table |rows\n1 |SIMPLE |{table} |500 |ALL'
        elif kind == 'mysql_explain_json':
            body = json.dumps({'query_block': {'table': {'table_name': table, 'rows_examined_per_scan': 500}}})
        else:
            body = json.dumps([['table', 'rows'], [table, 500]])
        return json.dumps({'explain_result': base64.b64encode(body.encode()).decode(),
                           'explained_query': f'SELECT id FROM {table} LIMIT 15'})

    def test_partial_or_wrong_action_payload_cannot_pass(self):
        fixture = {'schema': 'wb_pmm_token', 'table': 'orders_token'}
        kinds = ['mysql_explain', 'mysql_explain_json', 'mysql_explain_traditional_json',
                 'mysql_show_create_table', 'mysql_show_index', 'mysql_show_table_status']
        for kind in kinds:
            valid = self.action_payload(kind)
            pmm.validate_action(kind, valid, fixture)
            for invalid in ['{}', '[]', 'partial output', valid.replace('orders_token', 'another_table')]:
                with self.subTest(kind=kind, invalid=invalid[:40]), self.assertRaises(pmm.CheckFailed):
                    pmm.validate_action(kind, invalid, fixture)
        invalid_plan = json.loads(self.action_payload('mysql_explain_json'))
        invalid_plan['explain_result'] = base64.b64encode(b'{"query_block":{}}').decode()
        with self.assertRaises(pmm.CheckFailed):
            pmm.validate_action('mysql_explain_json', json.dumps(invalid_plan), fixture)

    def test_registration_keeps_secrets_out_of_arguments_and_no_implicit_replacement(self):
        password = self.private('db-password', 'database-secret')
        config = dict(service_name='native', node_id='n', pmm_agent_id='p', address='localhost',
                      port=4837, username='pmm', password_file=str(password), query_source='perfschema')
        result = pmm.registration(config)
        self.assertEqual(result['password'], 'database-secret')
        self.assertNotIn('password_file', result)
        self.assertEqual(result['disable_collectors'], ['engine_tokudb_status', 'heartbeat'])
        self.assertTrue(result['qan_mysql_perfschema'])
        api = Mock(); api.call.return_value = {'mysql': [{'service_name': 'native'}]}
        with self.assertRaises(pmm.CheckFailed):
            pmm.register(api, config)
        self.assertEqual(api.call.call_count, 1)
        if os.name == 'posix':
            password.chmod(0o644)
            with self.assertRaises(pmm.CheckFailed):
                pmm.registration(config)

    def test_failed_run_overwrites_prior_success_without_error_or_password_disclosure(self):
        output = self.root / 'report.json'; output.write_text('{"passed":true}')
        password = self.private('password', 'sensitive-password')
        with patch.object(pmm, 'API', side_effect=RuntimeError('sensitive-password')), \
             contextlib.redirect_stdout(io.StringIO()) as stdout:
            code = pmm.main(['verify', '--url', 'https://localhost', '--password-file', str(password),
                             '--service', 'native', '--output', str(output)])
        self.assertEqual(code, 1)
        self.assertFalse(json.loads(output.read_text())['passed'])
        self.assertNotIn('sensitive-password', stdout.getvalue() + output.read_text())

    def test_corrupt_offline_image_fails_under_python_optimization(self):
        archive = self.root / 'bad.docker'; archive.write_bytes(b'not the official archive')
        result = subprocess.run([sys.executable, '-O', str(Path(pmm.__file__)), 'verify-image',
                                 '--archive', str(archive)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 1)
        self.assertFalse(json.loads(result.stdout)['passed'])


if __name__ == '__main__':
    unittest.main()
