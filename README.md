# Zenith

A self-hosted monitoring and dashboard server written in Rust. It runs as its
own container and is embedded in Orbit at `/tools/zenith/`.

**Status:** early development. [`docs/parity/ledger.tsv`](docs/parity/ledger.tsv)
lists every capability in scope and whether it is done.

## Configuration

| Variable | Meaning |
| --- | --- |
| `ZENITH_SSO_SECRET` | Required, at least 32 bytes. Shared with Orbit, signs the `x-orbit-sso` ticket |
| `ZENITH_DATABASE_URL` | Required. PostgreSQL database owned by Zenith, migrated on start |
| `ZENITH_SECRET_KEY` | Required, at least 32 bytes. Encrypts data source credentials, keep it: without it they cannot be read |
| `ZENITH_BIND` | Listen address, default `127.0.0.1:3000` |
| `ZENITH_DASHBOARD_VERSIONS_TO_KEEP` | Versions kept per dashboard, default `20` |
| `ZENITH_BASE_PATH` | Path prefix of all links and assets, empty by default, `/tools/zenith` behind Orbit |
| `ZENITH_LOG_LEVEL` | `error`, `warn`, `info` (default), `debug` or `trace` |
| `ZENITH_DATABASE_MAX_OPEN_CONN` | Connection pool size, default 10 |
| `ZENITH_USERS_AUTO_ASSIGN_ORG` | `false` leaves new people without an org |
| `ZENITH_USERS_AUTO_ASSIGN_ORG_ID` | Org that new people join, default the first one |
| `ZENITH_USERS_AUTO_ASSIGN_ORG_ROLE` | Their role, default `Viewer` |
| `ZENITH_SERVICE_ACCOUNTS_TOKEN_EXPIRATION_DAY_LIMIT` | Longest token lifetime in days |
| `ZENITH_QUOTA_ORG_USER`, `ZENITH_QUOTA_ORG_API_KEY`, `ZENITH_QUOTA_USER_ORG` | Default quotas, `-1` is unlimited |

Commands: `zenith` serves, `zenith migrate`, `zenith create-org <name>`,
`zenith set-role <email> <Viewer|Editor|Admin> [org-id]`.

## Tests

`sh scripts/test-vps.sh [git-ref]` runs format, clippy and tests in Docker on the VPS.

## Origin and license

Zenith is an independent project that targets functional compatibility with
[Grafana](https://github.com/grafana/grafana) (AGPL-3.0-only, Copyright Grafana
Labs) at the HTTP API level. Its code is written in Rust from that public
interface. Zenith is not affiliated with or endorsed by Grafana Labs. Its name,
logo, interface, icons and texts are its own. Zenith is licensed under
[AGPL-3.0-only](LICENSE). Vendored browser files keep their own licenses, see
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
