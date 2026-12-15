# Router

Routes users and agents to the backend of their department:
- routing API: `POST /routing/resolve/user` (Microsoft id_token) and `POST /routing/resolve/agent`
- admin page `/admin/` and admin API `/admin/api/*`
- user/agent sync from each core backend by long-poll (`/internal/changes`, wait=30), with **one sync token per backend**
- generated OpenAPI document for Apidog: `router openapi` or `GET /openapi.json`

Add a backend on the admin page (with its URL): nginx picks it up by itself, and its sync token is created
at the same time (the SHA-256 for the backend is shown on the page for 2 minutes). Replaces the Django + Celery + Redis version.

```bash
cp .env.example .env                                   # set ADMIN_PASSWORD, DATABASE_URL...
docker compose -f docker-compose.dev.yml up -d --build
# http://localhost:8080/admin/
# Linux only, once: the Router (user 65532) writes the sync token files
mkdir -p secrets/sync-tokens && sudo chown -R 65532:65532 secrets/sync-tokens
```

| Directory | Contents |
|---|---|
| `src/` | Rust code, one directory per feature (`routing`, `admin`, `jobs`, `nginx`, `db`, `http`, `openapi`) |
| `api-contracts-rs/` | the `api-contracts` package (OpenAPI contracts), used by `src/openapi/` |
| `deploy/` | nginx configuration (local, production template), nginx auto-reload script, `ssl_certifactes/` for certificates and keys (not in git, names in `.env`) |
| `docs/` | documentation |

Full guide (running, configuration, API, sync tokens, production): **[docs/deployment.md](docs/deployment.md)**
