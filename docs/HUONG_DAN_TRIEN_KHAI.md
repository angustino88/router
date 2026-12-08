# Tenant Resolver (Rust) – Hướng dẫn đọc và triển khai bằng Docker

Bản Rust thay thế **toàn bộ** service Django cũ: API routing, trang admin, Celery worker, Celery beat và Redis.
Hệ thống chỉ còn 2 container (Rust + Nginx), cộng thêm PostgreSQL.
Thêm backend trên trang admin (kèm URL) là nginx tự nhận trong vài giây, không cần sửa file, reload bằng tay hay CI/CD.

---

## 1. Kiến trúc

```mermaid
flowchart LR
    U["Người dùng / Agent / Admin"] --> NG["Nginx"]
    NG -->|"Tìm backend cho user/agent"| TR["Tenant Resolver (Rust)"]
    NG -->|"Trang admin"| TR
    NG -->|"Gọi API nghiệp vụ"| BE["Các backend tenant"]
    TR -->|"Đọc / ghi"| DB[("PostgreSQL")]
    TR -.->|"Kiểm tra token"| MS["Microsoft"]
    TR -->|"Sync định kỳ user/agent (qua Nginx)"| BE
    TR -->|"Sinh file map từ URL backend"| MAP[("Map nginx")]
    MAP -->|"Tự reload khi đổi"| NG
```

| Thành phần | Thay cho | Việc làm |
|---|---|---|
| API routing | `tenant/api.py` | `by-id-token`, `by-agent-id`: trả backend mà user/agent được dùng |
| Trang `/admin/` + API admin | Django admin | tạo / sửa / xóa backend, xem mapping, chỉnh lịch sync |
| Bộ lập lịch | Celery beat | lịch lưu trong database, sửa trên trang admin |
| Bộ chạy task | Celery worker | chạy sync user/agent trong nền |
| Lịch sử chạy | Celery result backend (Redis) | bảng `rust_task_run`, xem ở tab "Lịch sử chạy" |
| Bảng định tuyến nginx | sửa `backends.map` bằng tay | URL backend lưu trong database, Rust sinh file map, nginx tự reload |

---

## 2. Cấu trúc thư mục

```
.
├── README.md
├── Cargo.toml, Cargo.lock, rustfmt.toml   ← dự án Rust
├── Dockerfile, .dockerignore              ← image của Tenant Resolver
├── docker-compose.yml                     ← chạy local (có sẵn PostgreSQL)
├── docker-compose.production.yml          ← production (PostgreSQL riêng, HTTPS)
├── .env.example                           ← mẫu cấu hình, copy thành .env
├── docs/
│   └── HUONG_DAN_TRIEN_KHAI.md            ← file này
├── deploy/                                ← mọi thứ để chạy, không phải code
│   ├── certs/                             ← CA Bosch (gọi Microsoft qua mạng công ty)
│   └── nginx/
│       ├── watch-maps.sh                  ← chạy nginx + tự reload khi file map đổi
│       ├── local/        nginx.conf, tenants/_proxy.conf, tenants/backends.map (file tĩnh, để trống)
│       └── production/   nginx.conf, tenants/_proxy.conf, tenants/backends.map (file tĩnh, để trống)
└── src/                                   ← code Rust, mỗi thư mục là một tính năng
    ├── main.rs        lệnh CLI, khởi động
    ├── app.rs         ghép các phần lại và chạy server + bộ lập lịch
    ├── cli.rs         lệnh bảo trì (sync-users, backend list…)
    ├── settings.rs    đọc biến môi trường (.env)
    ├── state.rs       trạng thái dùng chung cho các handler
    ├── routing/       2 API chính by-id-token / by-agent-id
    │   └── aad.rs     kiểm tra id_token Microsoft (có cache khóa)
    ├── admin/         trang /admin/ và API /api/admin/*
    │   ├── auth.rs        đăng nhập (tài khoản trong .env)
    │   ├── backends.rs    tạo/sửa/xóa backend, xem mapping
    │   ├── nginx.rs       trạng thái nginx, Force reload
    │   ├── jobs.rs        lịch chạy, lịch sử chạy
    │   ├── fields.rs      đọc và kiểm tra dữ liệu gửi lên
    │   └── page.html      giao diện admin
    ├── jobs/          việc chạy nền (thay Celery)
    │   ├── mod.rs         bộ lập lịch + chạy job + lưu kết quả
    │   └── sync.rs        sync user/agent từ backend (giống tenant/tasks.py)
    ├── nginx/         sinh file map nginx từ database
    ├── openapi/       tài liệu OpenAPI 3.1 sinh từ package api-contracts
    ├── db/            PostgreSQL
    │   ├── schema.sql     tạo/nâng cấp bảng (tự chạy khi khởi động)
    │   ├── routing.rs     truy vấn cho API chính
    │   ├── backends.rs    bảng tenant_backend
    │   ├── mappings.rs    mapping user/agent
    │   └── jobs.rs        lịch và lịch sử chạy
    └── http/          ghép router, định dạng lỗi giống Django REST Framework
```

Ngoài `src/`, thư mục `api-contracts-rs/` chứa package `api-contracts` (bản Rust của `drf-api-contracts`), được khai báo trong `Cargo.toml` bằng `path`.

---

## 3. Chạy thử trên máy (local)

Yêu cầu: Docker Engine + Docker Compose v2. Máy build cần Internet để tải thư viện Rust (chỉ lần đầu).

```bash
cp .env.example .env
# Mở .env, ít nhất đổi ADMIN_PASSWORD
docker compose up -d --build
docker compose logs -f tenant_resolver nginx     # xem log, Ctrl+C để thoát
```

Lần build đầu mất vài phút (biên dịch Rust). Các lần sau nhanh hơn nhờ cache.

Kiểm tra:

| Mở | Kết quả mong đợi |
|---|---|
| http://localhost:8080/healthz | `ok` (nginx) |
| http://localhost:8080/admin/ | trang đăng nhập admin |

Đăng nhập bằng `ADMIN_USERNAME` / `ADMIN_PASSWORD` trong `.env`.

> **Lưu ý:** code Rust được viết ở môi trường không có Internet nên **chưa được biên dịch thử**.
> Nếu `docker compose up --build` báo lỗi ở bước `cargo build`, gửi đoạn log lỗi để sửa.
> Sau lần build thành công đầu tiên, file `Cargo.lock` được cập nhật. Hãy commit file này.

---

## 4. File `.env`

Mọi cấu hình nằm trong `.env`. **Sửa xong chạy `docker compose up -d`**: Compose thấy cấu hình đổi và tạo lại container.
(Nếu chưa thấy thay đổi, chạy `docker compose up -d --force-recreate tenant_resolver`.)

| Biến | Bắt buộc | Ý nghĩa |
|---|---|---|
| `ADMIN_USERNAME`, `ADMIN_PASSWORD` | có (để dùng admin) | tài khoản admin. Thiếu một trong hai thì admin bị tắt (API trả 503) |
| `DATABASE_URL` | có | `postgres://user:pass@host:5432/db` |
| `POSTGRES_USER/PASSWORD/DB` | local | tạo database trong container `postgres` (chỉ bản local) |
| `AAD_AUDIENCE`, `AAD_JWKS_URL` | không | mặc định giống bản Django |
| `HTTPS_PROXY` | không | proxy ra Internet nếu mạng công ty bắt buộc (chỉ khi gọi Microsoft) |
| `NGINX_INTERNAL_BASE_URL` | không | nơi gọi backend khi sync. Local `http://nginx`, production `http://nginx:8080` |
| `NGINX_INTERNAL_HOST_HEADER` | không | header Host khi sync (mặc định `localhost`) |
| `BACKEND_SYNC_CONNECT_TIMEOUT`, `BACKEND_SYNC_READ_TIMEOUT` | không | timeout khi gọi backend (5 s / 60 s) |
| `ROUTING_SYNC_TOKEN` | **có** (khi sync) | token Bearer gửi tới `/internal/*` của core backend |
| `SYNC_LONGPOLL_WAIT` | không | thời gian long-poll `/internal/changes` (mặc định 30 s, tối đa 30) |
| `SYNC_ENABLED` | không | `false` thì không chạy long-poll và lịch không tự chạy (vẫn bấm "Chạy ngay" được) |
| `USER_SYNC_INTERVAL`, `AGENT_SYNC_INTERVAL` | không | chu kỳ ban đầu (giây), **chỉ dùng lần đầu** khi chưa có lịch trong database |
| `HOST_PORT` | không | cổng public của nginx local (mặc định 8080) |
| `DB_MAX_CONNECTIONS`, `AAD_JWKS_CACHE_TTL`, `RUST_LOG`, `LOG_FORMAT` | không | tinh chỉnh, xem `.env.example` |

---

## 5. Trang admin (`/admin/`)

### Tab "Backend"
- **Thêm backend:** nhập tên và **URL backend** (`http://host:port` hoặc `https://host:port`), rồi bấm Tạo.
  `prefix_key` được sinh tự động (10 ký tự a-z0-9), giống Django admin.
  Sau vài giây, `https://<domain>/t/<prefix_key>/...` được chuyển tới URL đó.
- **Sửa:** đổi tên, URL, Active, `computer_sync_version`. `prefix_key` không sửa được. Xóa trống URL thì nginx không định tuyến backend đó nữa.
- **Tắt (inactive)** backend thì nginx cũng ngừng định tuyến nó, và sync bỏ qua nó.
- **Xóa:** phải gõ lại `prefix_key` để xác nhận. **Mọi mapping user/agent của backend đó bị xóa theo** (giống CASCADE của Django).
- **Mapping:** xem (chỉ đọc) danh sách user/agent đã sync về backend, có ô tìm kiếm và lọc theo active.
- Cột **URL (nginx)**: nếu hiện "chưa có", nginx trả 404 cho backend đó. Đặt URL là xong.

### Tab "Nginx": nginx được cập nhật thế nào
**Database là nguồn duy nhất.** Tenant Resolver sinh file map nginx (`backends.admin.map`, nằm trong volume Docker `nginx_admin`)
từ các backend **đang active** có URL. File được sinh lại ở ba thời điểm:
1. **Ngay lập tức** khi tạo, sửa hoặc xóa backend.
2. **Định kỳ** theo job `render_nginx_map` (mặc định 60 giây, sửa ở tab "Lịch chạy"). Job này chỉ ghi file khi nội dung thật sự đổi.
3. Khi bấm **Force reload nginx**: sinh lại file **và** bắt nginx reload ngay, kể cả khi file không đổi.

Container nginx chạy `deploy/nginx/watch-maps.sh`. Vài giây một lần, script làm như sau:
- Thấy file map đổi, hoặc có yêu cầu Force, thì chạy `nginx -t`.
- Kiểm tra đạt thì `nginx -s reload`. Không đạt thì **giữ nguyên cấu hình đang chạy**, nên không làm sập định tuyến.
- Ghi kết quả ra file trạng thái. Tab "Nginx" hiển thị kết quả đó (● OK / ● LỖI, kèm nội dung `nginx -t`) và toàn bộ bảng định tuyến.

> File `deploy/nginx/<môi trường>/tenants/backends.map` là **file tĩnh, để trống**. Nginx vẫn cần file này tồn tại.
> Không dùng nó nữa. Nếu file còn dòng của backend nào, trang admin không cho đặt URL cho backend đó.

### Tab "Lịch chạy" (thay Celery beat)
Mỗi task có các phần sau:
- **Bật lịch** (bật/tắt) và **Chu kỳ (giây)**, tối thiểu 5 giây. Bấm **Lưu** để áp dụng ngay, không cần khởi động lại.
- **Chạy ngay:** chạy task trong nền. Nếu task đang chạy, hệ thống báo 409.
- **Kết quả gần nhất:** số backend thành công, lỗi, không đổi.

| Task | Thay cho Celery task | Làm gì |
|---|---|---|
| `sync_all_backend_users` | `tenant.tasks.sync_all_backend_users` | kiểm tra stream `users` của từng backend active (epoch, version, số lượng qua `/internal/digest`); lệch thì resync |
| `sync_all_backend_agents` | `tenant.tasks.sync_all_backend_agents` | như trên cho stream `agents` |

Đồng bộ chính **không** chạy theo lịch nữa mà chạy liên tục bằng long-poll (`src/jobs/stream.rs`):
mỗi backend active có 2 vòng lặp (`users`, `agents`). Lần đầu (chưa có cursor) tải
`/internal/snapshot/{entity}` rồi replay `/internal/changes`; sau đó gọi
`/internal/changes/{entity}?since=<version>&epoch=<epoch>&wait=30` liên tục, áp dụng thay đổi cùng cursor
trong một transaction. Gặp `mode: "reset"` thì tải lại toàn bộ. Cursor lưu ở bảng `rust_sync_cursor`.

Dữ liệu lưu: chỉ key. User là `entra:<tid>:<oid>` (cột `user_id`), agent là UUID của agent (cột `agent_id`). API `by-id-token` ghép key từ claim `tid` và `oid` của id_token.
| `render_nginx_map` | (mới) | sinh lại file map nginx từ database, mặc định 60 giây |

Lần đầu khởi động, lịch của 2 job sync được tạo theo thứ tự ưu tiên sau:
1. Lịch Celery beat cũ (bảng `django_celery_beat_*`), nếu dùng lại database của bản Django và lịch đó là kiểu interval.
2. Giá trị `USER_SYNC_INTERVAL` / `AGENT_SYNC_INTERVAL` trong `.env`.
3. Mặc định 300 s / 60 s.

Khác Celery ở một điểm: một task **không chạy chồng lên chính nó**. Nếu lần trước chưa xong, lần sau đợi lần trước xong rồi mới chạy.

### Tab "Lịch sử chạy"
Gồm 500 lần chạy gần nhất của mỗi task: ai kích hoạt (`schedule` hay `manual`), thời gian, và kết quả JSON đầy đủ (giống giá trị task Celery trả về).
Một backend lỗi không làm hỏng cả lần chạy. Backend đó được ghi `"status": "failed"` cùng tên lỗi.

---

## 6. API

Gọi qua nginx: `http://<host>:8080` (local) hoặc `https://<domain>` (production).

### 6.1 API routing (không cần đăng nhập, giống hệt bản Django)

Nginx đổi `/routing/...` thành `/api/routing/...`.

```bash
# Theo id_token (Microsoft)
curl -X POST http://localhost:8080/routing/auth/backend-info/by-id-token/ \
     -H "Content-Type: application/json" -d '{"id_token": "eyJ0eXAiOi..."}'

# Theo agent_id
curl -X POST http://localhost:8080/routing/auth/backend-info/by-agent-id/ \
     -H "Content-Type: application/json" -d '{"agent_id": "U2I2R93ZK0AzG2TYvUalP_RD_rIMtJZ0"}'
```

| Kết quả | Body |
|---|---|
| 200 | `{"mappings": [{"backend_name": "Backend 1", "prefix": "/t/<prefix_key>"}]}` |
| 400 thiếu field | `{"agent_id": ["This field is required."]}` |
| 400 token sai/hết hạn | `{"detail": "Microsoft Token is invalid or expired"}` |
| 404 | `{"detail": "No backend access found for this user."}` (hoặc `... this agent.`) |

### 6.2 API admin (cần username + password)

Gửi tài khoản theo **một trong hai** cách:
- Header Basic Auth: `curl -u admin:matkhau ...`
- Trong body JSON: `{"username": "admin", "password": "matkhau", ...các field khác}`

Với các lệnh GET, dùng Basic Auth.

| Method | Đường dẫn | Body / tham số | Kết quả |
|---|---|---|---|
| POST | `/api/admin/login` | – | 200 nếu đúng tài khoản |
| GET | `/api/admin/backends` | – | danh sách backend |
| POST | `/api/admin/backends` | `name` (bắt buộc), `upstream_url`, `is_active`, `computer_sync_version` | 201 + backend mới + kết quả sinh map (`nginx_map`) |
| GET | `/api/admin/backends/{id}` | – | 1 backend |
| PATCH | `/api/admin/backends/{id}` | `name`, `upstream_url` (`""` = bỏ), `is_active`, `computer_sync_version` (đều tùy chọn) | backend sau khi sửa |
| DELETE | `/api/admin/backends/{id}` | – | `{"deleted": {"backend":1,"users":n,"agents":m}}` |
| GET | `/api/admin/backends/{id}/users` | `?search=&active=true/false&limit=` | mapping user |
| GET | `/api/admin/backends/{id}/agents` | như trên | mapping agent |
| GET | `/api/admin/nginx` | – | bảng định tuyến, vấn đề, trạng thái reload gần nhất |
| POST | `/api/admin/nginx/reload` | – | 202: sinh lại map và bắt nginx reload ngay (Force) |
| GET | `/api/admin/schedules` | – | lịch + lần chạy gần nhất |
| PATCH | `/api/admin/schedules/{name}` | `enabled`, `interval_secs` | lịch sau khi sửa |
| POST | `/api/admin/schedules/{name}/run` | – | 202 `{"run_id": ...}`, 409 nếu đang chạy |
| GET | `/api/admin/task-runs` | `?task=&limit=` | lịch sử chạy |

Ví dụ:

```bash
# Tạo backend kèm URL (mật khẩu trong body)
curl -X POST http://localhost:8080/api/admin/backends \
     -H "Content-Type: application/json" \
     -d '{"username":"admin","password":"matkhau","name":"Backend A","upstream_url":"https://backend-a.hc.apac.bosch.com:8443"}'

# Force reload nginx
curl -u admin:matkhau -X POST http://localhost:8080/api/admin/nginx/reload

# Tắt backend id=3 (Basic Auth)
curl -u admin:matkhau -X PATCH http://localhost:8080/api/admin/backends/3 \
     -H "Content-Type: application/json" -d '{"is_active": false}'

# Đổi chu kỳ sync user thành 10 phút
curl -u admin:matkhau -X PATCH http://localhost:8080/api/admin/schedules/sync_all_backend_users \
     -H "Content-Type: application/json" -d '{"interval_secs": 600}'

# Chạy sync agent ngay
curl -u admin:matkhau -X POST http://localhost:8080/api/admin/schedules/sync_all_backend_agents/run
```

Lỗi xác thực: `401 {"detail": "Invalid username or password."}`. Thiếu tài khoản trong `.env`: `503`.

### 6.3 OpenAPI cho Apidog

Tài liệu OpenAPI 3.1 được sinh tự động từ package `api-contracts` (`src/openapi/mod.rs`), gồm 2 API routing và 14 API admin (`PUT` là bí danh của `PATCH` nên cũng được khai báo).

```bash
# Cách 1: xuất ra file (không cần database)
docker compose run --rm tenant_resolver openapi > openapi.json

# Cách 2: lấy qua HTTP (cần tài khoản admin)
curl -u admin:matkhau http://localhost:8080/openapi.json -o openapi.json
```

Trong Apidog: **Import data → OpenAPI/Swagger** rồi chọn file `openapi.json` (hoặc dán URL nếu Apidog truy cập được máy chủ).

- Tài liệu chỉ **mô tả** response. Hình dạng response vẫn giống Django REST Framework (`{"detail": ...}`, `{"mappings": [...]}`), nên handler không đổi và không dùng envelope `{"data": ...}` của api-contracts.
- Endpoint routing trong tài liệu là đường dẫn của service (`/api/routing/...`). Qua nginx, client gọi `/routing/...`.
- Thêm hoặc sửa API: cập nhật struct và `operations()` trong `src/openapi/mod.rs`. Test `document_lists_every_route` sẽ báo nếu danh sách route trong test không khớp tài liệu.

---

## 7. Triển khai production

### 7.1 Chuẩn bị trên server
1. Cài Docker + Compose v2.
2. Copy repo lên server.
3. Đặt chứng chỉ HTTPS vào thư mục `ssl_certifactes/` (cùng tên file như bản Django: `hc-c-008c0.hc.apac.bosch.com.pem` và `.key`).
   Thư mục này **không** nằm trong zip, lấy từ repo cũ.
4. Tạo `.env` từ `.env.example`, rồi sửa:
   - `ADMIN_PASSWORD`: đặt mật khẩu mạnh.
   - `DATABASE_URL`: trỏ tới PostgreSQL production.
   - `NGINX_INTERNAL_BASE_URL=http://nginx:8080`.
   - Xóa hoặc bỏ qua các dòng `POSTGRES_*` (bản production không chạy PostgreSQL trong Docker).
5. Để file `deploy/nginx/production/tenants/backends.map` **trống** (chỉ comment). Địa chỉ các backend sẽ đặt trên admin ở bước 7.4.

### 7.2 Dùng lại database của bản Django
Trỏ `DATABASE_URL` vào đúng database cũ. Khi khởi động, bản Rust:
- **dùng nguyên** các bảng `tenant_backend`, `tenant_usertenantresolver`, `tenant_agenttenantresolver`, nên backend và mapping cũ giữ nguyên;
- tạo thêm 2 bảng mới `rust_periodic_task` và `rust_task_run`, và thêm cột `upstream_url` (mặc định rỗng) vào `tenant_backend`. Django bỏ qua cột này;
- đọc lịch Celery beat cũ (nếu có) để tạo lịch sync;
- **không đụng** vào các bảng khác của Django (`auth_*`, `django_*`…).

Nên **backup database trước** khi chuyển:

```bash
pg_dump "$DATABASE_URL" > backup_truoc_khi_chuyen.sql
```

### 7.3 Chuyển đổi
```bash
# Dừng stack Django cũ (ở thư mục repo cũ)
docker compose -f docker-compose.production.yml down

# Chạy bản Rust (ở thư mục repo mới)
docker compose -f docker-compose.production.yml up -d --build
docker compose -f docker-compose.production.yml logs -f tenant_resolver
```

Trong log phải thấy các dòng `schedule created` (lần đầu), `scheduler started` và `tenant resolver listening`.

### 7.4 Kiểm tra sau khi chuyển
1. Mở `https://<domain>/admin/`, đăng nhập, rồi kiểm tra danh sách backend có đủ.
   **Đặt URL cho từng backend cũ.** Lấy địa chỉ từ `backends.map` của bản Django cũ: dòng `qlporzk7ct  hc-c-008c0.hc.apac.bosch.com:8443;`
   thành URL `https://hc-c-008c0.hc.apac.bosch.com:8443` (production cũ luôn dùng https). Chưa đặt URL thì nginx trả 404 cho backend đó.
2. Tab "Nginx" phải hiện **● OK**. Ở tab "Lịch chạy", bấm **Chạy ngay** cho từng job sync. Sang tab "Lịch sử chạy" và kiểm tra `succeeded` với `failed: 0`.
3. Gọi thử API `by-agent-id` với một agent_id thật, phải nhận 200.
4. Đăng nhập thử từ frontend (luồng `by-id-token`).

### 7.5 Quay lại bản Django nếu cần
Bản Rust không xóa bảng hay cột nào của Django (chỉ thêm cột `upstream_url` có giá trị mặc định). Dừng bản Rust và chạy lại stack Django cũ với cùng database là được.
Bảng `django_celery_beat_*` vẫn giữ lịch cũ.

---

## 8. Vận hành hằng ngày

| Việc | Lệnh (production thêm `-f docker-compose.production.yml`) |
|---|---|
| Xem log | `docker compose logs -f tenant_resolver` |
| Khởi động lại | `docker compose restart tenant_resolver` |
| Cập nhật code | `git pull && docker compose up -d --build` |
| Đổi mật khẩu admin | sửa `.env` → `docker compose up -d` |
| Thêm / sửa / xóa backend | trang admin (nginx tự reload) |
| Ép nginx reload | trang admin, tab Nginx, **Force reload nginx** |
| Xem nginx có reload không | `docker compose logs -f nginx` (dòng `[watch-maps]`) |
| Chạy sync bằng lệnh | `docker compose exec tenant_resolver tenant-resolver sync-users` (hoặc `sync-agents`) |
| Kiểm tra sống | `docker compose ps` (cột STATUS phải là `healthy`) |

Container chỉ có **1 bản chạy** là đủ. Nếu chạy nhiều bản, lịch sync vẫn không bị chạy trùng (database chỉ cho 1 bản nhận mỗi lần chạy theo lịch).
Nhưng nút "Chạy ngay" có thể chạy song song ở các bản khác nhau.

---

## 9. Xử lý sự cố

| Triệu chứng | Nguyên nhân thường gặp | Cách xử lý |
|---|---|---|
| Admin báo "Admin is disabled…" (503) | thiếu `ADMIN_USERNAME` hoặc `ADMIN_PASSWORD` | thêm vào `.env`, rồi `docker compose up -d` |
| Đăng nhập đúng vẫn 401 | `.env` đã sửa nhưng container chưa được tạo lại | `docker compose up -d --force-recreate tenant_resolver` |
| `by-id-token` luôn trả "Microsoft Token is invalid or expired" | không gọi được Microsoft (proxy/CA), sai `AAD_AUDIENCE`, hoặc token hết hạn | xem log có dòng `JWKS refresh failed`; đặt `HTTPS_PROXY` nếu mạng cần |
| Sync lỗi `Could not fetch ... for <prefix_key>` | backend chưa có URL, URL sai, hoặc sai `NGINX_INTERNAL_BASE_URL` | xem tab Nginx; production phải là `http://nginx:8080` |
| Admin báo "... đang được khai báo trong file backends.map" khi đặt URL | file tĩnh còn dòng của backend đó | xóa dòng đó trong `backends.map`, đợi vài giây rồi lưu lại |
| Tab Nginx báo "Chưa nhận được trạng thái từ nginx" | nginx không chạy `watch-maps.sh`, hoặc không dùng chung volume `nginx_admin` | kiểm tra `command` và `volumes` của nginx trong file compose |
| Tab Nginx báo ● LỖI `nginx -t failed` | file map hoặc cấu hình sai; nginx vẫn chạy với cấu hình cũ | đọc nội dung lỗi trên tab, sửa rồi bấm Force |
| Lịch không tự chạy | `SYNC_ENABLED=false` hoặc lịch đang tắt | tab "Lịch chạy" có báo; bật lại |
| Log ghi `database not ready` | PostgreSQL chưa sẵn sàng hoặc sai `DATABASE_URL` | service tự thử lại 30 lần (khoảng 1 phút); kiểm tra URL, user, mật khẩu |
| Build lỗi ở `cargo build` | code chưa được biên dịch thử (xem mục 3) | gửi log lỗi để sửa |

---

## 10. Bảo mật (mức tối thiểu, như yêu cầu)

- Admin dùng **một tài khoản duy nhất** trong `.env`, mật khẩu gửi kèm mọi request. **Bắt buộc dùng HTTPS** ở production (đã cấu hình trong `nginx.production.conf`).
- Trình duyệt lưu thông tin đăng nhập trong `sessionStorage`. Đóng tab là mất. Bấm "Đăng xuất" để xóa ngay.
- Mỗi lần nhập sai mật khẩu, server chờ 0,5 giây và ghi log `admin login failed`.
- Nên giới hạn `/admin/` và `/api/admin/` chỉ cho mạng nội bộ. Ví dụ thêm vào nginx production:

  ```nginx
  location ~ ^/(admin|api/admin)/ {
      allow 10.0.0.0/8;
      deny all;
      proxy_pass http://$tenant_svc;
      proxy_set_header Host $host;
      proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
      proxy_set_header X-Forwarded-Proto $scheme;
  }
  ```

---

## 11. Dành cho người sửa code

```bash
cargo build                    # biên dịch
cargo test                     # unit test
TEST_DATABASE_URL=postgres://user:pass@localhost:5432/test_db cargo test   # thêm test database (XÓA dữ liệu trong DB đó)
cargo run -- serve             # chạy trực tiếp, đọc .env ở thư mục hiện tại
cargo run -- --help            # các lệnh: serve, migrate, sync-users, sync-agents, backend …
```

- Sửa giao diện admin: `src/admin/page.html`. File được nhúng vào binary, nên phải build lại.
- Thêm bảng hoặc cột: `src/db/schema.sql`. Chỉ dùng `CREATE ... IF NOT EXISTS` / `ADD COLUMN IF NOT EXISTS`, vì file chạy mỗi lần khởi động.
- Thêm một tính năng mới: tạo thư mục riêng trong `src/` (handler trong `admin/` hoặc `routing/`, truy vấn trong `db/`), rồi đăng ký route trong `mod.rs` của nó.
