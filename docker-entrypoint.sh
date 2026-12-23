#!/bin/sh
set -eu
# Docker creates missing bind-mount directories as root on Linux.
# Prepare only these two directories, then drop privileges before starting Rust.
mkdir -p "$NEXUS_DATA_DIR" "$NEXUS_DOWNLOAD_DIR"
chown 10001:10001 "$NEXUS_DATA_DIR" "$NEXUS_DOWNLOAD_DIR"
chmod 700 "$NEXUS_DATA_DIR"
exec setpriv --reuid=10001 --regid=10001 --init-groups nexus-downloader "$@"
