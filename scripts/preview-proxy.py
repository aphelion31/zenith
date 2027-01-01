#!/usr/bin/env python3
"""Stand in for Orbit in front of a preview: sign the SSO ticket of every request, then add sample data.

Caller: scripts/preview.sh. Usage: preview-proxy.py <port> <upstream-port> <superadmin|user>
Reads ZENITH_SSO_SECRET. Listens on 127.0.0.1 only. Never point it at a real Zenith.
"""
import base64
import hashlib
import hmac
import http.client
import json
import os
import socket
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

port, upstream, role = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
secret = os.environ["ZENITH_SSO_SECRET"].encode()
HOSTS = {f"127.0.0.1:{port}", f"localhost:{port}"}
DROP = {"host", "connection", "x-orbit-sso", "x-forwarded-host", "transfer-encoding"}


def ticket(as_role):
    claims = {"email": f"{as_role}@preview.test", "name": "Preview", "role": as_role,
              "exp": int(time.time()) + 60, "nonce": os.urandom(8).hex()}
    payload = base64.urlsafe_b64encode(json.dumps(claims).encode()).rstrip(b"=")
    return f"{payload.decode()}.{hmac.new(secret, payload, hashlib.sha256).hexdigest()}"


def forward(method, path, headers, body):
    conn = http.client.HTTPConnection("127.0.0.1", upstream, timeout=60)
    try:
        conn.request(method, path, body, headers)
        reply = conn.getresponse()
        return reply.status, reply.getheaders(), reply.read()
    finally:
        conn.close()


class Proxy(BaseHTTPRequestHandler):
    def handle_one(self):
        # A page of another site must not reach the preview by pointing its own name at 127.0.0.1.
        host = self.headers.get("host", "")
        if host not in HOSTS:
            return self.send_error(403)
        headers = {k: v for k, v in self.headers.items() if k.lower() not in DROP}
        headers.update({"host": host, "x-forwarded-host": host, "x-orbit-sso": ticket(role)})
        if self.headers.get("upgrade", "").lower() == "websocket":
            return self.tunnel(headers)
        body = self.rfile.read(int(self.headers.get("content-length") or 0))
        status, replied, data = forward(self.command, self.path, headers, body)
        self.send_response(status)
        for key, value in replied:
            if key.lower() not in {"transfer-encoding", "connection", "content-length", "date", "server"}:
                self.send_header(key, value)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)

    def tunnel(self, headers):
        """A WebSocket: the request is passed on, then bytes both ways until either side closes."""
        headers["connection"] = "Upgrade"
        head = f"{self.command} {self.path} HTTP/1.1\r\n" + "".join(f"{k}: {v}\r\n" for k, v in headers.items())
        with socket.create_connection(("127.0.0.1", upstream)) as server:
            server.sendall((head + "\r\n").encode("latin-1"))

            def pipe(read, write, other):
                try:
                    while data := read(65536):
                        write(data)
                except OSError:
                    pass
                finally:
                    try:
                        other.shutdown(socket.SHUT_RDWR)
                    except OSError:
                        pass

            back = threading.Thread(target=pipe, args=(server.recv, self.connection.sendall, self.connection))
            back.start()
            pipe(self.rfile.read1, server.sendall, server)
            back.join()
        self.close_connection = True

    do_GET = do_HEAD = do_POST = do_PUT = do_PATCH = do_DELETE = handle_one

    def log_message(self, *args):
        pass


def api(path, body, method="POST"):
    headers = {"content-type": "application/json", "x-orbit-sso": ticket("superadmin")}
    status, _, data = forward(method, path, headers, json.dumps(body))
    if status >= 300:
        print(f"sample data: {path} answered {status}: {data.decode(errors='replace')[:200]}", file=sys.stderr)


def rule(uid, title, group, numbers, threshold, **more):
    return {
        "uid": uid, "folderUID": "infra", "ruleGroup": group, "title": title, "condition": "C", "for": "0s",
        "noDataState": "NoData", "execErrState": "Error", "labels": {"team": "platform", "severity": "warning"},
        "annotations": {"summary": f"{title} on a preview host with a rather long summary that has to wrap"},
        "data": [
            {"refId": "A", "datasourceUid": "sample", "relativeTimeRange": {"from": 600, "to": 0},
             "model": {"scenarioId": "csv_metric_values", "stringInput": numbers}},
            {"refId": "B", "datasourceUid": "__expr__", "model": {"type": "reduce", "expression": "A", "reducer": "last"}},
            {"refId": "C", "datasourceUid": "__expr__", "model": {
                "type": "threshold", "expression": "B",
                "conditions": [{"evaluator": {"type": "gt", "params": [threshold]}}]}},
        ],
        **more,
    }


def seed():
    for _ in range(60):
        try:
            if forward("GET", "/health", {}, None)[0] == 200:
                break
        except OSError:
            pass
        time.sleep(1)
    else:
        return print("the preview does not answer, see its log in ~/deploy-logs", file=sys.stderr)
    api("/api/datasources", {"name": "Sample data", "uid": "sample", "type": "testdata", "isDefault": True})
    api("/api/folders", {"uid": "infra", "title": "Infrastructure"})
    panel = {"id": 1, "type": "timeseries", "title": "Requests", "gridPos": {"x": 0, "y": 0, "w": 24, "h": 8},
             "targets": [{"refId": "A", "scenarioId": "random_walk"}]}
    api("/api/dashboards/db", {"dashboard": {"uid": "sample", "title": "Sample", "panels": [panel]},
                               "folderUid": "infra"})
    api("/api/v1/provisioning/contact-points", {
        "uid": "ops-hook", "name": "Platform on call", "type": "webhook",
        "settings": {"url": "http://127.0.0.1:9/hook"}})
    api("/api/v1/provisioning/contact-points", {
        "uid": "ops-mail", "name": "Platform on call", "type": "email",
        "settings": {"addresses": "platform-on-call@preview.test"}})
    api("/api/v1/provisioning/mute-timings", {
        "name": "Weekends", "time_intervals": [{"weekdays": ["saturday", "sunday"], "location": "Asia/Jakarta"}]})
    api("/api/v1/provisioning/policies", {
        "receiver": "Platform on call",
        "routes": [{"object_matchers": [["team", "=", "platform"]], "repeat_interval": "1h",
                    "mute_time_intervals": ["Weekends"],
                    "routes": [{"object_matchers": [["severity", "=", "critical"]], "group_wait": "10s"}]}]}, "PUT")
    api("/api/v1/provisioning/templates/short", {"template": '{{ define "short" }}{{ len .Alerts }} alerts{{ end }}'},
        "PUT")
    for uid, title, group, numbers, threshold in [
        ("disk", "Disk almost full on the primary database host", "disk", "91,93,97", 90),
        ("lag", "Replica lag", "database", "1,2,1", 30),
        ("errors", "Error rate", "api", "2,3,12", 5),
    ]:
        api("/api/v1/provisioning/alert-rules", rule(uid, title, group, numbers, threshold))
    api("/api/v1/provisioning/alert-rules", rule("idle", "Idle workers", "api", "1", 5, isPaused=True))
    now = time.time()
    stamp = lambda at: time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(at))
    api("/api/alertmanager/grafana/api/v2/silences", {
        "matchers": [{"name": "alertname", "value": "Error rate"}], "comment": "Known, a fix is on the way",
        "startsAt": stamp(now), "endsAt": stamp(now + 7200)})


server = ThreadingHTTPServer(("127.0.0.1", port), Proxy)
# The UI comparison seeds both sides itself, so it turns the sample data off.
if os.environ.get("PREVIEW_SEED") != "0":
    threading.Thread(target=seed, daemon=True).start()
print(f"preview: http://127.0.0.1:{port}/alerting  (signed in as {role}, Ctrl-C removes it)", flush=True)
try:
    server.serve_forever()
except KeyboardInterrupt:
    pass
