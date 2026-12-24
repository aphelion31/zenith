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
| `ZENITH_BASE_PATH` | Path prefix of all links and assets, empty by default, `/tools/zenith` behind Orbit |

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
