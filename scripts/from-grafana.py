#!/usr/bin/env python3
"""Purpose: Copy the content of a running Grafana into a running Zenith, over both HTTP APIs.
Caller: Operators: `scripts/from-grafana.py <grafana-url> <zenith-url>`.
Dependencies: Python 3 alone. GRAFANA_TOKEN (or GRAFANA_USER and GRAFANA_PASSWORD) and ZENITH_TOKEN,
a token of an Admin service account, in the environment.
Main functions: folders, data sources, library panels, dashboards, alerting.
Side effects: Creates objects in Zenith. Leaves what is already there, and Grafana, unchanged.
"""

import base64
import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request


class Server:
    def __init__(self, url, authorization):
        self.url, self.authorization = url.rstrip("/"), authorization

    def call(self, method, path, body=None):
        request = urllib.request.Request(
            self.url + path,
            data=None if body is None else json.dumps(body).encode(),
            method=method,
            headers={
                "Authorization": self.authorization,
                "Content-Type": "application/json",
                # What is copied stays editable.
                "X-Disable-Provenance": "true",
            },
        )
        with urllib.request.urlopen(request, timeout=60) as answer:
            text = answer.read()
        return json.loads(text) if text else None


failed = []


def put(what, send):
    """Runs one write. One that is already there is left alone, any other refusal is listed."""
    try:
        send()
        print("copied", what)
    except urllib.error.HTTPError as error:
        reason = error.read().decode(errors="replace")[:200]
        if error.code in (409, 412) or "already exists" in reason:
            print("kept", what)
        else:
            failed.append(f"{what}: {error.code} {reason}")


def quote(part):
    return urllib.parse.quote(part, safe="")


def folders(source, target, parent=None):
    page = 1
    while True:
        query = f"limit=500&page={page}" + (f"&parentUid={quote(parent)}" if parent else "")
        found = source.call("GET", f"/api/folders?{query}")
        for folder in found:
            body = {"uid": folder["uid"], "title": folder["title"]}
            if parent:
                body["parentUid"] = parent
            put(f"folder {folder['title']}", lambda: target.call("POST", "/api/folders", body))
            folders(source, target, folder["uid"])
        if len(found) < 500:
            return
        page += 1


def data_sources(source, target):
    for item in source.call("GET", "/api/datasources"):
        full = source.call("GET", f"/api/datasources/uid/{quote(item['uid'])}")
        secrets = sorted(name for name, set_ in (full.pop("secureJsonFields", None) or {}).items() if set_)
        for key in ("id", "orgId", "version", "readOnly"):
            full.pop(key, None)
        put(f"data source {full['name']}", lambda: target.call("POST", "/api/datasources", full))
        if secrets:
            print(f"  enter by hand in {full['name']}: {', '.join(secrets)}")


def library_panels(source, target):
    page = 1
    while True:
        found = source.call("GET", f"/api/library-elements?perPage=100&page={page}")["result"]["elements"]
        for item in found:
            body = {key: item.get(key) for key in ("uid", "name", "model", "kind", "folderUid")}
            put(f"library panel {item['name']}", lambda: target.call("POST", "/api/library-elements", body))
        if len(found) < 100:
            return
        page += 1


def dashboards(source, target):
    page = 1
    while True:
        found = source.call("GET", f"/api/search?type=dash-db&limit=1000&page={page}")
        for item in found:
            full = source.call("GET", f"/api/dashboards/uid/{quote(item['uid'])}")
            board = full["dashboard"]
            board.pop("id", None)
            body = {"dashboard": board, "folderUid": full["meta"].get("folderUid") or "", "overwrite": False}
            put(f"dashboard {board['title']}", lambda: target.call("POST", "/api/dashboards/db", body))
        if len(found) < 1000:
            return
        page += 1


def renamed(route, names):
    """Grafana's built in receiver is listed under the name of its one integration."""
    if route.get("receiver") == "grafana-default-email" and route["receiver"] not in names:
        route["receiver"] = "email receiver"
    for child in route.get("routes") or []:
        renamed(child, names)


def alerting(source, target):
    base = "/api/v1/provisioning"
    for template in source.call("GET", f"{base}/templates") or []:
        path = f"{base}/templates/{quote(template['name'])}"
        put(f"template {template['name']}", lambda: target.call("PUT", path, {"template": template["template"]}))
    for timing in source.call("GET", f"{base}/mute-timings") or []:
        timing.pop("version", None)
        put(f"mute timing {timing['name']}", lambda: target.call("POST", f"{base}/mute-timings", timing))
    # The export names a contact point as the policies do, the plain list names the integration.
    exported = source.call("GET", f"{base}/contact-points/export?format=json") or {}
    for contact in exported.get("contactPoints") or []:
        name = contact["name"]
        for point in contact["receivers"]:
            hidden = sorted(key for key, value in point["settings"].items() if value == "[REDACTED]")
            if hidden:
                print(f"by hand: contact point {name}, its {', '.join(hidden)} cannot be read")
                continue
            body = {**point, "name": name}
            put(f"contact point {name}", lambda: target.call("POST", f"{base}/contact-points", body))
    groups = sorted({(rule["folderUID"], rule["ruleGroup"]) for rule in source.call("GET", f"{base}/alert-rules")})
    for folder, name in groups:
        path = f"{base}/folder/{quote(folder)}/rule-groups/{quote(name)}"
        group = source.call("GET", path)
        for rule in group["rules"]:
            for key in ("id", "orgID", "updated", "provenance"):
                rule.pop(key, None)
        put(f"rule group {name}", lambda: target.call("PUT", path, group))
    policies = source.call("GET", f"{base}/policies")
    policies.pop("provenance", None)
    renamed(policies, {contact["name"] for contact in exported.get("contactPoints") or []})
    put("notification policies", lambda: target.call("PUT", f"{base}/policies", policies))


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    env = os.environ
    if "GRAFANA_TOKEN" in env:
        grafana = f"Bearer {env['GRAFANA_TOKEN']}"
    else:
        pair = f"{env['GRAFANA_USER']}:{env['GRAFANA_PASSWORD']}".encode()
        grafana = f"Basic {base64.b64encode(pair).decode()}"
    source = Server(sys.argv[1], grafana)
    target = Server(sys.argv[2], f"Bearer {env['ZENITH_TOKEN']}")
    for step in (folders, data_sources, library_panels, dashboards, alerting):
        step(source, target)
    print("not copied: users, teams, permissions, secrets, annotations, history, reports")
    if failed:
        print("\n".join(["failed:", *failed]), file=sys.stderr)
        sys.exit(1)


if __name__ == "__main__":
    main()
