# AGENTS.md

Guidance for AI agents working in this repository (`zenith`).

## What this is

Zenith is a monitoring and dashboard server: one Rust binary (axum + tokio) in
its own container on port `3000`. Orbit embeds it at `/tools/zenith/`, strips
that prefix and sends a signed SSO ticket. An Orbit deploy never restarts it.

## Non-negotiables

1. **Nothing is skipped silently.** `docs/parity/ledger.tsv` is the scope. A row
   becomes `done` only when a test for it passes. Regenerate the rows with
   `scripts/parity-ledger.py <grafana-checkout>` and keep existing statuses.
2. **Original interface.** Never copy upstream logos, icons, artwork, layout,
   styles or UI texts. Match capabilities, not appearance.
3. **Keep the AGPL-3.0 license and the attribution in `README.md`.**
4. **No Rust builds or tests on the Mac.** Run them on `vps-circleit` in Docker
   with capped `CARGO_BUILD_JOBS`, logs in `~/deploy-logs/`.
5. **Never print or commit secrets**, and bind every SQL parameter.
6. **Never run destructive database commands.** Tests use a temporary database.
7. **Stage only the files you change.** Never run `git add -A`.

## Conventions

Branches are `ZTH-NNN/<type>-<description>` cut from `origin/develop` with
`scripts/new-branch.sh`. Commits are Conventional Commits in English, subject
`<= 72` characters, no AI co-author trailers. See [`docs/github/`](docs/github/).
Install the hooks once per clone: `git config core.hooksPath .githooks`.
