# syntax=docker/dockerfile:1

FROM --platform=$BUILDPLATFORM alpine:3.22 AS download

ARG TARGETARCH
ARG BAIDUPCS_VERSION=4.0.2

RUN set -eu; \
    apk add --no-cache ca-certificates curl unzip; \
    case "${TARGETARCH}" in \
      amd64) archive_sha256=b5f51388b510433668ca22fa5a1cb8840fb4d9725c5edc830554645010a62339 ;; \
      arm64) archive_sha256=d3568749f6475f9409b2d395466fa495133ca97f0582dbb15649a7074ed0b7fc ;; \
      *) echo "Unsupported architecture: ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    archive="BaiduPCS-Go-v${BAIDUPCS_VERSION}-linux-${TARGETARCH}.zip"; \
    curl --fail --location --retry 3 --silent --show-error --output "/tmp/${archive}" \
      "https://github.com/qjfoidnh/BaiduPCS-Go/releases/download/v${BAIDUPCS_VERSION}/${archive}"; \
    echo "${archive_sha256}  /tmp/${archive}" | sha256sum -c -; \
    unzip -p "/tmp/${archive}" "BaiduPCS-Go-v${BAIDUPCS_VERSION}-linux-${TARGETARCH}/BaiduPCS-Go" \
      > /usr/local/bin/BaiduPCS-Go; \
    chmod 755 /usr/local/bin/BaiduPCS-Go

RUN set -eu; \
    curl --fail --location --retry 3 --silent --show-error --output /BaiduPCS-Go.LICENSE \
      "https://raw.githubusercontent.com/qjfoidnh/BaiduPCS-Go/v${BAIDUPCS_VERSION}/LICENSE"; \
    echo "ddadea2805326e3cb072a8b6769885fc1399475922e4c7d60f5e9f8e28c63e3d  /BaiduPCS-Go.LICENSE" | sha256sum -c -

FROM rust:1.99-alpine AS web-build
ARG TARGETARCH
RUN apk add --no-cache musl-dev
ENV CARGO_TARGET_DIR=/build/target
WORKDIR /build/src/backend
COPY src/backend/Cargo.toml src/backend/Cargo.lock ./
COPY src/backend/schema.sql ./
COPY src/backend/migrations/ ./migrations/
COPY src/backend/src/ ./src/
COPY src/browser/Cargo.toml src/browser/Cargo.lock ../browser/
COPY src/browser/src/ ../browser/src/
COPY src/frontend/ ../frontend/
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,id=download_manager-${TARGETARCH},target=/build/target,sharing=locked \
    cargo build --locked --release && cp /build/target/release/download_manager /download_manager

FROM alpine:3.22

RUN set -eu; \
    apk add --no-cache \
      ca-certificates \
      chromium \
      font-wqy-zenhei \
      su-exec \
      tini \
      tzdata; \
    mkdir -p /config /downloads /data /licenses; \
    chown 1000:1000 /config /downloads /data

COPY --from=download /usr/local/bin/BaiduPCS-Go /usr/local/bin/BaiduPCS-Go
COPY --from=web-build /download_manager /usr/local/bin/download_manager
COPY docker/entrypoint.sh /entrypoint.sh
COPY LICENSE /licenses/Download-Manager.txt
COPY --from=download /BaiduPCS-Go.LICENSE /licenses/BaiduPCS-Go.txt

ENV HOME=/config \
    XDG_CONFIG_HOME=/config/.chromium-config \
    XDG_CACHE_HOME=/tmp/chromium-cache \
    CHROMIUM_NO_SANDBOX=1 \
    BAIDUPCS_GO_CONFIG_DIR=/config \
    WEB_BIND=0.0.0.0:8080
WORKDIR /downloads
EXPOSE 8080

ENTRYPOINT ["/sbin/tini", "--", "/bin/sh", "/entrypoint.sh"]
CMD ["serve"]
