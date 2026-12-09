# Tenant Resolver

Routes users and agents to the backend of their department:
- routing API: `POST /routing/resolve/user` (Microsoft id_token) and `POST /routing/resolve/agent`
- admin page `/admin/` and admin API `/admin/api/*`
- user/agent sync from each core backend by long-poll (`/internal/changes`, wait=30), with **one sync token per backend**
- generated OpenAPI document for Apidog: `tenant-resolver openapi` or `GET /openapi.json`

Add a backend on the admin page (with its URL) and nginx picks it up by itself. Replaces the Django + Celery + Redis version.

```bash
cp .env.example .env                                   # set ADMIN_PASSWORD, DATABASE_URL...
docker compose -f docker-compose.dev.yml up -d --build
# http://localhost:8080/admin/
docker compose -f docker-compose.dev.yml run --rm --no-deps -v ./secrets/sync-tokens:/out \
    tenant_resolver sync-token create <prefix_key> --dir /out   # sync token for one backend
```

| Directory | Contents |
|---|---|
| `src/` | Rust code, one directory per feature (`routing`, `admin`, `jobs`, `nginx`, `db`, `http`, `openapi`) |
| `api-contracts-rs/` | the `api-contracts` package (OpenAPI contracts), used by `src/openapi/` |
| `deploy/` | nginx configuration (local, production), nginx auto-reload script, CA certificates |
| `docs/` | documentation |

Full guide (running, configuration, API, sync tokens, production): **[docs/deployment.md](docs/deployment.md)**
