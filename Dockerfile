# syntax=docker/dockerfile:1
FROM rust:1.99-bookworm AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY gui/index.html ./gui/index.html
COPY logo.png ./logo.png
RUN cargo build --locked --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates python3-venv \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 nexus \
    && useradd --uid 10001 --gid nexus --no-create-home nexus \
    && mkdir -p /data /downloads \
    && chown nexus:nexus /data /downloads \
    && chmod 700 /data
COPY requirements-browser.txt /tmp/requirements-browser.txt
RUN python3 -m venv /opt/browser \
    && /opt/browser/bin/pip install --only-binary=:all: --no-cache-dir -r /tmp/requirements-browser.txt \
    && /opt/browser/bin/python -c "from curl_cffi import requests" \
    && rm /tmp/requirements-browser.txt
COPY browser_request.py /usr/local/lib/nexus/browser_request.py
COPY --from=build /build/target/release/nexus-downloader /usr/local/bin/nexus-downloader
COPY --chmod=755 docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
ENV NEXUS_DATA_DIR=/data NEXUS_DOWNLOAD_DIR=/downloads NEXUS_LISTEN=0.0.0.0:8000
ENV NEXUS_PYTHON=/opt/browser/bin/python NEXUS_BROWSER_HELPER=/usr/local/lib/nexus/browser_request.py
EXPOSE 8000
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 CMD ["nexus-downloader", "--healthcheck"]
ENTRYPOINT ["docker-entrypoint.sh"]
