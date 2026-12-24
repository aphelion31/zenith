# Zenith

A self-hosted monitoring and dashboard server written in Rust. It runs as its
own container and is embedded in Orbit at `/tools/zenith/`.

**Status:** early development. [`docs/parity/ledger.tsv`](docs/parity/ledger.tsv)
lists every capability in scope and whether it is done.

## Origin and license

Zenith is an independent project that targets functional compatibility with
[Grafana](https://github.com/grafana/grafana) (AGPL-3.0-only, Copyright Grafana
Labs), and its server is a Rust port of that work. Zenith is not affiliated with
or endorsed by Grafana Labs. Its name, logo, interface, icons and texts are its
own. Zenith is licensed under [AGPL-3.0-only](LICENSE).
