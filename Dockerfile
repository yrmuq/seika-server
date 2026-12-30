# syntax=docker/dockerfile:1.7
FROM ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd AS builder

ENV DEBIAN_FRONTEND=noninteractive
RUN --mount=type=bind,source=packaging/image/ubuntu.txt,target=/tmp/ubuntu.txt \
    apt-get -o Acquire::Retries=3 --error-on=any update \
    && apt-get -y --no-install-recommends upgrade \
    && apt-get install -y --no-install-recommends \
    build-essential \
    ca-certificates \
    cargo \
    pkg-config \
    rustc \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY migrations ./migrations
COPY src ./src

RUN cargo build --release --locked

FROM ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd AS runtime

ENV DEBIAN_FRONTEND=noninteractive
RUN --mount=type=bind,source=packaging/image/ubuntu.txt,target=/tmp/ubuntu.txt \
    apt-get -o Acquire::Retries=3 --error-on=any update \
    && apt-get -y --no-install-recommends upgrade \
    && apt-get install -y --no-install-recommends \
    ca-certificates \
    tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && if dpkg-query -W -f='${db:Status-Status}' pebble 2>/dev/null | grep -qx installed; then dpkg --purge pebble; fi \
    && rm -f /usr/bin/pebble \
    && useradd --system --uid 10001 --create-home --shell /usr/sbin/nologin seika \
    && mkdir -p /app /data/storage \
    && chown -R seika:seika /app /data

WORKDIR /app
COPY --from=builder /src/target/release/seika-server /usr/local/bin/seika-server
COPY --chown=seika:seika admin-ui /app/admin-ui
COPY --chown=seika:seika languages /app/languages

# Import the complete Ubuntu filesystem without retaining its unused supervisor in a lower layer.
FROM scratch
COPY --from=runtime / /
WORKDIR /app

ENV PUBLIC_BIND_ADDR=0.0.0.0:8080 \
    ADMIN_BIND_ADDR=0.0.0.0:8081 \
    STORAGE_LOCAL_DIR=/data/storage \
    LANGUAGES_DIR=/app/languages \
    ADMIN_UI_DIR=/app/admin-ui

VOLUME ["/data/storage"]
EXPOSE 8080 8081

USER seika:seika
ENTRYPOINT ["/usr/local/bin/seika-server"]
