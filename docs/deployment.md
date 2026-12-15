# Router (Rust) - Reading and deploying with Docker

The Rust version replaces the **whole** old Django service: routing API, admin page, Celery worker, Celery beat and Redis.
The system is down to 2 containers (Rust + Nginx), plus an external PostgreSQL.
Add a backend on the admin page (with its URL) and nginx picks it up within seconds: no file edit, manual reload or CI/CD.

---

## 1. Architecture

```mermaid
flowchart LR
    U["User / Agent / Admin"] --> NG["Nginx"]
    NG -->|"Find the backend of a user/agent"| TR["Router (Rust)"]
    NG -->|"Admin page"| TR
    NG -->|"Business API calls"| BE["Tenant backends"]
    TR -->|"Read / write"| DB[("PostgreSQL")]
    TR -.->|"Check token"| MS["Microsoft"]
    TR -->|"User/agent sync (through Nginx)"| BE
    TR -->|"Generate map file from backend URLs"| MAP[("Nginx map")]
    MAP -->|"Auto reload on change"| NG
```

| Component | Replaces | What it does |
|---|---|---|
| Routing API | `tenant/api.py` | `/routing/resolve/user`, `/routing/resolve/agent`: returns the backends a user/agent may use |
| `/admin/` page + admin API | Django admin | create / edit / delete backends, view mappings, edit sync schedules |
| Scheduler | Celery beat | schedules stored in the database, edited on the admin page |
| Task runner | Celery worker | runs user/agent sync in the background |
| Run history | Celery result backend (Redis) | table `task_run`, shown in the "Run history" tab |
| Nginx routing table | editing `backends.map` by hand | backend URL stored in the database, Rust generates the map file, nginx reloads by itself |

---

## 2. Directory layout

```
.
├── README.md
├── Cargo.toml, Cargo.lock, rustfmt.toml   ← Rust project
├── Dockerfile, .dockerignore              ← Router image
├── docker-compose.dev.yml                 ← local / dev (external PostgreSQL)
├── docker-compose.production.yml          ← production (external PostgreSQL, HTTPS)
├── .env.example                           ← configuration template, copy to .env
├── secrets/sync-tokens/                   ← one sync token file per backend (not in git)
├── docs/
│   └── deployment.md                      ← this file
├── deploy/                                ← everything needed to run, not code
│   ├── ssl_certifactes/                   ← HTTPS certificates/keys and company CA *.crt (not in git, see its README; names in .env)
│   └── nginx/
│       ├── watch-maps.sh                  ← runs nginx + reloads it when the map file changes
│       ├── local/        nginx.conf, tenants/_proxy.conf, tenants/backends.map (static file, kept empty)
│       └── production/   nginx.prd.conf.example (template in git; the real nginx.prd.conf is not), tenants/_proxy.conf, tenants/backends.map (kept empty)
└── src/                                   ← Rust code, one directory per feature
    ├── main.rs        CLI commands, startup
    ├── app.rs         wires everything and runs the server + scheduler
    ├── cli.rs         maintenance commands (sync-users, backend list, sync-token ...)
    ├── settings.rs    reads environment variables (.env)
    ├── state.rs       state shared by the handlers
    ├── routing/       the 2 main APIs /routing/resolve/user and /routing/resolve/agent
    │   └── aad.rs     Microsoft id_token check (with key cache)
    ├── admin/         /admin/ page and /admin/api/* API
    │   ├── auth.rs        sign in (account from .env)
    │   ├── backends.rs    create/edit/delete backends, view mappings
    │   ├── nginx.rs       nginx status, Force reload
    │   ├── jobs.rs        schedules, run history
    │   ├── fields.rs      reads and validates submitted data
    │   └── page.html      admin UI
    ├── jobs/          background work (replaces Celery)
    │   ├── mod.rs         scheduler + job runner + stored results
    │   ├── stream.rs      continuous long-poll sync loops
    │   └── sync.rs        user/agent sync from the backends (like tenant/tasks.py), per-backend tokens
    ├── nginx/         generates the nginx map file from the database
    ├── openapi/       OpenAPI 3.1 document generated from the api-contracts package
    ├── db/            PostgreSQL
    │   ├── schema.sql     creates/upgrades tables (runs on every start)
    │   ├── routing.rs     queries for the main API
    │   ├── backends.rs    table backend
    │   ├── mappings.rs    user/agent mappings
    │   └── jobs.rs        schedules and run history
    └── http/          router assembly, Django REST Framework style errors
```

Besides `src/`, the directory `api-contracts-rs/` holds the `api-contracts` package (Rust port of `drf-api-contracts`), declared in `Cargo.toml` with `path`.

---

## 3. Running locally

Requirements: Docker Engine + Docker Compose v2, and a reachable PostgreSQL. The build machine needs Internet access to download Rust crates (first build only).

```bash
cp .env.example .env
# Edit .env: at least ADMIN_PASSWORD and DATABASE_URL
docker compose -f docker-compose.dev.yml up -d --build
docker compose -f docker-compose.dev.yml logs -f router nginx     # follow logs, Ctrl+C to quit
```

The compose files do **not** start a PostgreSQL container. Point `DATABASE_URL` at an existing database;
a database on the host machine is reachable from the container as `host.docker.internal`.

The first build takes a few minutes (Rust compilation). Later builds are faster thanks to the cache.

Check:

| Open | Expected result |
|---|---|
| http://localhost:8080/healthz | `ok` (nginx) |
| http://localhost:8080/admin/ | admin sign-in page |

Sign in with `ADMIN_USERNAME` / `ADMIN_PASSWORD` from `.env`.

---

## 4. The `.env` file

All configuration lives in `.env`. **After editing, run `docker compose -f docker-compose.dev.yml up -d`**: Compose sees the change and recreates the container.
(If nothing changes, run `docker compose -f docker-compose.dev.yml up -d --force-recreate router`.)

| Variable | Required | Meaning |
|---|---|---|
| `ADMIN_USERNAME`, `ADMIN_PASSWORD` | yes (for admin) | admin account. If either is missing, admin is disabled (API returns 503) |
| `DATABASE_URL` | yes | `postgres://user:pass@host:5432/db` |
| `AAD_AUDIENCE`, `AAD_JWKS_URL` | **yes** | client id of the app registration, and `https://login.microsoftonline.com/<tenant-id>/discovery/v2.0/keys`. No default: `serve` stops with an error if one is missing |
| `CA_CERTIFICATES` | no | company CA file names in `deploy/ssl_certifactes/`, space separated, installed into the image at build time (rebuild after a change) |
| `HTTPS_PROXY` | no | outbound proxy if the company network requires one (only for Microsoft calls) |
| `NGINX_INTERNAL_BASE_URL` | no | where sync calls the backends. Local `http://nginx`, production `http://nginx:8080` |
| `NGINX_INTERNAL_HOST_HEADER` | no | Host header used by sync (default `localhost`) |
| `BACKEND_SYNC_CONNECT_TIMEOUT`, `BACKEND_SYNC_READ_TIMEOUT` | no | timeouts when calling backends (5 s / 60 s) |
| `ROUTING_SYNC_TOKENS_DIR` | **yes** (for sync) | directory with one token file per backend, named after its `prefix_key` (see section 5). Already set to `/run/secrets/sync-tokens` in the compose files |
| `ROUTING_SYNC_TOKEN` | no | fallback token for backends that have no token file (shared, not recommended) |
| `SYNC_LONGPOLL_WAIT` | no | long-poll duration of `/internal/changes` (default 30 s, max 30) |
| `SYNC_ENABLED` | no | `false`: no long-poll and schedules do not run on their own ("Run now" still works) |
| `USER_SYNC_INTERVAL`, `AGENT_SYNC_INTERVAL` | no | initial interval (seconds), **only used the first time**, when the database has no schedule |
| `HOST_PORT` | no | public port of the local nginx (default 8080) |
| `DB_MAX_CONNECTIONS`, `AAD_JWKS_CACHE_TTL`, `RUST_LOG`, `LOG_FORMAT` | no | tuning, see `.env.example` |

---

## 5. Sync tokens: one key per backend

Each core backend protects its `/internal/*` endpoints with a static Bearer token. The Router holds
**a different token for every backend**, so a leaked token only opens one backend and can be rotated alone.

| Side | Keeps | Where |
|---|---|---|
| Router | the token itself | file `secrets/sync-tokens/<prefix_key>` (mounted writable at `/run/secrets/sync-tokens`) |
| Backend | only its SHA-256 (hex) | `ROUTING_SYNC_STATIC_TOKEN_HASHES` in the backend's own configuration |

The Router reads the file on **every** sync request: creating or rotating a token needs no restart.

### 5.1 Create a token for a backend

**On the admin page (normal way).** Creating a backend on the "Backend" tab also creates its token:

1. Fill in the form and click **Create**. The Router generates the token (32 random bytes, URL-safe base64)
   and writes it to `secrets/sync-tokens/<prefix_key>`.
2. The **"New sync token hashes"** panel shows the backend's name, `prefix_key` and SHA-256, with a **Copy** button
   and a countdown. Each hash disappears **2 minutes** after it was created. Backends created within those 2 minutes are listed together.
   The list is kept in the Router's memory only: reloading the page shows it again, restarting the Router clears it.
3. Put the SHA-256 into the backend's `ROUTING_SYNC_STATIC_TOKEN_HASHES` and restart that backend.
4. Within one long-poll cycle the Router syncs the backend. Check the "Run history" tab or `docker compose -f docker-compose.dev.yml logs -f router`.

The token itself is never shown. A backend without a token file (e.g. created with the CLI, or when the file could not be written)
shows the chip **no sync token** and a **Create token** button, which does the same thing for that backend.

The Router must be able to write the folder:
- The compose files mount `./secrets/sync-tokens` **without** `:ro`.
- **Linux:** the container runs as user 65532: `mkdir -p secrets/sync-tokens && sudo chown -R 65532:65532 secrets/sync-tokens` (once).
  Otherwise the page says "Could not write the sync token file: ... Permission denied"; the backend is still created, fix the owner and click **Create token**.
- Outside Docker, set `ROUTING_SYNC_TOKENS_DIR`; without it the page cannot create tokens and says so.

**With the CLI** (no database needed), for example on a machine without the admin page:

```bash
mkdir -p secrets/sync-tokens
docker compose -f docker-compose.dev.yml run --rm --no-deps -v ./secrets/sync-tokens:/out \
    router sync-token create qlporzk7ct --dir /out      # prints the file path and the SHA-256
router sync-token create qlporzk7ct                    # local build: $ROUTING_SYNC_TOKENS_DIR or ./secrets/sync-tokens
```

- **Windows Git Bash:** prefix the docker command with `MSYS_NO_PATHCONV=1`, otherwise Git Bash rewrites `/out` into a Windows path.

Print the hash of an existing token again:

```bash
docker compose -f docker-compose.dev.yml run --rm --no-deps -v ./secrets/sync-tokens:/out \
    router sync-token hash qlporzk7ct --dir /out
```

### 5.2 Rotate a token

```bash
docker compose -f docker-compose.dev.yml run --rm --no-deps -v ./secrets/sync-tokens:/out \
    router sync-token create qlporzk7ct --dir /out --force
```

Then replace the hash on the backend. Between the two steps that backend answers 401 and its sync waits;
to avoid the gap, add the new hash on the backend first (if it accepts a comma-separated list), then rotate, then remove the old hash.

### 5.3 Rules

- `create` refuses to overwrite an existing token without `--force`, and rejects anything that is not a valid `prefix_key`.
  The admin page never overwrites a token: rotation is only done with the CLI (5.2).
- Deleting a backend on the admin page keeps its token file; delete `secrets/sync-tokens/<prefix_key>` by hand if you want.
- Token files are written with mode `0400`. `secrets/` is in `.gitignore` and `.dockerignore`: never commit it.
- A backend without a token file uses `ROUTING_SYNC_TOKEN` if it is set; otherwise sync is sent without a token and the backend answers 401.
  The log then names the expected file: `<ROUTING_SYNC_TOKENS_DIR>/<prefix_key>`.

---

## 6. Admin page (`/admin/`)

### "Backend" tab
- **Add backend:** enter a name and the **backend URL** (`http://host:port` or `https://host:port`), then click Create.
  The `prefix_key` is generated (10 characters a-z0-9), like in Django admin.
  A few seconds later `https://<domain>/t/<prefix_key>/...` is forwarded to that URL.
  Its sync token is created at the same time and its SHA-256 is shown for 2 minutes (section 5).
- **Edit:** change name, URL, Active, `computer_sync_version`. The `prefix_key` cannot be changed. Clearing the URL stops nginx from routing that backend.
- **Deactivating** a backend also stops nginx routing it, and sync skips it.
- **Delete:** you must type the `prefix_key` again to confirm. **All user/agent mappings of that backend are deleted too** (like Django's CASCADE).
- **Mappings:** read-only list of users/agents synced for the backend, with search and an active filter.
- **URL (nginx)** column: if it shows nothing, nginx returns 404 for that backend. Setting the URL fixes it.

### "Nginx" tab: how nginx is updated
**The database is the single source of truth.** Router generates the nginx map file (`backends.admin.map`, in the Docker volume `nginx_admin`)
from the **active** backends that have a URL. The file is regenerated at three moments:
1. **Immediately** when a backend is created, edited or deleted.
2. **Periodically** by the `render_nginx_map` job (default 60 seconds, editable in the "Schedules" tab). The job only writes when the content really changes.
3. When you click **Force reload nginx**: the file is regenerated **and** nginx is told to reload, even if the file did not change.

The nginx container runs `deploy/nginx/watch-maps.sh`. Every few seconds the script:
- runs `nginx -t` when the map file changed or a Force was requested;
- if the test passes, runs `nginx -s reload`. If it fails, **the running configuration is kept**, so routing never goes down;
- writes the result to a status file. The "Nginx" tab shows it (● OK / ● ERROR, with the `nginx -t` output) and the whole routing table.

> The file `deploy/nginx/<environment>/tenants/backends.map` is a **static, empty file**. Nginx still needs it to exist.
> It is no longer used. If it still has a line for a backend, the admin page refuses to set a URL for that backend.

### "Schedules" tab (replaces Celery beat)
Each task has:
- **Enabled** (on/off) and **Interval (seconds)**, minimum 5 seconds. Click **Save** to apply immediately, no restart needed.
- **Run now:** runs the task in the background. If it is already running, the API answers 409.
- **Last result:** number of backends succeeded, failed, unchanged.

| Task | Replaces Celery task | What it does |
|---|---|---|
| `sync_all_backend_users` | `tenant.tasks.sync_all_backend_users` | checks the `users` stream of every active backend (epoch, version, count via `/internal/digest`); resyncs on drift |
| `sync_all_backend_agents` | `tenant.tasks.sync_all_backend_agents` | same for the `agents` stream |
| `render_nginx_map` | (new) | regenerates the nginx map file from the database, default 60 seconds |

The main sync does **not** run on a schedule any more; it runs continuously by long-poll (`src/jobs/stream.rs`):
every active backend has 2 loops (`users`, `agents`). The first time (no cursor yet) it downloads
`/internal/snapshot/{entity}` and then replays `/internal/changes`; after that it keeps calling
`/internal/changes/{entity}?since=<version>&epoch=<epoch>&wait=30`, applying the changes and the cursor
in one transaction. On `mode: "reset"` it downloads everything again. Cursors are stored in the table `sync_cursor`.

Stored data: keys only. A user is `entra:<tid>:<oid>` (column `user_id`), an agent is the agent's UUID (column `agent_id`).
`/routing/resolve/user` builds the key from the `tid` and `oid` claims of the id_token.

On the first start, the schedules of the 2 sync jobs are created in this order of priority:
1. The old Celery beat schedule (tables `django_celery_beat_*`), when reusing the Django database and the schedule is an interval.
2. `USER_SYNC_INTERVAL` / `AGENT_SYNC_INTERVAL` from `.env`.
3. Defaults 300 s / 60 s.

One difference from Celery: a task **never overlaps itself**. If the previous run is not finished, the next one waits for it.

### "Run history" tab
The last 500 runs of each task: who triggered it (`schedule` or `manual`), timing, and the full JSON result (like a Celery task return value).
One failing backend does not fail the whole run: it is recorded with `"status": "failed"` and the error name.

---

## 7. API

Call through nginx: `http://<host>:8080` (local) or `https://<domain>` (production).

### 7.1 Routing API (no sign-in)

```bash
# By id_token (Microsoft)
curl -X POST http://localhost:8080/routing/resolve/user \
     -H "Content-Type: application/json" -d '{"id_token": "eyJ0eXAiOi..."}'

# By agent_id
curl -X POST http://localhost:8080/routing/resolve/agent \
     -H "Content-Type: application/json" -d '{"agent_id": "U2I2R93ZK0AzG2TYvUalP_RD_rIMtJZ0"}'
```

| Result | Body |
|---|---|
| 200 | `{"mappings": [{"backend_name": "Backend 1", "prefix": "/t/<prefix_key>"}]}` |
| 400 missing field | `{"agent_id": ["This field is required."]}` |
| 400 invalid/expired token | `{"detail": "Microsoft Token is invalid or expired"}` |
| 404 | `{"detail": "No backend access found for this user."}` (or `... this agent.`) |

The answer is always a list. The frontend decides: one entry → redirect straight away, several → let the user choose.

### 7.2 Admin API (username + password)

Send the account in **one of two** ways:
- Basic Auth header: `curl -u admin:password ...`
- In the JSON body: `{"username": "admin", "password": "password", ...other fields}`

For GET requests, use Basic Auth.

| Method | Path | Body / parameters | Result |
|---|---|---|---|
| GET, POST | `/admin/api/session` | – | 200 if the account is correct (sign-in check) |
| GET | `/admin/api/backends` | – | list of backends |
| POST | `/admin/api/backends` | `name` (required), `upstream_url`, `is_active`, `computer_sync_version` | 201 + new backend + map generation result (`nginx_map`) |
| GET | `/admin/api/backends/{id}` | – | one backend |
| PATCH | `/admin/api/backends/{id}` | `name`, `upstream_url` (`""` = remove), `is_active`, `computer_sync_version` (all optional) | backend after the change |
| DELETE | `/admin/api/backends/{id}` | – | `{"deleted": {"backend":1,"users":n,"agents":m}}` |
| GET | `/admin/api/backends/{id}/users` | `?search=&active=true/false&limit=` | user mappings |
| GET | `/admin/api/backends/{id}/agents` | same | agent mappings |
| GET | `/admin/api/nginx` | – | routing table, problems, last reload status |
| POST | `/admin/api/nginx/reload` | – | 202: regenerate the map and make nginx reload now (Force) |
| GET | `/admin/api/jobs` | – | schedules + last run |
| PATCH | `/admin/api/jobs/{name}` | `enabled`, `interval_secs` | schedule after the change |
| POST | `/admin/api/jobs/{name}/run` | – | 202 `{"run_id": ...}`, 409 if already running |
| GET | `/admin/api/runs` | `?task=&limit=` | run history |

Examples:

```bash
# Create a backend with its URL (password in the body)
curl -X POST http://localhost:8080/admin/api/backends \
     -H "Content-Type: application/json" \
     -d '{"username":"admin","password":"password","name":"Backend A","upstream_url":"https://backend-a.example.com:8443"}'

# Force reload nginx
curl -u admin:password -X POST http://localhost:8080/admin/api/nginx/reload

# Deactivate backend id=3 (Basic Auth)
curl -u admin:password -X PATCH http://localhost:8080/admin/api/backends/3 \
     -H "Content-Type: application/json" -d '{"is_active": false}'

# Set the user sync interval to 10 minutes
curl -u admin:password -X PATCH http://localhost:8080/admin/api/jobs/sync_all_backend_users \
     -H "Content-Type: application/json" -d '{"interval_secs": 600}'

# Run the agent sync now
curl -u admin:password -X POST http://localhost:8080/admin/api/jobs/sync_all_backend_agents/run
```

Authentication error: `401 {"detail": "Invalid username or password."}`. Account missing from `.env`: `503`.

### 7.3 OpenAPI for Apidog

The OpenAPI 3.1 document is generated from the `api-contracts` package (`src/openapi/mod.rs`): 2 routing APIs and the admin APIs (`PUT` is an alias of `PATCH`, so it is declared too).

```bash
# Option 1: write to a file (no database needed)
docker compose -f docker-compose.dev.yml run --rm --no-deps router openapi > openapi.json

# Option 2: over HTTP (admin account needed)
curl -u admin:password http://localhost:8080/openapi.json -o openapi.json
```

In Apidog: **Import data → OpenAPI/Swagger**, then pick `openapi.json` (or paste the URL if Apidog can reach the server).

- The document only **describes** the responses. They keep the Django REST Framework shape (`{"detail": ...}`, `{"mappings": [...]}`): handlers are unchanged and do not use the api-contracts `{"data": ...}` envelope.
- Adding or changing an API: update the structs and `operations()` in `src/openapi/mod.rs`. The test `document_lists_every_route` fails if the route list in the test does not match the document.

---

## 8. Production deployment

### 8.1 Prepare the server
1. Install Docker + Compose v2.
2. Copy the repository to the server.
3. Copy the certificates and keys into `deploy/ssl_certifactes/` (the folder is **not** in git, see its `README.md`):
   - the HTTPS certificate of the domain (PEM: the certificate followed by the intermediate CAs) and its private key;
   - the company CA certificates (`*.crt`).

   The files keep their original names: `nginx.prd.conf` and `.env` (next steps) name them.
4. Create the nginx configuration of this server from the template, then edit it:

   ```bash
   cp deploy/nginx/production/nginx.prd.conf.example deploy/nginx/production/nginx.prd.conf
   ```

   In `nginx.prd.conf` replace `router.example.com` with the public domain (`server_name`, CORS origins), and set
   `ssl_certificate` / `ssl_certificate_key` to the file names in `deploy/ssl_certifactes/`.
   `nginx.prd.conf` is **not** in git; only the template is. When the template changes after a `git pull`, report the change into `nginx.prd.conf`.
5. Create `.env` from `.env.example` and edit:
   - `ADMIN_PASSWORD`: a strong password.
   - `DATABASE_URL`: the production PostgreSQL.
   - `AAD_AUDIENCE`, `AAD_JWKS_URL`: the Entra ID app registration and tenant.
   - `CA_CERTIFICATES`: file names of the company CA certificates in `deploy/ssl_certifactes/`, space separated.
   - `NGINX_INTERNAL_BASE_URL=http://nginx:8080`.
6. Keep `deploy/nginx/production/tenants/backends.map` **empty** (comments only). Backend addresses are set on the admin page in step 8.4.
7. Create `secrets/sync-tokens/` (on Linux: `sudo chown -R 65532:65532 secrets/sync-tokens`). Tokens are created on the admin page with each backend (section 5).

### 8.2 Reusing the Django database
Point `DATABASE_URL` at the old database. On start, the Rust version:
- **renames** the Django tables, keeping their data (existing backends and mappings are kept), together with their constraints, indexes and sequences:

  | Old table | New table |
  |---|---|
  | `tenant_backend` | `backend` |
  | `tenant_usertenantresolver` | `user_route` |
  | `tenant_agenttenantresolver` | `agent_route` |
  | `rust_periodic_task`, `rust_task_run`, `rust_sync_cursor` (earlier Rust versions) | `periodic_task`, `task_run`, `sync_cursor` |

- adds the tables `periodic_task`, `task_run` and `sync_cursor` if missing, and the column `upstream_url` (default empty) to `backend`;
- reads the old Celery beat schedule (if any) to create the sync schedules;
- **does not touch** any other Django table (`auth_*`, `django_*`...).

After the switch the old Django service can no longer use this database (its tables have new names).

**Back up the database first**:

```bash
pg_dump "$DATABASE_URL" > backup_before_switch.sql
```

### 8.3 Switch over
```bash
# Stop the old Django stack (in the old repository directory)
docker compose -f docker-compose.production.yml down

# Start the Rust version (in the new repository directory)
docker compose -f docker-compose.production.yml up -d --build
docker compose -f docker-compose.production.yml logs -f router
```

The log must show `schedule created` (first start), `scheduler started` and `router listening`.

### 8.4 Checks after the switch
1. Open `https://<domain>/admin/`, sign in, and check that all backends are listed.
   **Set the URL of every old backend.** Take the address from the old Django `backends.map`: the line `qlporzk7ct  router.example.com:8443;`
   becomes the URL `https://router.example.com:8443` (the old production always used https). Without a URL, nginx returns 404 for that backend.
2. Check that every backend has its sync token (section 5) and that its hash is configured on the backend.
3. The "Nginx" tab must show **● OK**. In the "Schedules" tab click **Run now** for each sync job. In the "Run history" tab check `succeeded` with `failed: 0`.
4. Call `/routing/resolve/agent` with a real agent_id: it must answer 200.
5. Sign in from the frontend (the `/routing/resolve/user` flow). The frontend must use the new paths.

### 8.5 Going back to Django
The Rust version drops no Django table or column (it only adds `upstream_url` with a default and its own `rust_*` tables). Stop the Rust version and start the old Django stack on the same database.
The `django_celery_beat_*` tables still hold the old schedule.

---

## 9. Daily operations

| Task | Command (production: use `-f docker-compose.production.yml` instead of `-f docker-compose.dev.yml`) |
|---|---|
| Logs | `docker compose -f docker-compose.dev.yml logs -f router` |
| Restart | `docker compose -f docker-compose.dev.yml restart router` |
| Update code | `git pull && docker compose -f docker-compose.dev.yml up -d --build` |
| Change admin password | edit `.env` → `docker compose -f docker-compose.dev.yml up -d` |
| Add / edit / delete backend | admin page (nginx reloads by itself) |
| Create a backend sync token | done with the backend on the admin page (button **Create token** if it is missing) |
| Rotate a backend sync token | `docker compose -f docker-compose.dev.yml run --rm --no-deps -v ./secrets/sync-tokens:/out router sync-token create <prefix_key> --dir /out --force` |
| Force nginx reload | admin page, Nginx tab, **Force reload nginx** |
| See whether nginx reloaded | `docker compose -f docker-compose.dev.yml logs -f nginx` (lines `[watch-maps]`) |
| Run a sync from the command line | `docker compose -f docker-compose.dev.yml exec router router sync-users` (or `sync-agents`) |
| Health | `docker compose -f docker-compose.dev.yml ps` (STATUS must be `healthy`) |

**One** running instance is enough. With several instances the scheduled sync still never runs twice (the database lets only one instance claim each scheduled run),
but "Run now" may run in parallel on different instances.

---

## 10. Troubleshooting

| Symptom | Usual cause | Fix |
|---|---|---|
| Admin says "Admin is disabled..." (503) | `ADMIN_USERNAME` or `ADMIN_PASSWORD` missing | add them to `.env`, then `docker compose -f docker-compose.dev.yml up -d` |
| Correct password still gives 401 | `.env` edited but the container was not recreated | `docker compose -f docker-compose.dev.yml up -d --force-recreate router` |
| `/routing/resolve/user` always answers "Microsoft Token is invalid or expired" | Microsoft unreachable (proxy/CA), wrong `AAD_AUDIENCE`, or expired token | look for `JWKS refresh failed` in the log; set `HTTPS_PROXY` if the network needs it |
| Sync error `Could not fetch ... for <prefix_key>` | backend has no URL, wrong URL, or wrong `NGINX_INTERNAL_BASE_URL` | check the Nginx tab; production must be `http://nginx:8080` |
| Sync answers 401/403 for one backend | missing or wrong token file, or the hash on the backend does not match | check `secrets/sync-tokens/<prefix_key>` exists and is readable by user 65532; compare `sync-token hash <prefix_key>` with the backend's `ROUTING_SYNC_STATIC_TOKEN_HASHES` |
| `sync-token create` writes to a strange path on Windows | Git Bash path conversion | prefix the command with `MSYS_NO_PATHCONV=1` |
| Admin says "... is listed in the static backends.map" when setting a URL | the static file still has a line for that backend | remove the line from `backends.map`, wait a few seconds, save again |
| Nginx tab says "No status received from nginx yet" | nginx does not run `watch-maps.sh`, or does not share the `nginx_admin` volume | check `command` and `volumes` of nginx in the compose file |
| Nginx tab shows ● ERROR `nginx -t failed` | wrong map file or configuration; nginx keeps the previous configuration | read the error on the tab, fix it, click Force |
| Schedules do not run | `SYNC_ENABLED=false` or the schedule is disabled | the "Schedules" tab says so; enable it |
| Log says `database not ready` | PostgreSQL not ready or wrong `DATABASE_URL` | the service retries 30 times (about 1 minute); check URL, user, password |

---

## 11. Security (minimum level, as required)

- Admin uses **a single account** from `.env`, sent with every request. **HTTPS is mandatory** in production (configured in `nginx.prd.conf`).
- The browser keeps the credentials in `sessionStorage`. Closing the tab clears them; "Sign out" clears them at once.
- Every wrong password makes the server wait 0.5 seconds and log `admin login failed`.
- Sync tokens: one per backend, stored only on the Router; backends store only the SHA-256 (section 5).
- Restrict `/admin/` (page and `/admin/api/`) to the internal network. Example for the production nginx:

  ```nginx
  location ~ ^/admin/ {
      allow 10.0.0.0/8;
      deny all;
      proxy_pass http://$tenant_svc;
      proxy_set_header Host $host;
      proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
      proxy_set_header X-Forwarded-Proto $scheme;
  }
  ```

---

## 12. For developers

```bash
cargo build                    # compile
cargo test                     # unit tests
TEST_DATABASE_URL=postgres://user:pass@localhost:5432/test_db cargo test   # adds database tests (DELETES data in that DB)
cargo run -- serve             # run directly, reads .env in the current directory
cargo run -- --help            # commands: serve, migrate, sync-users, sync-agents, backend, sync-token, openapi ...
```

- Admin UI: `src/admin/page.html`. It is embedded in the binary, so rebuild after a change.
- New table or column: `src/db/schema.sql`. Only use `CREATE ... IF NOT EXISTS` / `ADD COLUMN IF NOT EXISTS`, the file runs on every start.
- New feature: create its own directory in `src/` (handlers in `admin/` or `routing/`, queries in `db/`), then register its routes in its `mod.rs`.
