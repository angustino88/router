# Tenant Resolver

Định tuyến user/agent tới backend của từng phòng ban:
- API `by-id-token` / `by-agent-id`
- trang admin `/admin/`
- sync user/agent từ core backend bằng long-poll (`/internal/changes`, wait=30)
- tài liệu OpenAPI tự sinh cho Apidog: `tenant-resolver openapi` hoặc `GET /openapi.json`

Thêm backend trên admin (kèm URL) là nginx tự cập nhật. Thay thế bản Django + Celery + Redis.

```bash
cp .env.example .env            # sửa ADMIN_PASSWORD, DATABASE_URL…
docker compose up -d --build
# http://localhost:8080/admin/
```

| Thư mục | Nội dung |
|---|---|
| `src/` | code Rust, mỗi thư mục là một tính năng (`routing`, `admin`, `jobs`, `nginx`, `db`, `http`) |
| `api-contracts-rs/` | package `api-contracts` (OpenAPI contracts), dùng bởi `src/openapi/` |
| `deploy/` | cấu hình nginx (local, production), script tự reload nginx, chứng chỉ CA |
| `docs/` | hướng dẫn |

Hướng dẫn đầy đủ (chạy, cấu hình, API, production): **[docs/HUONG_DAN_TRIEN_KHAI.md](docs/HUONG_DAN_TRIEN_KHAI.md)**
