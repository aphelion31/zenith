#!/usr/bin/env python3
"""Fill a fresh Zenith over its API with believable sample data for screenshots and a video.

Caller: scripts/demo/record.sh, or by hand. Usage: seed.py [url]   (default http://127.0.0.1:3300)
Signs in with the service account token in ZENITH_TOKEN, or not at all behind scripts/preview.sh.
Everything it draws comes from the built-in test data source with fixed values, so the pictures are
the same each time. Running it again updates the dashboards and leaves the rest as it is.
"""
import json
import math
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

BASE = (sys.argv[1] if len(sys.argv) > 1 else "http://127.0.0.1:3300").rstrip("/")
SOURCE = {"type": "testdata", "uid": "demo"}
failed = []


def send(path, body, method="POST", form=False, **extra):
    """Posts one thing. What is already there counts as done."""
    data = urllib.parse.urlencode(body).encode() if form else json.dumps(body).encode()
    kind = "application/x-www-form-urlencoded" if form else "application/json"
    headers = {"content-type": kind, "origin": BASE, **extra}
    if os.environ.get("ZENITH_TOKEN"):
        headers["authorization"] = "Bearer " + os.environ["ZENITH_TOKEN"]
    request = urllib.request.Request(BASE + path, data, headers, method=method)
    try:
        with urllib.request.urlopen(request, timeout=60) as reply:
            return reply.status
    except urllib.error.HTTPError as error:
        said = error.read().decode(errors="replace")[:200]
        if error.code not in (409, 412) and "already" not in said:
            failed.append(f"{method} {path}: {error.code} {said}")
        return error.code


def wave(base, swing, period=9, count=48, climb=0.0, shift=0):
    """A calm, repeatable curve."""
    return ",".join(
        str(round(base + climb * i + swing * math.sin((i + shift) / period * 6.283)
                  + swing / 4 * math.sin((i + shift) / 2.3), 1))
        for i in range(count))


def numbers(values, name="", ref="A"):
    return {"refId": ref, "datasource": SOURCE, "scenarioId": "csv_metric_values",
            "stringInput": values, "alias": name}


def several(*named):
    return [numbers(values, name, "ABCDEFGH"[i]) for i, (name, values) in enumerate(named)]


def table(content):
    return [{"refId": "A", "datasource": SOURCE, "scenarioId": "csv_content", "csvContent": content}]


def scenario(name, **more):
    return [{"refId": "A", "datasource": SOURCE, "scenarioId": name, **more}]


def steps(*pairs):
    return {"mode": "absolute", "steps": [{"color": color, "value": value} for value, color in pairs]}


GOOD_UP = steps((None, "red"), (95, "orange"), (99, "green"))
GOOD_LOW = steps((None, "green"), (70, "orange"), (85, "red"))
UP_DOWN = [{"type": "value", "options": {"0": {"text": "Down", "color": "red"},
                                        "1": {"text": "Up", "color": "green"}}}]


def panel(kind, title, targets, width, height=8, unit="short", options=None, **defaults):
    return {"type": kind, "title": title, "targets": targets, "width": width, "height": height,
            "datasource": SOURCE, "options": options or {},
            "fieldConfig": {"defaults": {"unit": unit, **defaults}, "overrides": []}}


def board(uid, title, folder, tags, panels, variables=()):
    """Places the panels left to right and top to bottom."""
    x = y = tall = 0
    for number, item in enumerate(panels, 1):
        width, height = item.pop("width"), item.pop("height")
        if x + width > 24:
            x, y, tall = 0, y + tall, 0
        item["id"] = number
        item["gridPos"] = {"x": x, "y": y, "w": width, "h": height}
        x, tall = x + width, max(tall, height)
    dashboard = {"uid": uid, "title": title, "tags": tags, "panels": panels,
                 "templating": {"list": list(variables)}, "time": {"from": "now-6h", "to": "now"},
                 "graphTooltip": 1}
    send("/api/dashboards/db", {"dashboard": dashboard, "folderUid": folder, "overwrite": True})


def dashboards():
    region = {"name": "region", "label": "Region", "type": "custom", "query": "Jakarta,Surabaya,Singapore",
              "current": {"value": "Jakarta", "text": "Jakarta"}}
    board("demo-shop", "Web shop overview", "demo-shop-folder", ["demo", "shop"], [
        panel("stat", "Orders today", [numbers(wave(1180, 60, climb=6))], 6, 5,
              options={"graphMode": "area"}),
        panel("stat", "Revenue today", [numbers(wave(84000, 3000, climb=420))], 6, 5, "currencyUSD",
              options={"graphMode": "area"}),
        panel("stat", "Checkout success", [numbers(wave(99.3, 0.3))], 6, 5, "percent",
              thresholds=GOOD_UP),
        panel("gauge", "Error budget left", [numbers("72")], 6, 5, "percent",
              thresholds=steps((None, "red"), (25, "orange"), (50, "green")), min=0, max=100),
        panel("timeseries", "Requests per second in $region", several(
            ("web", wave(420, 70)), ("api", wave(290, 40, shift=3)), ("mobile", wave(160, 30, shift=6))),
              16, 9, "reqps", custom={"fillOpacity": 12, "lineWidth": 2}),
        panel("piechart", "Sales by category", table(
            "category,sales\nElectronics,42\nHome,27\nFashion,19\nBooks,12\n"), 8, 9,
              options={"pieType": "donut", "reduceOptions": {"values": True}}),
        panel("barchart", "Orders per day", table(
            "day,orders\nMon,820\nTue,932\nWed,901\nThu,1034\nFri,1290\nSat,1520\nSun,1180\n"), 12),
        panel("table", "Slowest endpoints", table(
            "endpoint,p95 ms,errors %\n/api/checkout,412,0.4\n/api/search,268,0.1\n"
            "/api/cart,151,0.0\n/api/catalogue,97,0.0\n"), 12),
    ], [region])

    board("demo-hosts", "Hosts", "demo-platform", ["demo", "platform"], [
        panel("timeseries", "CPU", several(
            ("web-1", wave(38, 9)), ("web-2", wave(44, 8, shift=4)), ("db-1", wave(66, 12, period=17))),
              12, 8, "percent", thresholds=GOOD_LOW, custom={"thresholdsStyle": {"mode": "dashed"}}),
        panel("timeseries", "Memory", several(
            ("web-1", wave(58, 3)), ("web-2", wave(61, 4, shift=5)), ("db-1", wave(76, 2, climb=0.1))),
              12, 8, "percent", custom={"fillOpacity": 20}),
        panel("bargauge", "Disk used", several(
            ("web-1", "41"), ("web-2", "38"), ("db-1", "83"), ("batch-1", "22")), 8, 8, "percent",
              thresholds=GOOD_LOW, min=0, max=100, options={"orientation": "horizontal"}),
        panel("state-timeline", "Service state", several(
            ("web", "1,1,1,1,1,1,1,1,1,1,1,1"), ("api", "1,1,1,0,1,1,1,1,1,1,1,1"),
            ("mailer", "1,1,1,1,1,1,0,0,1,1,1,1")), 16, 8, mappings=UP_DOWN,
              options={"showValue": "never"}),
        panel("heatmap", "Latency over time", scenario("linear_heatmap_bucket_data"), 12, 8),
        panel("flamegraph", "CPU profile", scenario("flame_graph"), 12, 8),
    ])

    board("demo-payments", "Payments", "demo-shop-folder", ["demo", "payments"], [
        panel("stat", "Captured", [numbers(wave(61200, 1800, climb=300))], 8, 5, "currencyUSD",
              options={"graphMode": "area"}),
        panel("stat", "Declined", [numbers(wave(1.8, 0.4))], 8, 5, "percent",
              thresholds=steps((None, "green"), (3, "orange"), (5, "red"))),
        panel("stat", "Gateway", [numbers("1")], 8, 5, mappings=UP_DOWN),
        panel("timeseries", "Payments per minute", several(
            ("card", wave(52, 11)), ("bank transfer", wave(31, 7, shift=2)), ("wallet", wave(22, 5, shift=7))),
              24, 9, custom={"drawStyle": "bars", "stacking": {"mode": "normal"}, "fillOpacity": 60}),
        panel("table", "Providers", table(
            "provider,share %,latency ms,status\nAcme Pay,54,182,Up\nNorthwind,31,240,Up\n"
            "Globex,15,310,Degraded\n"), 24, 6),
    ])

    board("demo-logs", "Logs and traces", "demo-platform", ["demo", "platform"], [
        panel("timeseries", "Log lines per minute", several(
            ("info", wave(120, 20)), ("warning", wave(14, 5, shift=3)), ("error", wave(4, 2, shift=5))),
              24, 7),
        panel("logs", "Shop log", scenario("logs", lines=18, labels="service=shop"), 24, 9,
              options={"showTime": True, "enableLogDetails": True}),
        panel("traces", "One checkout", scenario("trace"), 12, 10),
        panel("nodeGraph", "Service map", scenario("node_graph"), 12, 10),
    ])

    board("demo-map", "Business map", "demo-shop-folder", ["demo", "business"], [
        panel("geomap", "Customers by country", table(
            "country,customers\nIndonesia,4200\nSingapore,1200\nMalaysia,900\nJapan,760\n"
            "Australia,540\nIndia,480\nUnited States,310\nGermany,120\n"), 24, 14),
        panel("barchart", "Customers by city", table(
            "city,customers\nJakarta,2100\nSurabaya,980\nBandung,640\nSingapore,1200\n"), 16, 8),
        panel("text", "About this map", [], 8, 8, options={
            "mode": "markdown",
            "content": "### Where customers are\n\nRefreshed nightly from the orders database.\n\n"
                       "- Indonesia leads by a wide margin\n- Japan grew fastest this quarter\n"}),
    ])


def alerts():
    def rule(uid, title, group, values, above, wait="0s", **more):
        return {
            "uid": uid, "folderUID": "demo-platform", "ruleGroup": group, "title": title, "condition": "C",
            "for": wait, "noDataState": "NoData", "execErrState": "Error",
            "labels": {"team": "platform", "severity": "warning"},
            "annotations": {"summary": title},
            "data": [
                {"refId": "A", "datasourceUid": "demo", "relativeTimeRange": {"from": 600, "to": 0},
                 "model": {"scenarioId": "csv_metric_values", "stringInput": values}},
                {"refId": "B", "datasourceUid": "__expr__",
                 "model": {"type": "reduce", "expression": "A", "reducer": "last"}},
                {"refId": "C", "datasourceUid": "__expr__", "model": {
                    "type": "threshold", "expression": "B",
                    "conditions": [{"evaluator": {"type": "gt", "params": [above]}}]}},
            ],
            **more,
        }

    send("/api/v1/provisioning/contact-points", {
        "uid": "demo-mail", "name": "Shop on call", "type": "email",
        "settings": {"addresses": "on-call@example.test"}})
    send("/api/v1/provisioning/contact-points", {
        "uid": "demo-hook", "name": "Incident room", "type": "webhook",
        "settings": {"url": "http://127.0.0.1:9/incidents"}})
    send("/api/v1/provisioning/policies", {
        "receiver": "Shop on call",
        "routes": [{"receiver": "Incident room", "object_matchers": [["severity", "=", "critical"]]}]}, "PUT")
    free = {"X-Disable-Provenance": "true"}
    for one in [
        rule("demo-disk", "Disk almost full on db-1", "hosts", "81,83,93", 90),
        rule("demo-errors", "Checkout error rate high", "shop", "2,4,9", 5),
        rule("demo-latency", "Search latency rising", "shop", "240,300,520", 400, "1h"),
        rule("demo-lag", "Replica lag", "database", "1,2,1", 30),
        rule("demo-mail-queue", "Mail queue growing", "shop", "3,4,2", 50),
        rule("demo-idle", "Idle batch workers", "hosts", "1", 5, isPaused=True),
    ]:
        send("/api/v1/provisioning/alert-rules", one, **free)
    stamp = lambda at: time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(at))
    now = time.time()
    send("/api/alertmanager/grafana/api/v2/silences", {
        "matchers": [{"name": "alertname", "value": "Disk almost full on db-1", "isRegex": False}],
        "comment": "Volume is being resized", "createdBy": "demo",
        "startsAt": stamp(now), "endsAt": stamp(now + 6 * 3600)})


def extras():
    now = int(time.time() * 1000)
    for ago, text, tags in [(5 * 3600, "Release 4.2 of the shop", ["deploy"]),
                            (3 * 3600, "Payment provider slow", ["incident"]),
                            (3600, "Cache resized", ["change"])]:
        send("/api/annotations", {"dashboardUID": "demo-shop", "time": now - ago * 1000,
                                  "text": text, "tags": tags})
    send("/api/library-elements", {
        "uid": "demo-success", "name": "Checkout success", "kind": 1, "folderUid": "demo-shop-folder",
        "model": panel("stat", "Checkout success", [numbers(wave(99.3, 0.3))], 6, 5, "percent",
                       thresholds=GOOD_UP)})
    send("/api/notebooks", {"title": "Checkout slowdown, what we saw", "folderUid": "demo-shop-folder", "cells": [
        {"text": "## Checkout slowdown\n\nLatency rose after the payment provider changed region."},
        {"query": True, "source": "demo", "view": "chart", "text": wave(260, 40, climb=4)},
        {"text": "**Next step:** move the retry budget to the queue."},
    ]})
    send("/api/playlists", {"name": "Office wall", "interval": "30s", "items": [
        {"type": "dashboard_by_uid", "value": uid} for uid in ["demo-shop", "demo-hosts", "demo-payments"]]})
    for title, values in [("Requests per second", wave(420, 70)), ("Checkout success", wave(99.3, 0.3))]:
        send("/explore", {"source": "demo", "q": values, "view": "chart", "from": "now-6h", "to": "now",
                          "title": title, "shared": "on", "action": "save"}, form=True)


def main():
    send("/api/datasources", {"name": "Shop metrics", "uid": "demo", "type": "testdata", "isDefault": True})
    send("/api/folders", {"uid": "demo-business", "title": "Business"})
    send("/api/folders", {"uid": "demo-shop-folder", "title": "Web shop", "parentUid": "demo-business"})
    send("/api/folders", {"uid": "demo-platform", "title": "Platform"})
    dashboards()
    alerts()
    extras()
    for line in failed:
        print(line, file=sys.stderr)
    print(f"seeded {BASE}" + (f", {len(failed)} requests failed" if failed else ""))
    sys.exit(1 if failed else 0)


main()
