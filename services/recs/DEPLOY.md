# Running recs in production

You need three things: a Postgres database for recs, the service running next to Stash, and Stash pointed at it. recs creates and upgrades its own tables when it starts, so the database only has to exist.

The examples use Kubernetes. Any container runtime works the same way: one container, one replica, reachable only by Stash.

## 1. Database

The role and the database are both called `stash-recs`. The hyphen means the names must be quoted in SQL.

```sql
CREATE ROLE "stash-recs" LOGIN PASSWORD '<generate one>';
CREATE DATABASE "stash-recs" OWNER "stash-recs";
REVOKE ALL ON DATABASE "stash-recs" FROM PUBLIC;
```

Allow the address the recs pod connects from in `pg_hba.conf`, then reload Postgres. With Kubernetes that's the node IPs if pod traffic is masqueraded, or the pod range if it isn't:

```
host  stash-recs  stash-recs  <node-or-pod-range>  scram-sha-256
```

The connection URL is then:

```
postgres://stash-recs:<password>@<db-host>:5432/stash-recs
```

**Back this database up.** Your dislikes and the record of what you've seen exist nowhere else. Everything else re-syncs from Stash.

### Bringing local history along (optional)

If you've been running `just dev-real`, its `recs_real` database holds your dislikes and history. Restore it into the empty production database **before** recs first starts against it:

```sh
cd services/recs
docker compose exec -T postgres pg_dump -U recs -Fc recs_real > /tmp/recs.dump
pg_restore --no-owner --role=stash-recs -d 'postgres://stash-recs:<password>@<db-host>:5432/stash-recs' /tmp/recs.dump
rm /tmp/recs.dump   # it holds viewing history
```

## 2. The service

Run it in Stash's namespace. Keep secrets out of git, or encrypt them (SOPS, sealed secrets).

```yaml
apiVersion: v1
kind: Secret
metadata: { name: stash-recs, namespace: <ns> }
stringData:
  DATABASE_URL: postgres://stash-recs:<password>@<db-host>:5432/stash-recs
  # STASH_API_KEY: <key>   # only if Stash has a login
---
apiVersion: apps/v1
kind: Deployment
metadata: { name: stash-recs, namespace: <ns> }
spec:
  replicas: 1                    # the ranking data and the sync scheduler live in the process
  strategy: { type: Recreate }
  selector: { matchLabels: { app: stash-recs } }
  template:
    metadata: { labels: { app: stash-recs } }
    spec:
      enableServiceLinks: false  # stops Kubernetes injecting variables that clash with RECS_* settings
      securityContext: { runAsNonRoot: true, runAsUser: 65532, runAsGroup: 65532 }
      containers:
        - name: recs
          image: ghcr.io/<owner>/stash-recs:sha-<commit>   # pin a commit; "latest" follows main
          envFrom: [{ secretRef: { name: stash-recs } }]
          env:
            - { name: STASH_URL, value: "http://<stash-service>.<ns>.svc.cluster.local:<port>" }
            - { name: EXCLUDED_TAGS, value: "qbt:*,Corrupt" }   # workflow tags, if you use them
            - { name: RECS_DEBUG, value: "false" }
          ports: [{ name: http, containerPort: 8000 }]
          readinessProbe: { httpGet: { path: /readyz, port: http }, periodSeconds: 10 }
          livenessProbe: { httpGet: { path: /healthz, port: http }, periodSeconds: 30 }
          resources:
            requests: { cpu: 200m, memory: 256Mi }
            limits: { memory: 512Mi }
          securityContext:
            allowPrivilegeEscalation: false
            readOnlyRootFilesystem: true
            capabilities: { drop: [ALL] }
---
apiVersion: v1
kind: Service
metadata: { name: stash-recs, namespace: <ns> }
spec:
  selector: { app: stash-recs }
  ports: [{ name: http, port: 8000, targetPort: http }]
---
# The API has no login and serves your library and viewing history: only Stash may call it.
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: { name: stash-recs, namespace: <ns> }
spec:
  podSelector: { matchLabels: { app: stash-recs } }
  policyTypes: [Ingress]
  ingress:
    - from: [{ podSelector: { matchLabels: { <label>: <stash pod> } } }]
      ports: [{ port: 8000 }]
```

- **Never add an Ingress.** Use `kubectl port-forward` to look at it yourself.
- **Image access.** New GHCR packages are often private. Make the package public, or add an `imagePullSecret`.
- **Egress.** With default-deny egress, also allow DNS, Stash and the database.
- **Memory.** 256 Mi is a starting point. Check `kubectl top pod` after the first full sync.
- **Metrics.** recs serves Prometheus metrics at `/metrics` on the same port. To scrape them, add a second `from` entry for your Prometheus pods (a NetworkPolicy can't tell paths apart, so keep Prometheus in-cluster), then import [`grafana-dashboard.json`](grafana-dashboard.json). With the Prometheus Operator, a `PodMonitor` on `app: stash-recs`, port `http`, path `/metrics` does it.

## 3. Point Stash at it

1. Set `RECS_URL=http://stash-recs.<ns>.svc.cluster.local:8000` in Stash's environment and restart Stash. This setting overrides the URL in `recs.yml`, so plugin updates never reset it.
2. In Stash, install **Recs** from this repo's plugin source (see the [repo README](../../README.md)), or update it under **Settings → Plugins → Installed → Check for updates**.

## 4. Check

```sh
kubectl -n <ns> logs deploy/stash-recs | grep -E 'sync finished|snapshot built'
kubectl -n <ns> port-forward deploy/stash-recs 8000 &
curl -s localhost:8000/readyz     # → ready
```

Then open **For You** in Stash.

To see why scenes rank where they do, set `RECS_DEBUG=true` for a while and open `http://localhost:8000/debug/` through the port-forward. Turn it off again afterwards.

To measure how good the recommendations are, run `recs eval` once there's some history. It only reads:

```sh
kubectl -n <ns> exec deploy/stash-recs -- /recs eval   # runs the binary directly: the image has no shell
```
