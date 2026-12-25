# Zenith's frontend

Grafana's own frontend at the release in `upstream.env`, served by Zenith. It is AGPL-3.0 as Zenith
is, its packages are Apache-2.0, and their licences and `NOTICE.md` stay in the built files.

Only our part lives here: `src/` is laid over `public/app/zenith/`, `patches/` change upstream files
(each changed place says so). `build.sh <directory>` fetches and builds it, in CI only.

`plugins.tsv` pins the data source plugins the release downloads at run time. Zenith never calls\nout, so `build.sh` adds them to the files.\n\nRouting is `react-router` 8 alone: `react-router-dom` and `react-router-dom-v5-compat` are aliased to
`src/router.tsx`.
