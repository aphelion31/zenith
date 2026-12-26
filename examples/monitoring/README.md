# Watching Zenith itself

A provisioning folder with a data source, a dashboard and three alerts (down, failing, slow).

1. Let Prometheus scrape Zenith's `/metrics` with the job name `zenith` (see `ZENITH_METRICS_BIND`).
2. Put your Prometheus address in `datasources/zenith.yaml`.
3. Start Zenith with `ZENITH_PATHS_PROVISIONING` pointing at a copy of this folder.

The alerts go to whatever your notification policy says.
