#!/usr/bin/env python3
"""Seed both comparison servers through the same public HTTP API."""
import base64
import json
import os
import sys
import urllib.error
import urllib.request

BASE = sys.argv[1].rstrip('/')
AUTH = base64.b64encode(f"{os.environ['GRAFANA_ADMIN_USER']}:{os.environ['GRAFANA_ADMIN_PASSWORD']}".encode()).decode()


failures = []


def request(method, path, body):
    data = json.dumps(body).encode()
    req = urllib.request.Request(BASE + path, data=data, method=method, headers={
        'Authorization': 'Basic ' + AUTH,
        'Content-Type': 'application/json',
        # A provisioned rule is read only in the interface, and the flows edit this one.
        'X-Disable-Provenance': 'true',
    })
    try:
        with urllib.request.urlopen(req, timeout=30) as response:
            return json.load(response)
    except urllib.error.HTTPError as error:
        # Include the server response, but never the Authorization header.
        print(f'{method} {path}: HTTP {error.code}: {error.read().decode()}', file=sys.stderr)
        failures.append(f'{method} {path}: HTTP {error.code}')
        return {}


def main():
    # Sample data, so names that differ by installation do not count as differences.
    request('PUT', '/api/org', {'name': 'Main Org.'})
    if BASE.endswith(':3001'):
        request('PUT', '/api/user', {'name': 'Preview', 'login': os.environ['GRAFANA_ADMIN_USER'],
                                     'email': os.environ['GRAFANA_ADMIN_USER']})
    request('POST', '/api/folders', {'uid': 'compare-folder', 'title': 'Comparison'})
    request('POST', '/api/datasources', {
        'name': 'Comparison TestData', 'uid': 'compare-testdata', 'type': 'testdata',
        'access': 'proxy', 'isDefault': True,
    })
    request('POST', '/api/datasources', {
        'name': 'Comparison Prometheus', 'uid': 'compare-prometheus', 'type': 'prometheus',
        'access': 'proxy', 'url': os.environ.get('PROMETHEUS_URL', 'http://prometheus:9090'),
    })
    request('POST', '/api/v1/provisioning/contact-points', {
        'uid': 'compare-contact', 'name': 'Comparison contact', 'type': 'email',
        'settings': {'addresses': 'compare@example.invalid'},
    })
    request('POST', '/api/v1/provisioning/alert-rules', {
        'uid': 'compare-alert', 'title': 'Comparison alert', 'folderUID': 'compare-folder',
        'ruleGroup': 'Comparison rules', 'condition': 'A', 'noDataState': 'NoData',
        'execErrState': 'Error', 'for': '5m', 'data': [{
            'refId': 'A', 'datasourceUid': 'compare-testdata',
            'relativeTimeRange': {'from': 600, 'to': 0},
            'model': {'refId': 'A', 'scenarioId': 'csv_content',
                      'csvContent': 'time,value\n2024-01-01T00:00:00Z,1',
                      'datasource': {'type': 'testdata', 'uid': 'compare-testdata'}},
        }],
    })
    request('POST', '/api/library-elements', {
        'uid': 'compare-library', 'name': 'Comparison library panel', 'kind': 1,
        'folderUid': 'compare-folder',
        'model': {'type': 'timeseries', 'title': 'Comparison library panel', 'targets': []},
    })
    request('POST', '/api/dashboards/db', {
        'folderUid': 'compare-folder', 'overwrite': True,
        'dashboard': {
            'uid': 'compare-dashboard', 'title': 'Comparison Dashboard', 'schemaVersion': 39,
            'timezone': 'utc', 'time': {'from': '2024-01-01T00:00:00Z', 'to': '2024-01-01T01:00:00Z'},
            'panels': [{'id': 1, 'title': 'Fixed data', 'type': 'timeseries',
                        'gridPos': {'h': 8, 'w': 24, 'x': 0, 'y': 0},
                        'datasource': {'type': 'testdata', 'uid': 'compare-testdata'},
                        'targets': [{'refId': 'A', 'scenarioId': 'csv_content',
                                     'csvContent': 'time,value\n2024-01-01T00:00:00Z,1\n2024-01-01T00:30:00Z,2'}]}],
            'templating': {'list': [{'name': 'environment', 'type': 'custom', 'query': 'dev,prod',
                                     'current': {'text': 'dev', 'value': 'dev'}}]},
        },
    })
    request('POST', '/api/playlists', {'name': 'Comparison playlist', 'interval': '5m', 'items': [
        {'type': 'dashboard_by_uid', 'value': 'compare-dashboard'}]})
    request('POST', '/api/annotations', {'dashboardUID': 'compare-dashboard', 'time': 1704069000000,
                                       'text': 'Comparison annotation', 'tags': ['comparison']})
    print(f'Seeded {BASE}: 1 folder, 2 datasources, 1 contact point, 1 alert rule, 1 library panel, 1 dashboard, 1 playlist, 1 annotation')


if __name__ == '__main__':
    main()
    if failures:
        print(f'{len(failures)} seed requests failed', file=sys.stderr)
        sys.exit(1)
