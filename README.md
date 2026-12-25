# Zenith

A self-hosted monitoring and dashboard server written in Rust. It runs as its
own container and is embedded in Orbit at `/tools/zenith/`.

**Status:** early development. [`docs/parity/ledger.tsv`](docs/parity/ledger.tsv)
lists every capability in scope and whether it is done.

## Configuration

| Variable | Meaning |
| --- | --- |
| `ZENITH_SSO_SECRET` | Required, at least 32 bytes. Shared with Orbit, signs the `x-orbit-sso` ticket |
| `ZENITH_DATABASE_URL` | Required. PostgreSQL database owned by Zenith, migrated on start. On the VPS its host is `zenith-postgres` |
| `ZENITH_SECRET_KEY` | Required, at least 32 bytes. Encrypts data source credentials, keep it: without it they cannot be read |
| `ZENITH_BIND` | Listen address, default `127.0.0.1:3000` |
| `ZENITH_DASHBOARD_VERSIONS_TO_KEEP` | Versions kept per dashboard, default `20` |
| `ZENITH_SMTP_HOST` | Mail server as `host:port`, needed for email contact points and reports |
| `ZENITH_SMTP_USER`, `ZENITH_SMTP_PASSWORD` | Mail login, optional |
| `ZENITH_SMTP_FROM_ADDRESS`, `ZENITH_SMTP_FROM_NAME` | Sender of alert mail |
| `ZENITH_SMTP_STARTTLS_POLICY` | `mandatory` (default), `opportunistic` or `none`. Port 465 uses TLS from the start |
| `ZENITH_SMTP_ENABLED`, `ZENITH_SMTP_SKIP_VERIFY`, `ZENITH_SMTP_EHLO_IDENTITY` | `false` turns mail off, `true` accepts any certificate, and the EHLO name |
| `ZENITH_UNIFIED_ALERTING_SCREENSHOTS_CAPTURE` | `true` draws the panel an alert names. `_CAPTURE_TIMEOUT` (10s, at most 30s), `_MAX_CONCURRENT_SCREENSHOTS` (5) and `_UPLOAD_EXTERNAL_IMAGE_STORAGE` go with it |
| `ZENITH_EXTERNAL_IMAGE_STORAGE_PROVIDER` | `local`, `webdav`, `s3`, `azure_blob` or `gcs`. The keys of each follow the same prefix, such as `_S3_BUCKET` or `_WEBDAV_URL`. `local` keeps files in `_LOCAL_PATH` (the image sets `/var/lib/zenith/images`, mount a volume there or they are lost on every redeploy) for `ZENITH_PATHS_TEMP_DATA_LIFETIME` (24h, `0` for good) and serves them without sign-in under an unguessable name, so it needs `ZENITH_SERVER_ROOT_URL` to be reachable by the receiver |
| `ZENITH_UNIFIED_ALERTING_EXECUTE_ALERTS`, `ZENITH_UNIFIED_ALERTING_DISABLED_ORGS` | `false` stops evaluating rules, or the org ids to skip |
| `ZENITH_UNIFIED_ALERTING_ALLOWED_INTEGRATIONS` | Contact point types that may be set up, all when unset |
| `ZENITH_UNIFIED_ALERTING_MIN_INTERVAL`, `_EVALUATION_TIMEOUT`, `_MAX_ATTEMPTS`, `_INITIAL_RETRY_DELAY`, `_MAX_RETRY_DELAY` | Evaluation pace and retries |
| `ZENITH_UNIFIED_ALERTING_ALERTMANAGER_MAX_SILENCES_COUNT`, `_MAX_SILENCE_SIZE_BYTES` | Limits on silences |
| `ZENITH_UNIFIED_ALERTING_STATE_HISTORY_ENABLED`, `_ANNOTATIONS_MAX_AGE` | Whether state history is kept and for how long, 30d when unset |
| `ZENITH_UNIFIED_ALERTING_STATE_HISTORY_BACKEND`, `_PRIMARY`, `_SECONDARIES` | `annotations` (PostgreSQL, default), `loki` or `multiple` |
| `ZENITH_UNIFIED_ALERTING_STATE_HISTORY_LOKI_REMOTE_URL` | Loki for state history, with `_REMOTE_READ_URL`, `_REMOTE_WRITE_URL`, `_TENANT_ID`, `_BASIC_AUTH_USERNAME`, `_BASIC_AUTH_PASSWORD` (the password is read from the environment and never stored, addresses must not carry a login) |
| `ZENITH_UNIFIED_ALERTING_LIMIT_EMAIL_TO_ORG_MEMBERS` | `true` sends alert mail only to members of the org |
| `ZENITH_RECORDING_RULES_ENABLED`, `_TIMEOUT`, `_MAX_WRITE_BATCH_SIZE` | Recording rule evaluation and writes |
| `ZENITH_UNIFIED_ALERTING_DELETED_RULE_RETENTION`, `_RULE_VERSION_RECORD_LIMIT` | How long deleted rules stay (30d, `0` not at all) and how many versions a rule keeps |
| `ZENITH_ANNOTATIONS_API_MAX_AGE`, `_API_MAX_ANNOTATIONS_TO_KEEP`, `_DASHBOARD_MAX_AGE`, `_DASHBOARD_MAX_ANNOTATIONS_TO_KEEP` | How long and how many annotations stay per organisation, without and with a dashboard. All stay when unset |
| `ZENITH_ANNOTATIONS_TAGS_LENGTH`, `_CLEANUPJOB_BATCHSIZE` | Longest tags of one annotation together (500), and rows removed at once (100) |
| `ZENITH_DATABASE_CONN_MAX_LIFETIME`, `_LOG_QUERIES`, `_SKIP_MIGRATIONS` | Seconds a connection lives, `true` logs every statement without its values, and `true` leaves migrating to `zenith migrate` |
| `ZENITH_DASHBOARDS_MIN_REFRESH_INTERVAL`, `_PANEL_SERIES_LIMIT` | Fastest refresh a dashboard page offers (5s) and series per panel (20) |
| `ZENITH_DASHBOARD_CLEANUP_INTERVAL`, `_BATCH_SIZE` | How often (1h) and how many at once (100) deleted dashboards are removed |
| `ZENITH_EXPLORE_ENABLED`, `ZENITH_PROFILE_ENABLED`, `ZENITH_EXPLORE_DEFAULTTIMEOFFSET` | `false` takes the page away, and how far back explore looks (1h) |
| `ZENITH_LOG_CONSOLE_LEVEL`, `ZENITH_LOG_FILTERS`, `ZENITH_PATHS_LOGS` | Level on the terminal, `target:level` pairs, and a directory that also gets `zenith.log` |
| `ZENITH_LOG_USER_FACING_DEFAULT_ERROR` | What people are told when something unexpected broke |
| `ZENITH_METRICS_BASIC_AUTH_USERNAME`, `_PASSWORD` | Sign-in of the metrics port, both or neither |
| `ZENITH_METRICS_GRAPHITE_ADDRESS`, `_PREFIX`, `ZENITH_METRICS_INTERVAL_SECONDS` | Also send the metrics to Graphite (`zenith.`, every 10s) |
| `ZENITH_METRICS_CLASSIC_HTTP_HISTOGRAM_ENABLED` | `false` leaves only the sum and count of request durations |
| `ZENITH_PATHS_DATA` | Where local files are kept, `data` by default |
| `ZENITH_DATE_FORMATS_DEFAULT_TIMEZONE` | Zone of dashboards when the dashboard, person and org chose none |
| `ZENITH_EMAILS_CONTENT_TYPES` | `text/plain` sends mail without the page part, `text/html,text/plain` (default) sends both |
| `ZENITH_BASE_PATH` | Path prefix of all links and assets, empty by default, `/tools/zenith` behind Orbit |
| `ZENITH_LOG_LEVEL` | `error`, `warn`, `info` (default), `debug` or `trace` |
| `ZENITH_DATABASE_MAX_OPEN_CONN` | Connection pool size, default 10 |
| `ZENITH_USERS_AUTO_ASSIGN_ORG` | `false` leaves new people without an org |
| `ZENITH_USERS_AUTO_ASSIGN_ORG_ID` | Org that new people join, default the first one |
| `ZENITH_USERS_AUTO_ASSIGN_ORG_ROLE` | Their role, default `Viewer` |
| `ZENITH_SERVICE_ACCOUNTS_TOKEN_EXPIRATION_DAY_LIMIT` | Longest token lifetime in days |
| `ZENITH_QUOTA_ORG_USER`, `ZENITH_QUOTA_ORG_API_KEY`, `ZENITH_QUOTA_USER_ORG` | Default quotas, `-1` is unlimited |
| `ZENITH_QUOTA_ORG_ALERT_RULE`, `ZENITH_QUOTA_GLOBAL_ALERT_RULE` | Most alert rules of an org and of the server |
| `ZENITH_QUOTA_ALERTING_RULE_GROUP_RULES`, `ZENITH_QUOTA_ALERTING_RULE_EVALUATION_RESULTS` | Most rules in a group and most series of one evaluation |

Commands: `zenith` serves, `zenith migrate`, `zenith create-org <name>`,
`zenith set-role <email> <Viewer|Editor|Admin> [org-id]`, and `zenith rotate-key`
(stop the server, run it with `ZENITH_NEW_SECRET_KEY` set, then start with the new key).

## Secrets

Org Admins keep secure values on `/admin/secrets` and use them as `$secret:<name>` in secret fields.
A value can live in HashiCorp Vault (KV version 2) or AWS Secrets Manager. Zenith reads it again every five minutes.

## Provisioning

Set `ZENITH_PATHS_PROVISIONING` to an absolute folder. Files are applied at start and by
`POST /api/admin/provisioning/{datasources,dashboards}/reload`. Provisioning only changes what it
created, and deletes only what a file says to. See [the guide](docs/guide/06.PROVISIONING.md).

Git sync also reads folders of the server. `ZENITH_PROVISIONING_BOOTSTRAP_PATH` registers one as a
repository of the first organization at start, and deletes its dashboards when the setting is emptied.
`ZENITH_PATHS_PERMITTED_PROVISIONING_PATHS` lists the other absolute paths, split by `|`, a
repository may point at.

- `datasources/*.yaml`: a `datasources` list with the fields of the data source API, each with a `uid`.
- `dashboards/*.yaml`: a `providers` list with `options.path` (a folder of dashboard JSON, each with a
  `uid`), and optionally `folder`, `folderUid` and `orgId`.
`zenith set-role <email> <Viewer|Editor|Admin> [org-id]`.
| `ZENITH_LIVE_MAX_CONNECTIONS` | Open live sockets allowed, default 100 |
| `ZENITH_LIVE_MESSAGE_SIZE_LIMIT` | Bytes per live message, default 65536 |
| `ZENITH_RECORDING_RULES_DEFAULT_DATASOURCE_UID` | Prometheus data source for recording rules that name none |
| `ZENITH_UNIFIED_ALERTING_PROMETHEUS_CONVERSION_DEFAULT_DATASOURCE_UID` | Data source of imported rules when no header names one |
| `ZENITH_UNIFIED_ALERTING_PROMETHEUS_CONVERSION_MAX_REQUEST_BODY_BYTES` | Largest rule file accepted, 1 MiB when unset |
| `ZENITH_UNIFIED_ALERTING_PROMETHEUS_CONVERSION_RULE_QUERY_OFFSET` | How far back imported rules look when the group sets no `query_offset`, 1m when unset |

Live updates: open a WebSocket at `/api/live/ws` and send `{"subscribe": "dashboard/<uid>"}` or
`{"subscribe": "stream/<name>"}`. Publish to a stream with `POST /api/live/push/<name>`.
| `ZENITH_LOG_CONSOLE_FORMAT` | `text` (default) or `json` |
| `ZENITH_SERVER_ROUTER_LOGGING` | `false` stops the log line per request |
| `ZENITH_METRICS_BIND` | Internal address that serves `/metrics` without sign-in, never publish it |
| `ZENITH_METRICS_ENABLED` | `false` switches metrics off |
| `ZENITH_SECURITY_*` | Response headers: `ALLOW_EMBEDDING` (default true, keep it for Orbit), `X_CONTENT_TYPE_OPTIONS`, `X_XSS_PROTECTION`, `STRICT_TRANSPORT_SECURITY[_MAX_AGE_SECONDS, _PRELOAD, _SUBDOMAINS]`, `CONTENT_SECURITY_POLICY[_REPORT_ONLY]` with `..._TEMPLATE` |
| `ZENITH_PUBLIC_DASHBOARDS_ENABLED`, `ZENITH_QUERY_HISTORY_ENABLED`, `ZENITH_SNAPSHOTS_ENABLED` | `false` switches the feature off |
| `ZENITH_UNIFIED_ALERTING_EXECUTE_ALERTS` | `false` stops rule evaluation |
| `ZENITH_DATASOURCES_DATASOURCE_LIMIT` | Most data sources one org can hold |
| `ZENITH_QUOTA_ORG_DASHBOARD`, `ZENITH_QUOTA_ORG_DATA_SOURCE` | Most dashboards and data sources of an org |
| `ZENITH_QUOTA_GLOBAL_*` | Most on the whole server of `USER`, `ORG`, `DASHBOARD`, `API_KEY`, `CORRELATIONS` |
| `ZENITH_TRACING_OPENTELEMETRY_OTLP_ADDRESS` | OTLP over HTTP collector, such as `http://collector:4318` |

On the public port `/metrics` needs a superadmin.
- `alerting/*.yaml`: `groups` (`folder`, `name`, `interval`, `rules` with a `uid` each), `policies` and
  `muteTimes`, in the shapes of the alerting provisioning API.

Strings in the YAML files may use `$NAME`, `${NAME}` or `$__env{NAME}` for environment variables, and
`$$` for a dollar sign.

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

## Panel images

`/render/d-solo/{uid}/{slug}?panelId=1` and `/render/d/{uid}/{slug}` return PNG (`width`, `height`, `scale`, `theme`, `from`, `to`, `var-*`). Text is drawn with the bundled DejaVu Sans font, under its Bitstream Vera derived license.

The world outline of the map panel and the lists of countries, states and airports are made from [Natural Earth](https://www.naturalearthdata.com/) data, which is in the public domain.
