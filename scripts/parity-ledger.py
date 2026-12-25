#!/usr/bin/env python3
"""List every Grafana surface Zenith must cover, as identifiers only.

Usage: scripts/parity-ledger.py <grafana-checkout> > docs/parity/ledger.tsv
Output: kind, identifier, status. No upstream code, text or artwork is copied.
"""
import json
import re
import sys
from pathlib import Path

root = Path(sys.argv[1])
rows = set()


def grep(pattern, *globs):
    for g in globs:
        for f in root.glob(g):
            if f.is_file() and not f.name.endswith(("_test.go", ".test.ts", ".test.tsx")):
                yield from re.findall(pattern, f.read_text(errors="replace"))


spec = json.loads((root / "public/api-merged.json").read_text())
for path, ops in spec["paths"].items():
    rows |= {("api", f"{m.upper()} {path}") for m in ops if m in {"get", "post", "put", "patch", "delete"}}

section = ""
for line in (root / "conf/defaults.ini").read_text().splitlines():
    if m := re.match(r"\[(.+)\]", line):
        section = m[1]
    elif m := re.match(r";?([A-Za-z0-9_]+) *=", line):
        rows.add(("config", f"{section}.{m[1]}"))

rows |= {("toggle", n) for n in grep(r'(?m)^\s+Name:\s+"([^"]+)"', "pkg/services/featuremgmt/registry.go")}
rows |= {("table", n) for n in grep(r'Table\{[^{}]*?Name:\s*"(\w+)"', "pkg/**/*.go")}
rows |= {("resource", n) for n in grep(r'(?m)^\t?kind:\s+"(\w+)"', "apps/*/kinds/**/*.cue")}
for kind, folder in (
    ("datasource", "docs/sources/datasources"),
    ("contact-point", "docs/sources/alerting/configure-notifications/manage-contact-points/integrations"),
):
    rows |= {(kind, f.stem if f.is_file() else f.name) for f in (root / folder).glob("*") if f.stem not in {"_index", "concepts", "troubleshooting"}}
rows |= {("route", n) for n in grep(r"path: ['\"`]([^'\"`]+)", "public/app/routes/routes.tsx", "public/app/features/**/routes.tsx", "public/app/features/dashboard/routes.ts")}
# Addresses upstream names through constants.
rows |= {("route", n) for n in grep(r"(?:List|Edit|Dashboards|New|Template): '(/[^']+)'", "public/app/features/datasources/constants.ts", "public/app/features/dashboard/dashgrid/types.ts")}
rows |= {("cli", n) for n in grep(r'Name:\s+"([a-z][\w-]+)"', "pkg/cmd/grafana-cli/commands/commands.go")}
for kind, folder in (("panel", "public/app/plugins/panel"), ("datasource", "public/app/plugins/datasource"), ("app", "apps")):
    rows |= {(kind, p.name) for p in (root / folder).iterdir() if p.is_dir()}
rows |= {
    ("transformer", p.stem)
    for p in (root / "packages/grafana-data/src/transformations/transformers").glob("*.ts")
    if ".test" not in p.name
}

print("kind\tid\tstatus")
for kind, ident in sorted(rows):
    print(f"{kind}\t{ident}\ttodo")
