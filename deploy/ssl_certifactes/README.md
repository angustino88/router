# Certificates and keys

Everything in this folder except this README is ignored by git: copy the files onto each server by hand.
Nothing in git names these files: the server's own `nginx.prd.conf` and `.env` do.

| File | Used by | Named in |
|---|---|---|
| HTTPS certificate of the public domain (PEM: the certificate, then the intermediate CAs) | nginx (`docker-compose.production.yml`) | `ssl_certificate` in `deploy/nginx/production/nginx.prd.conf` |
| Its private key | nginx | `ssl_certificate_key` in `nginx.prd.conf` |
| Company CA certificates (`.crt`, PEM), for the corporate TLS inspection when the Router calls Microsoft | Router image (Docker build) | `CA_CERTIFICATES=<file> <file>` (space separated, empty = public CAs only) |

- Give file names only, no folder: the folder is mounted at `/etc/nginx/ssl` for nginx and read by the Docker build.
- Several servers can share this folder: each one picks its own certificate in its own `nginx.prd.conf`.
- Private keys (`*.key`, `*.pem`, `*.csr`) never reach the Docker build (`.dockerignore`); nginx reads them at run time, read-only.
- After changing `CA_CERTIFICATES`, rebuild: `docker compose -f docker-compose.production.yml up -d --build`.
  After changing the certificate in `nginx.prd.conf`, restart nginx: `docker compose -f docker-compose.production.yml restart nginx`.
