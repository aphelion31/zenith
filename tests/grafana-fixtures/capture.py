#!/usr/bin/env python3
"""Record pinned Grafana boot responses from an isolated CI service."""
import base64
import json
import time
import urllib.error
import urllib.request
from pathlib import Path

BASE = 'http://127.0.0.1:3000'
PASSWORD = 'fixture-only-password'


def request(method, path, user='admin', body=None):
    token = base64.b64encode(f'{user}:{PASSWORD}'.encode()).decode()
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(BASE + path, data=data, method=method, headers={
        'Authorization': 'Basic ' + token, 'Content-Type': 'application/json',
    })
    with urllib.request.urlopen(req, timeout=30) as response:
        return json.load(response)


def main():
    for attempt in range(60):
        try:
            request('GET', '/api/health')
            break
        except (OSError, urllib.error.URLError):
            if attempt == 59:
                raise
            time.sleep(2)
    for role in ('Viewer', 'Editor', 'Admin'):
        login = 'fixture-' + role.lower()
        created = request('POST', '/api/admin/users', body={
            'name': login, 'email': login + '@example.invalid', 'login': login, 'password': PASSWORD,
        })
        request('PATCH', '/api/org/users/' + str(created['id']), body={'role': role})
    out = Path('fixtures')
    out.mkdir(exist_ok=True)
    for role, login in [('viewer', 'fixture-viewer'), ('editor', 'fixture-editor'),
                        ('org-admin', 'fixture-admin'), ('server-admin', 'admin')]:
        boot = request('GET', '/bootdata', login)
        settings = request('GET', '/api/frontend/settings', login)
        # Accounts are synthetic. Never publish secrets from the service configuration.
        def scrub(value):
            if isinstance(value, dict):
                return {k: ('[redacted]' if any(x in k.lower() for x in ('password', 'secret', 'token', 'apikey', 'api_key')) else scrub(v)) for k, v in value.items()}
            if isinstance(value, list):
                return [scrub(v) for v in value]
            return value
        result = {'navTree': boot.get('navTree'), 'user': boot.get('user'), 'settings': settings}
        (out / (role + '.json')).write_text(json.dumps(scrub(result), indent=2, sort_keys=True) + '\n')


if __name__ == '__main__':
    main()
