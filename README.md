<div align="center">

<img src="static/zenith-mark.svg" alt="Zenith" width="128">

# Zenith

<p>
  <strong>Self-hosted dashboards, alerting and exploration for metrics, logs, traces and profiles.</strong><br>
  A server written in Rust (axum + sqlx) under the interface of Grafana v13.4.1. It needs one PostgreSQL database and nothing else.
</p>

[![CI](https://github.com/aphelion31/zenith/actions/workflows/ci.yml/badge.svg?branch=develop)](https://github.com/aphelion31/zenith/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/aphelion31/zenith?style=flat-square&logo=github)](https://github.com/aphelion31/zenith/releases)
[![Last Commit](https://img.shields.io/github/last-commit/aphelion31/zenith/develop?style=flat-square&logo=github)](https://github.com/aphelion31/zenith/commits/develop)
[![GitHub Stars](https://img.shields.io/github/stars/aphelion31/zenith?style=flat-square&logo=github)](https://github.com/aphelion31/zenith/stargazers)
[![Rust](https://img.shields.io/badge/backend-Rust%20(axum%20%2B%20sqlx)-orange?style=flat-square&logo=rust)](Cargo.toml)
[![License](https://img.shields.io/badge/license-AGPL--3.0--only-lightgrey?style=flat-square)](LICENSE)

</div>

<div align="center">

  <a href="https://github.com/aphelion31/zenith/releases/download/readme-assets/zenith-demo.mp4">
    <img src="https://github.com/aphelion31/zenith/releases/download/readme-assets/zenith-demo.gif" alt="Zenith demo: a dashboard with another time range, the panel editor, hosts, logs in Explore, alert rules, contact points, a map and the light theme" width="900">
  </a>

  <p><em>Made-up data. Click the preview for the full MP4.</em></p>

</div>

> **Independent project.** The server is Zenith's own and follows the public HTTP API of [Grafana](https://github.com/grafana/grafana), so existing dashboards, rules and scripts can be used with it. The interface is Grafana's own frontend, v13.4.1 under AGPL-3.0, built from the pinned source with the changes in [`web/`](web/README.md). The name and logo are Zenith's. Zenith is not affiliated with or endorsed by Grafana Labs. See [Origin and license](#origin-and-license).

---

<div align="center">

## Name &amp; Philosophy

</div>

| Product | Color | Root | Meaning | Role |
| --- | --- | --- | --- | --- |
| <img src="static/zenith-mark.svg" alt="Zenith" width="24" align="absmiddle"> **Zenith** | `#6B2D5C` | Titik di langit yang tepat berada di atas pengamat | Pandangan dari titik tertinggi, tempat semua terlihat sekaligus | Pusat pemantauan: metrik, log, trace, dan peringatan dalam satu halaman |

- **Nothing new to learn.** The pages, the panel editor and the shortcuts are the ones people know from Grafana.
- **One process.** The Rust server answers every request and hands out the built interface. No Node.js in production, no separate image renderer, no cache server.
- **Nothing calls home.** No telemetry, no CDN, no requests to grafana.com. Only a map panel fetches its background tiles, from the map server you choose.
- **Your files keep working.** Dashboards, alert rules and API calls keep the shape they already have.

---

<div align="center">

## Features

</div>

- **Dashboards.** Every panel kind Grafana ships, variables, repeated rows, tabs, conditional panels, library panels, versions, folders with permissions, playlists, snapshots, public links and scheduled reports.
- **Data sources.** Prometheus, Loki, Tempo, Pyroscope, InfluxDB, Elasticsearch, OpenSearch, Graphite, OpenTSDB, Jaeger, Zipkin, PostgreSQL, MySQL, Alertmanager, CloudWatch, Azure Monitor, Google Cloud Monitoring and test data.
- **Explore.** Ask a source directly, browse metrics, logs, traces and profiles without writing a query, and keep queries for later.
- **Alerting.** Alert and recording rules, contact points, routing policies, silences, mute timings, templates, history, tests on past data, and import of Prometheus rules.
- **Expressions and transformations.** Math, reduce, resample, thresholds and SQL over the results of other queries, and transformations.
- **Teams.** Orgs, teams, service accounts, custom roles, quotas and permissions per folder, dashboard and data source.
- **As code.** Provisioning files, two-way Git sync, and an HTTP API for everything the pages do.
- **Secrets.** Credentials are encrypted at rest. Values can live in HashiCorp Vault or AWS Secrets Manager.
- **Pictures.** Panels and whole dashboards as PNG, for mail, chat and reports, drawn by the same binary.

[`docs/parity/ledger.tsv`](docs/parity/ledger.tsv) lists every capability in scope and whether it is done.

---

<div align="center">

## Quick Start

</div>

Zenith has no sign-in page of its own. [Orbit](https://github.com/aphelion31/orbit), or any proxy that signs the same ticket, stands in front of it.

1. Copy the compose file from [Installation and upgrade](docs/guide/01.INSTALL.md) and build the image:

   ```bash
   docker build -t zenith:latest .
   ```

2. Put the secrets next to it. Orbit gets the same `ZENITH_SSO_SECRET`:

   ```bash
   DB=$(openssl rand -hex 24)
   printf 'ZENITH_SSO_SECRET=%s\nZENITH_SECRET_KEY=%s\nPOSTGRES_PASSWORD=%s\nZENITH_DATABASE_URL=%s\n' \
     "$(openssl rand -hex 32)" "$(openssl rand -hex 32)" "$DB" "postgres://zenith:$DB@zenith-postgres:5432/db_zenith" > .env
   ```

3. Start it and wait for `healthy`:

   ```bash
   docker compose up -d && docker compose ps
   ```

To look at a commit with sample data and without Orbit: `sh scripts/preview.sh [git-ref]`.

[Installation and upgrade](docs/guide/01.INSTALL.md) has the whole setup, [Configuration](docs/guide/02.CONFIGURATION.md) every setting.

---

<div align="center">

## Footprint

</div>

| What | Size |
| --- | --- |
| Source | 143,702 lines of Rust in 316 files, 984 tests |
| Container image | 412 MB, most of it the interface |
| Memory | 9 MB for Zenith, 80 MB for its PostgreSQL |
| Processes | `zenith` and `postgres` |

Measured on the production server on 26 December 2026.

---

<div align="center">

## Screenshots

Taken by [`demo.yml`](.github/workflows/demo.yml) with made-up data, at twice the pixel density.

<table>
  <tr>
    <td align="center"><a href="docs/screenshots/dashboard.png"><img src="docs/screenshots/dashboard.png" alt="A dashboard in Zenith" width="440"></a><br>A dashboard</td>
    <td align="center"><a href="docs/screenshots/panel-editor.png"><img src="docs/screenshots/panel-editor.png" alt="Panel editor in Zenith" width="440"></a><br>Panel editor</td>
  </tr>
  <tr>
    <td align="center"><a href="docs/screenshots/hosts.png"><img src="docs/screenshots/hosts.png" alt="Heatmap, state timeline and flame graph in Zenith" width="440"></a><br>Heatmap, state timeline and flame graph</td>
    <td align="center"><a href="docs/screenshots/explore.png"><img src="docs/screenshots/explore.png" alt="Explore in Zenith" width="440"></a><br>Explore</td>
  </tr>
  <tr>
    <td align="center"><a href="docs/screenshots/logs-and-traces.png"><img src="docs/screenshots/logs-and-traces.png" alt="Logs, traces and a service map in Zenith" width="440"></a><br>Logs, traces and a service map</td>
    <td align="center"><a href="docs/screenshots/map.png"><img src="docs/screenshots/map.png" alt="Map in Zenith" width="440"></a><br>Map</td>
  </tr>
  <tr>
    <td align="center"><a href="docs/screenshots/alert-rules.png"><img src="docs/screenshots/alert-rules.png" alt="Alert rules in Zenith" width="440"></a><br>Alert rules</td>
    <td align="center"><a href="docs/screenshots/contact-points.png"><img src="docs/screenshots/contact-points.png" alt="Contact points in Zenith" width="440"></a><br>Contact points</td>
  </tr>
  <tr>
    <td align="center"><a href="docs/screenshots/folders.png"><img src="docs/screenshots/folders.png" alt="Folders in Zenith" width="440"></a><br>Folders</td>
    <td align="center"><a href="docs/screenshots/dashboard-light.png"><img src="docs/screenshots/dashboard-light.png" alt="Light theme in Zenith" width="440"></a><br>Light theme</td>
  </tr>
</table>

</div>

---

<div align="center">

## Sign-in Through Orbit

</div>

```mermaid
flowchart LR
    B["Browser"] -- "session" --> O["Orbit<br/>/tools/zenith/"]
    O -- "signed ticket,<br/>60 seconds" --> Z["Zenith"]
    Z --> P["PostgreSQL"]
    Z -- "queries" --> D["Data sources"]
    Z -- "alerts" --> C["Contact points"]
    S["Scripts"] -- "service account token" --> O
```

Orbit signs a short ticket for every request. A person needs the Zenith grant or must be a superadmin of Orbit. Programs use service account tokens. [Sign-in and roles](docs/guide/03.SIGN-IN-AND-ROLES.md) explains who may do what.

---

<div align="center">

## Star History

<a href="https://github.com/aphelion31/zenith/stargazers">
  <img src="docs/images/star-history.svg" alt="Zenith cumulative GitHub stars over time" width="800">
</a>

<p><em>Updated by <a href=".github/workflows/update-star-history.yml"><code>update-star-history.yml</code></a>.</em></p>

</div>

---

## Documentation

| Read | For |
| --- | --- |
| [Installation and upgrade](docs/guide/01.INSTALL.md) | Compose file, first start, rollback |
| [Configuration](docs/guide/02.CONFIGURATION.md) | Every setting and its variable |
| [Sign-in and roles](docs/guide/03.SIGN-IN-AND-ROLES.md) | Orgs, permissions, custom roles, tokens |
| [Data sources](docs/guide/04.DATA-SOURCES.md) and [Alerting](docs/guide/05.ALERTING.md) | What each kind needs |
| [Dashboards](docs/guide/09.DASHBOARDS.md) and [Explore](docs/guide/10.EXPLORE.md) | Panels, sharing, reports, queries |
| [Provisioning](docs/guide/06.PROVISIONING.md), [HTTP API](docs/guide/07.HTTP-API.md) and [Backup](docs/guide/08.BACKUP.md) | Running it as code, and keeping it safe |

Branches, commits and pull requests follow [`docs/github/`](docs/github/). Set up the hooks after cloning:

```bash
git config core.hooksPath .githooks
scripts/new-branch.sh feat-my-change
```

CI runs format, Clippy with warnings denied, and the tests. `sh scripts/test-vps.sh [git-ref]` runs the same in Docker on the server.

## Origin and license

Zenith is an independent project. Its server is written in Rust and follows the public HTTP API of
[Grafana](https://github.com/grafana/grafana). Its interface is Grafana's own frontend, v13.4.1
(AGPL-3.0-only, Copyright Grafana Labs). [`web/`](web/README.md) names the exact source and holds every
change made to it. Zenith is not affiliated with or endorsed by Grafana Labs, and its name and logo are its own.

Zenith is licensed under [AGPL-3.0-only](LICENSE). Vendored browser files keep their own licenses, see
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md). Pictures are drawn with the DejaVu Sans font, under
its Bitstream Vera derived license. The world outline of the map panel is made from
[Natural Earth](https://www.naturalearthdata.com/), which is in the public domain.
