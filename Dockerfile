# Router image. Build from the repository root:  docker build -t router .
FROM rust:1.91-bookworm AS build
WORKDIR /app
# Dependency layer, cached until Cargo.toml / Cargo.lock change.
# Not --locked on the first build: Cargo.lock still lists crates that are no longer used and is pruned.
# Commit the updated Cargo.lock afterwards; --locked can then be added back.
COPY Cargo.toml Cargo.lock ./
COPY api-contracts-rs ./api-contracts-rs
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release && rm -rf src
COPY src ./src
RUN touch src/main.rs && cargo build --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install --no-install-recommends -y ca-certificates \
    && rm -rf /var/lib/apt/lists/*
# Company CA certificates (corporate TLS inspection, Microsoft JWKS): the files named in CA_CERTIFICATES
# (space separated, from .env through the compose file), read from deploy/ssl_certifactes/ (not in git).
# The folder is only mounted during this step, so nothing else of it ends up in the image.
# Empty CA_CERTIFICATES: the image trusts the public CAs only.
ARG CA_CERTIFICATES=""
RUN --mount=type=bind,source=deploy/ssl_certifactes,target=/tmp/certs \
    for c in $CA_CERTIFICATES; do \
        case "$c" in */*|.*) echo "CA_CERTIFICATES: $c must be a file name of deploy/ssl_certifactes/" >&2; exit 1 ;; esac; \
        [ -f "/tmp/certs/$c" ] || { echo "CA_CERTIFICATES: deploy/ssl_certifactes/$c not found" >&2; exit 1; }; \
        cp "/tmp/certs/$c" "/usr/local/share/ca-certificates/${c%.*}.crt"; \
    done; \
    update-ca-certificates
# Shared with the nginx container (generated map, reload requests). A new Docker volume copies this ownership.
RUN mkdir -p /nginx-admin && chown 65532:65532 /nginx-admin
COPY --from=build /app/target/release/router /usr/local/bin/router
USER 65532:65532
EXPOSE 8000
HEALTHCHECK --interval=10s --timeout=4s --start-period=20s --retries=3 CMD ["router", "healthcheck"]
ENTRYPOINT ["router"]
CMD ["serve"]
