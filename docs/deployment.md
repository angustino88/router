# LabMango Router: deployment and operations

## 1. How the parts work together

LabMango has a **frontend**, one **backend** per workspace (a workspace can hold several departments), and,
when there is more than one backend, the **Router**. The frontend chooses with `VITE_API_MODE`:

| Mode | Frontend settings | Requests |
|---|---|---|
| `direct` (default) | `VITE_API_URL=https://backend` | frontend → backend; no Router |
| `router` | `ROUTER_UPSTREAM=https://router` (frontend nginx) | frontend nginx `/routing/`, `/t/<prefix_key>/` → Router nginx → backend |

```mermaid
sequenceDiagram
    participant FE as Frontend
    participant MS as Microsoft Entra
    participant NG as Router nginx
    participant RT as Router service
    participant BE as Backend (workspace A)
    FE->>MS: sign-in (MSAL)
    MS-->>FE: ID token
    FE->>NG: POST /routing/resolve/user {id_token}
    NG->>RT: POST /routing/resolve/user
    RT-->>FE: {"data": {"backend_id": "workspace_a", "name": "Workspace A", "prefix": "/t/abc123"}}
    FE->>NG: /t/abc123/api/..., wss /t/abc123/ws/...
    NG->>BE: /api/..., /ws/... (prefix removed)
    loop always (leader replica)
        RT->>NG: GET :8080/t/abc123/internal/changes/users?wait=30
        NG->>BE: GET /internal/changes/users
    end
```

1. The user signs in with Microsoft; the frontend sends the ID token to the Router.
2. The Router validates it (signature, audience = the frontend's client ID, expiry), builds the routing key
   `entra:<tid>:<oid>` and looks it up in the claims synced from the backends.
3. The frontend keeps the prefix (localStorage `labmango.routedBackend`) and sends every request, including
   sign-in, token refresh and WebSockets, to `/t/<prefix_key>/...` on its own origin; the frontend's nginx forwards
   `/routing/` and `/t/` to the Router's nginx (`ROUTER_UPSTREAM`), which removes the prefix and
   proxies to the backend; cookies set by the backend are scoped to `/t/<prefix_key>/`.
4. The backend authenticates and authorizes every request itself: routing is not authorization.

A user is routable once their backend publishes them, i.e. their account has an Entra binding on that backend
(bind with `python manage.py bind_entra_identity` on the backend, or one sign-in there directly). Until then
`resolve/user` answers `404 not_routed`.

**Users in several workspaces.** By default a user claimed by more than one backend is a conflict:
`resolve/user` answers `409 ambiguous_route` and the user cannot sign in until the assignment is fixed (backend
spec CNS-6). With `ROUTING_USER_BACKEND_CHOICE=true`, the frontend then calls
`POST /routing/resolve/user/choices` (same body), which lists every backend that claims the user, and the user
picks one on the frontend's "Select a workspace" screen; the frontend remembers the pick for the next sign-in. Choosing grants nothing: each backend still
authenticates and authorizes the user itself. Without the setting, `choices` answers like `resolve/user` (a
one-item list, `404` or `409`). Agents never choose. Each offer is counted in `router_routing_choices_total`.

Agents enroll and talk to their backend through the same prefix (`https://router/t/<prefix_key>`); the frontend's
agent setup dialog uses it by default.

### 1.1 Settings of each part (router mode)

| Part | Setting | Value |
|---|---|---|
| Frontend | `VITE_API_MODE` / `ROUTER_UPSTREAM` | `router` / URL of the Router nginx (the frontend's nginx proxies to it) |
| Router | `AAD_TENANT_ID`, `AAD_AUDIENCE` | the frontend's `VITE_TENANT_ID` and `VITE_CLIENT_ID` |
| Router | `CORS_ALLOWED_ORIGINS` | only when the browser calls the Router from another origin (normally the frontend's nginx proxies it, same origin) |
| Router | sync credential | section 3.1 |
| Router admin page | one backend per workspace | name, URL (`https://backend-a:8443`), backend_id (= its `BACKEND_ID`) |
| Each backend | `BACKEND_ID` | its logical id, e.g. `workspace_a` |
| Each backend | `ROUTING_SYNC_STATIC_TOKEN_HASHES` (static) or `ROUTING_SYNC_AUDIENCE` (Entra) | section 3.1 |
| Each backend | `DJANGO_CSRF_TRUSTED_ORIGINS`, `DJANGO_CORS_ALLOWED_ORIGINS` | the frontend origin |
| Each backend | `DJANGO_ALLOWED_HOSTS` (development: `ALLOWED_HOSTS`) | the host of its URL as registered on the Router, plus the frontend host if the frontend's nginx sends `X-Forwarded-Host` (the Router's nginx passes it on and the backend reads it, `USE_X_FORWARDED_HOST`) |

CSRF (backend login, token refresh and logout): the frontend gets the token from `GET /t/<prefix_key>/api/csrf-token`
and sends it as `X-CSRFToken`; the Router's nginx forwards the header, the `Origin` and the cookies, and rescopes
the backend's cookies to `/t/<prefix_key>/`. The backend accepts the request when the browser's origin is in its
`DJANGO_CSRF_TRUSTED_ORIGINS`. The frontend's nginx must reach the Router over `https://` in production: the
Router's nginx sets `X-Forwarded-Proto` from its own listener, and over plain HTTP the backend would redirect to
HTTPS.

The backend is never configured with anything about the Router (backend spec AUTH-11).

## 2. Running it

Requirements: Docker Engine and Docker Compose v2.

### Development

```bash
cp .env.example .env
make dev-up            # Router, nginx and PostgreSQL 18
make dev-logs
```

http://localhost:8080/admin/ (admin account from `.env`). For a full local stack, run the backends on the host.
The backend's development stack (its `docker-compose.dev.yml`) serves on port 8000 and its
`.envs/.local/.django.example` already lists `host.docker.internal` in `ALLOWED_HOSTS`; register it as
`http://host.docker.internal:8000` with backend_id = its `BACKEND_ID` (e.g. `workspace_a`), and put the SHA-256 of
`ROUTING_SYNC_TOKEN` in its `ROUTING_SYNC_STATIC_TOKEN_HASHES` (section 3.1); one token shared by the
backends also needs `ROUTING_SYNC_ALLOW_SHARED_TOKEN=true` in the Router's `.env`. A second workspace backend runs
with `python manage.py` / `uvicorn` on another port (e.g. 8001, `BACKEND_ID=workspace_b`). Start the frontend with
`VITE_API_MODE=router` and `DEV_PROXY_TARGET=http://localhost:8080` (`npm run dev`), or its Docker nginx with
`ROUTER_UPSTREAM=http://host.docker.internal:8080` (the frontend's `docs/deployment.md`).

### Production

1. Put the TLS certificate in `ssl_certificates/server.pem` and `server.key`, and set the public host name in
   `deploy/nginx/prod.conf` (`router.example.com`).
2. Create `.env` from `.env.example`: a strong `ADMIN_PASSWORD`, `DATABASE_URL`, `AAD_TENANT_ID`,
   `AAD_AUDIENCE`, the sync credential.
3. `make prod-up` (`docker compose -f docker-compose.prod.yml up -d --build`).
4. On `/admin/`, add every backend with its URL and backend_id. The "Sync" tab shows their streams within
   seconds, the "Nginx" tab **● OK**.

The Router creates its tables at start-up (`AUTO_MIGRATE=true`). Several replicas are safe
(`docker compose -f docker-compose.prod.yml up -d --scale router=2`): only the leader syncs and runs the jobs;
all replicas serve the API.

The production stack runs the Router with a read-only filesystem, no Linux capabilities, resource limits, log
rotation and JSON logs; nginx starts once the Router is healthy.

### Ports when a backend runs on the same machine

The Router never publishes port 8000: `router:8000` is reachable only inside its Docker network, through its
nginx. A backend on the same host can keep port 8000 (development) or `UVICORN_PORT` (production).

| | Router stack | Backend stack |
|---|---|---|
| Development | nginx `8080` (`HOST_PORT`), PostgreSQL `127.0.0.1:5433` (`POSTGRES_PORT`) | Django/Uvicorn `8000`, PostgreSQL `127.0.0.1:5432`, Redis `127.0.0.1:6379` |
| Production | nginx `443` and `80` (`ROUTER_HTTPS_PORT`, `ROUTER_HTTP_PORT`); no database | Uvicorn `UVICORN_PORT` (`9001`), optional nginx `8081`/`8443` (host networking); Redis `127.0.0.1:REDIS_PORT`, optional PostgreSQL `127.0.0.1:POSTGRES_PORT` |

None of these overlap. Do not give the backend's optional nginx ports 80 or 443 on a Router server: the backend's
nginx is meant for a backend without the Router.

### Frontend on the same server

The frontend's production nginx also publishes ports 80 and 443, so on a shared server the Router's nginx must
publish other ports, set in the Router's `.env`:

```bash
ROUTER_HTTPS_PORT=9443
ROUTER_HTTP_PORT=9080
```

and the frontend points at it with `ROUTER_UPSTREAM=https://host.docker.internal:9443` (its default,
`https://host.docker.internal:443`, would reach the frontend's own nginx). Browsers only use the frontend's
origin; the Router's ports need to be reachable from the frontend's container, not from outside: let the
firewall refuse them from other machines. The port-80 redirect of `prod.conf` sends to port 443, so with these
settings use `https://<host>:9443/admin/` for the admin page.

### Backend on the same server

The backend's production stack uses host networking. The Router's nginx runs in a Docker network, and the
production compose file maps `host.docker.internal` to the host, as development does. To route a backend on the
same server:

1. Register it on `/admin/` as `http://host.docker.internal:<UVICORN_PORT>` (e.g. `:9001`) with its backend_id.
   The traffic goes over the host's Docker bridge and never leaves the server.
2. On the backend (`.django`): add `host.docker.internal` to `DJANGO_ALLOWED_HOSTS` (nginx sends the registered
   host as `Host`), keep `UVICORN_HOST=0.0.0.0` (the requests arrive on a Docker bridge address, not 127.0.0.1),
   and add the subnet of the Router's network to `FORWARDED_ALLOW_IPS` so that `X-Forwarded-*` is trusted
   (`docker network inspect labmango-router_default -f '{{range .IPAM.Config}}{{.Subnet}}{{end}}'`; keep
   `127.0.0.1` in the list if the backend's own nginx is used too). Docker picks that subnet when it creates the
   network: check it again after the network is recreated (`make prod-down`), and update this setting and the
   firewall rule of step 5 if it changed.
3. Keep the backend's `DJANGO_SECURE_SSL_REDIRECT=True`. The Router's internal sync listener calls it over plain
   HTTP without `X-Forwarded-Proto` and does not follow redirects; the backend exempts `/internal/` from the
   HTTPS redirect (`SECURE_REDIRECT_EXEMPT` in its `config/settings/production.py`). A backend without that
   exemption answers every sync request with `301`. Browser traffic arrives through the Router's HTTPS listener
   with `X-Forwarded-Proto: https`.
4. The sync credential is only sent to `https://` backends (section 3.1). For a plain-HTTP backend on the same
   server, set `SYNC_ALLOW_INSECURE_UPSTREAM=true`. It applies to every `http://` backend, so set it only when
   every `http://` backend in the registry is on this server; backends on other servers stay on `https://`.
5. With `0.0.0.0` Uvicorn listens on every interface: let the firewall accept `UVICORN_PORT` only from the
   Router's Docker subnet, and refuse it from outside the server.

### PostgreSQL

Production uses an external PostgreSQL server (managed service or a dedicated host with backups and
point-in-time recovery); the production stack runs no database. Development (`docker-compose.dev.yml`) and CI use
the `postgres:18-alpine` image. Keep production on the same major version, 18, so that the tests run against what
production runs. The schema (`src/db/schema.sql`) uses no extension and nothing specific to a version.

Requirements of the external server:

- **TLS.** Add `sslmode=require` to `DATABASE_URL`, or `sslmode=verify-full&sslrootcert=/path/to/ca.pem` to also
  check the server certificate. Without it the Router falls back to an unencrypted connection when the server
  offers no TLS.
- **Password.** The role uses `scram-sha-256`. PostgreSQL 18 deprecates MD5 passwords: if the role still has one,
  set it again (`ALTER ROLE router PASSWORD '...'` with `password_encryption = scram-sha-256`).
- **Rights.** The Router creates its tables at start-up, so its role needs `CREATE` on its schema. Since
  PostgreSQL 15, `public` does not grant it to everyone: make the role owner of the database
  (`CREATE DATABASE router OWNER router`) or of the schema.
- **Direct connection or session pooling.** The leader election holds a session advisory lock on one connection.
  Through PgBouncer or RDS Proxy in transaction mode, two replicas could both become leader: connect directly, or
  use session mode.
- **Connections.** Each replica opens up to `DB_MAX_CONNECTIONS` (default 20) plus one for the leader lock. The
  server must allow replicas × 21.

The leader checks its lock connection every 5 seconds. When the network to the database fails or the database
fails over, the former leader can keep syncing for a few seconds, and stop within 15 more, while another replica
already holds the lock. Each sync page is applied together with its stream cursor in one transaction, and a
cursor that moved meanwhile is re-read, so the overlap does not corrupt the claims; a scheduled job can run twice.
A single replica avoids it.

#### Upgrading the production server from 16 to 18

The Router needs no change; the upgrade is a database operation:

1. Take a backup (`pg_dump -Fc`) and rehearse the upgrade on a copy.
2. `make prod-down` (or `docker compose -f docker-compose.prod.yml stop router`) so nothing writes during the
   upgrade.
3. Upgrade with `pg_upgrade` (or the managed service's major-version upgrade), or restore the dump into a new
   PostgreSQL 18 server and point `DATABASE_URL` at it.
4. Run `ANALYZE` on the database: `pg_upgrade` does not carry the planner statistics over.
5. Reset an MD5 password if there is one (above), then `make prod-up` and check `GET /readyz` and the "Sync" tab.

The Router only holds routing state that the backends publish: when the database is lost, an empty database is
refilled by a full resync (`labmango-router resync users` and `agents`). The admin settings (backends, job
schedules) are not republished: back them up with the database.

#### Upgrading a development database

PostgreSQL 18 does not start on a data directory created by 16, and the image keeps its data in a new path.
A development volume from before the upgrade has to be recreated; this deletes the local data:

```bash
make dev-down
docker volume rm labmango-router-dev_pgdata
make dev-up
```

Then register the local backends again on `/admin/`. To keep the data, run `pg_dumpall` against the old container
before, and restore it into the new one with `psql`.

## 3. Configuration (`.env`)

After a change: `docker compose -f docker-compose.<dev|prod>.yml up -d` (the containers are recreated).

| Variable | Required | Meaning |
|---|---|---|
| `ADMIN_USERNAME`, `ADMIN_PASSWORD` | for admin | admin account; without both the admin answers `503 admin_disabled` |
| `DATABASE_URL` | yes | `postgres://user:pass@host:5432/db?sslmode=require` (dev: built by the compose file); see "PostgreSQL" in section 2 |
| `AAD_TENANT_ID` | yes | Entra tenant of the users (the signing keys URL is derived from it) |
| `AAD_AUDIENCE` | yes | the frontend's client ID |
| `AAD_JWKS_URL` | no | signing keys URL, instead of deriving it |
| `HTTPS_PROXY` | no | outbound proxy for Microsoft endpoints only |
| `ROUTING_USER_BACKEND_CHOICE` | no | `false` (default): a user claimed by several backends gets `409`. `true`: the user chooses (section 1) |
| `CORS_ALLOWED_ORIGINS` | no | origins allowed to call the Router cross-origin (empty: same-origin use through the frontend's nginx) |
| `ROUTING_SYNC_AUTH` | no | `static` (default) or `entra` |
| `ROUTING_SYNC_TOKENS_DIR` | static | one token per backend: files `<dir>/<prefix_key>` or `<dir>/<backend_id>` |
| `ROUTING_SYNC_TOKEN` / `_FILE` | static | one token for every backend without a file; refused unless `ROUTING_SYNC_ALLOW_SHARED_TOKEN=true` |
| `ROUTING_SYNC_ALLOW_SHARED_TOKEN` | no | `false` (default); `true` only for a single backend or development (backend spec AUTH-2) |
| `ROUTING_SYNC_ENTRA_TENANT_ID`, `ROUTING_SYNC_CLIENT_ID` | entra | the Router's Entra app |
| `ROUTING_SYNC_CLIENT_CERTIFICATE_FILE` + `ROUTING_SYNC_CLIENT_KEY_FILE` | entra | certificate credential (preferred): PEM certificate and PEM RSA key |
| `ROUTING_SYNC_CLIENT_SECRET` / `_FILE` | entra | client secret, when no certificate is configured |
| `SYNC_ALLOW_INSECURE_UPSTREAM` | no | `false` (default): the sync credential is only sent to `https://` backends. `true` in development, or in production when every `http://` backend runs on this server (section 2, "Backend on the same server") |
| `ROUTING_SYNC_SCOPE_TEMPLATE` | no | default `api://labmango-{backend_id}/.default` |
| `SYNC_LONGPOLL_WAIT` | no | long-poll wait, 0..30 s (default 30) |
| `BACKEND_SYNC_CONNECT_TIMEOUT`, `BACKEND_SYNC_READ_TIMEOUT` | no | 5 s / 60 s; read ≥ wait + 10 s |
| `SYNC_ENABLED` | no | `false`: no stream sync and no scheduled jobs ("Run now" still works) |
| `SYNC_CHECK_INTERVAL` | no | first interval of the `check_*_stream` jobs (default 3600 s) |
| `LEADER_ELECTION` | no | default `true` |
| `NGINX_MAP_DIR`, `NGINX_INTERNAL_BASE_URL` | no | set by the compose files |
| `DB_MAX_CONNECTIONS`, `AAD_JWKS_CACHE_TTL`, `RUST_LOG`, `LOG_FORMAT` | no | tuning |

### 3.1 Sync credential (backend spec section 10.3)

**Static token.** Generate one token per backend and put it in `secrets/sync-tokens/<prefix_key>` (mount the
folder, set `ROUTING_SYNC_TOKENS_DIR`; see the compose files). The backend lists its SHA-256 in
`ROUTING_SYNC_STATIC_TOKEN_HASHES`:

```bash
python -c "import secrets; print(secrets.token_urlsafe(32))"
python -c "import hashlib,sys; print(hashlib.sha256(sys.argv[1].encode()).hexdigest())" "<token>"
```

Rotation: add the new hash on the backend, replace the file, remove the old hash.

A single `ROUTING_SYNC_TOKEN` for every backend lets any backend replay it against the others, so the Router
refuses to start with it unless `ROUTING_SYNC_ALLOW_SHARED_TOKEN=true` (one backend, or development).

**Entra application token.** Per backend, an API app `api://labmango-<backend_id>` with the application role
`Routing.Sync.Read`, assigned to the Router's app. Set `ROUTING_SYNC_AUTH=entra` and the `ROUTING_SYNC_*`
client variables, and the backend_id of every backend on the admin page. Tokens are cached per backend until
five minutes before they expire and renewed after a `401`. Prefer a certificate
(`ROUTING_SYNC_CLIENT_CERTIFICATE_FILE` + `ROUTING_SYNC_CLIENT_KEY_FILE`, uploaded to the Router's app
registration) over a client secret: the Router then sends a signed client assertion (`x5t#S256` header) and the
private key never leaves it.

**Where the credential is sent.** Whatever the method, the Router sends the sync credential only to a backend with
a registered backend_id (checked against its `/internal/info`) and an `https://` URL. A backend that does not
qualify is not synced, and the admin page's nginx section lists why. `SYNC_ALLOW_INSECURE_UPSTREAM=true` lifts
the `https://` rule: in development (the dev compose file sets it), or for backends on the Router's own server
(section 2, "Backend on the same server").

## 4. Admin page (`/admin/`)

- **Backends:** create (name, URL, backend_id), edit, deactivate, delete (type the `prefix_key` to confirm; its
  claims go with it). The `prefix_key` is generated and never changes. Users / Agents show the synced claims and
  the stream version. A backend whose `/internal/info` reports another backend_id is refused by the sync.
- **Nginx:** the map nginx uses, problems (active backend without URL, map out of date, nginx error) and
  **Reload nginx**. The map is rewritten after every backend change, by the `write_nginx_map` job, and on
  reload; `entrypoint.sh` in the nginx container tests (`nginx -t`) and reloads, keeping the running
  configuration when the test fails.
- **Sync:** leadership, stream cursors (epoch, version), and **conflicts**: keys claimed by more than one active
  backend. They resolve to `409 ambiguous_route` until the assignment is fixed on the backends.
- **Jobs:** enable/disable, interval, **Run now**.

| Job | What it does |
|---|---|
| `check_users_stream`, `check_agents_stream` | safety net per active backend: epoch, version and digest (count and checksum); resync on drift |
| `write_nginx_map` | rewrites the nginx map from the registry (default every 60 s) |

The continuous sync is not a job: the leader runs two long-poll loops per active backend (`users`, `agents`).
Without a cursor a loop downloads `/internal/snapshot/{entity}` and replays `/internal/changes` from the first
page's watermark; then it long-polls `/internal/changes/{entity}?since=&epoch=&wait=30` and applies every page
with its cursor in one transaction. `mode: "reset"` triggers a resync. A stream the backend does not advertise
yet is checked again every minute.

- **Run history:** the last 500 runs per job with trigger (`schedule`, `manual`, `admin`, `startup`), duration and
  result.

## 5. API

The OpenAPI document is [`openapi/openapi.json`](../openapi/openapi.json) (import into Apidog: Import data →
OpenAPI/Swagger). `make openapi` regenerates it; CI fails when it is out of date.

Conventions: no version segment, no trailing slash; `{"data": ...}` / `{"error": {"code", "message", "details",
"request_id"}}`; `X-Request-ID` on every response (a valid inbound one, 32 lowercase hex, is kept); request
bodies are JSON objects and unknown fields are rejected; `201` and `202` carry `Location`; deletes answer `204`.

### 5.1 Routing (public)

```bash
curl -X POST http://localhost:8080/routing/resolve/user \
     -H "Content-Type: application/json" -d '{"id_token": "eyJ0eXAiOi..."}'
curl -X POST http://localhost:8080/routing/resolve/agent \
     -H "Content-Type: application/json" -d '{"agent_id": "bbbbbbbb-1111-4000-8000-000000000001"}'
```

| Status | `error.code` | When |
|---|---|---|
| 200 | | `{"data": {"backend_id", "name", "prefix"}}` |
| 400 | `validation_failed` | missing, blank or unknown field; agent_id not a UUID |
| 400 | `invalid_token` | the ID token is invalid or expired |
| 404 | `not_routed` | no active backend claims the user or agent |
| 409 | `ambiguous_route` | more than one active backend claims it (users: unless `ROUTING_USER_BACKEND_CHOICE`, see `resolve/user/choices`) |
| 415 | `unsupported_media_type` | the body is not JSON |

### 5.2 Admin (HTTP Basic)

| Method | Path | Body / query | Result |
|---|---|---|---|
| GET | `/admin/api/session` | | `{"data": {"username"}}` |
| GET | `/admin/api/backends` | | backends |
| POST | `/admin/api/backends` | `name`, `backend_id`, `upstream_url`, `is_active` | `201`, backend + `meta.nginx_map` |
| GET | `/admin/api/backends/{id}` | | backend |
| PATCH | `/admin/api/backends/{id}` | any of the create fields (`upstream_url: ""` stops routing) | backend + `meta.nginx_map` |
| DELETE | `/admin/api/backends/{id}` | | `204` |
| GET | `/admin/api/backends/{id}/users`, `/agents` | `search`, `limit` (1..5000) | claims + `meta.total` |
| GET | `/admin/api/nginx` | | map, problems, last reload |
| POST | `/admin/api/nginx/reload` | | `202` |
| GET | `/admin/api/jobs`, `/admin/api/jobs/{name}` | | jobs with schedule and last run |
| PATCH | `/admin/api/jobs/{name}` | `enabled`, `interval_secs` (5..31 536 000) | job |
| POST | `/admin/api/jobs/{name}/run` | | `202` + `Location: /admin/api/runs/{id}`; `409 already_running` |
| GET | `/admin/api/runs`, `/admin/api/runs/{id}` | `job`, `limit` (1..500) | runs |
| GET | `/admin/api/sync` | | leadership, stream cursors |
| GET | `/admin/api/sync/conflicts` | | conflicting keys per stream |

```bash
curl -u admin:secret -X POST http://localhost:8080/admin/api/backends -H "Content-Type: application/json" \
     -d '{"name": "Workspace A", "upstream_url": "https://workspace-a.example.com:8443", "backend_id": "workspace_a"}'
curl -u admin:secret -X POST http://localhost:8080/admin/api/jobs/check_users_stream/run
```

### 5.3 Backend sync API (consumed)

`GET /internal/info`, `/internal/snapshot/{entity}`, `/internal/changes/{entity}`, `/internal/digest/{entity}` of
each backend, always through nginx's internal listener `http://nginx:8080/t/<prefix_key>/internal/...`. The
Router sends GET only and never follows redirects, checks `backend_id` against the registry, validates every page
before writing it, applies each page with its cursor atomically, compares digest count and checksum, keeps the
last known claims of an unreachable backend, and syncs from one replica only. The public listener answers 404 for
`/t/*/internal/*`; the internal listener proxies GET only and verifies https backend certificates against the
system CAs plus `deploy/certs/*.crt`.

## 6. Operations

| Task | Command |
|---|---|
| Logs | `make prod-logs` |
| Update | `git pull && make prod-up` |
| Reload nginx | admin page, "Nginx" → Reload nginx |
| Full resync | `docker compose -f docker-compose.prod.yml exec router labmango-router resync users` (or `agents`) |
| Backends from the command line | `docker compose -f docker-compose.prod.yml exec router labmango-router backend list` |
| Health | `docker compose ps` (`healthy`); `GET /readyz` checks the database |
| Metrics | Prometheus scrapes `http://router:8000/metrics` from the Docker network |

Metrics: `router_routing_requests_total{entity,outcome}`, `router_sync_pages_applied_total`,
`router_sync_resyncs_total`, `router_sync_errors_total`, `router_jwks_refresh_failures_total`,
`router_sync_leader`, `router_sync_enabled`, `router_backends_active`, `router_backends_routed`,
`router_conflicting_keys{entity}`.

## 7. Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `503 admin_disabled` | `ADMIN_USERNAME` / `ADMIN_PASSWORD` missing | set them, recreate the container |
| `400 invalid_token` on every sign-in | Microsoft unreachable (proxy/CA), wrong `AAD_AUDIENCE`, or expired token | log line `ID token rejected`; set `HTTPS_PROXY` / CA certificates |
| `404 not_routed` | the user is not published by any backend (no Entra binding, or not synced yet) | "Sync" tab; bind the user on the backend |
| `409 ambiguous_route` | the user is claimed by two backends | "Sync" tab → Conflicts; fix the assignment on a backend, or let users choose (`ROUTING_USER_BACKEND_CHOICE=true`) |
| CORS error in the browser | the frontend calls the Router from another origin | proxy through the frontend's nginx (`ROUTER_UPSTREAM`), or list the origin in `CORS_ALLOWED_ORIGINS` |
| Sync `HTTP 401` / `403` | wrong token or Entra role | check the token file / hash or the role assignment |
| Sync `HTTP 301` on an `http://` backend | the backend redirects `/internal/` to HTTPS | update the backend (it exempts `/internal/` from `DJANGO_SECURE_SSL_REDIRECT`) |
| Sync `reports backend_id "x", the registry expects "y"` | URL points at another backend, or wrong backend_id | fix it on the admin page |
| Sync `HTTP 404` without error code | backend not routed by nginx | "Nginx" tab: set its URL |
| Log `stream not advertised by the backend yet` | the backend does not publish the stream yet | nothing to do; checked every minute |
| "Nginx" tab: no status | nginx does not run `entrypoint.sh` or does not share the `nginx_map` volume | check the compose file |
| "Nginx" tab: ● ERROR | broken configuration; nginx keeps the previous one | read the error on the tab, fix, Reload |
| Log `database not ready` | PostgreSQL not reachable | retried for about a minute; check `DATABASE_URL` |
| Development `postgres` container exits: data directory initialized by PostgreSQL 16 | volume from before the upgrade to 18 | recreate the volume (section 2, "Upgrading a development database") |

## 8. Security

- One admin account sent with every request: use HTTPS, and restrict `/admin/` to the internal network:

  ```nginx
  location ^~ /admin/ {
      allow 10.0.0.0/8;
      deny all;
      proxy_pass http://$router_upstream;
      proxy_set_header Host $host;
      proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
      proxy_set_header X-Forwarded-Proto $scheme;
  }
  ```

- Failed admin sign-ins wait 0.5 s and are logged. The admin page keeps the credentials in `sessionStorage`.
- `/internal/*` of the backends is never public; `/metrics` is not exposed by the public listener.
- Secrets come from files or Docker secrets (`*_FILE`), never from the image or the repository. Routing keys are
  never logged at INFO or above.

## 9. Code

- Admin UI: `src/admin/page.html` (embedded in the binary).
- Schema: `src/db/schema.sql`, applied at every start; idempotent statements only.
- A new endpoint: handler in its feature module, route in that module's `router()`, operation in
  `src/openapi/mod.rs`, then `make openapi`.
