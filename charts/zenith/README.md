# Zenith chart

Needs Kubernetes 1.30 or newer and a PostgreSQL database.

```sh
kubectl create secret generic zenith \
  --from-literal=ZENITH_SSO_SECRET=... \
  --from-literal=ZENITH_DATABASE_URL=... \
  --from-literal=ZENITH_SECRET_KEY=...
helm install zenith charts/zenith --set existingSecret=zenith --set image.repository=... --set image.tag=...
```

`helm upgrade` replaces the servers one at a time. With more than one, set `ZENITH_LIVE_HA_ENGINE`
so that pushed metrics reach every panel. Alert images stored on disk are lost on restart.
