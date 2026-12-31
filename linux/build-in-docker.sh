#!/bin/bash
# linux/build.sh in Ubuntu 22.04, so that the programs run on every distribution since then (C library 2.35).
#   linux/build-in-docker.sh [--chat <folder of QwkChat's source>]
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
chat=$root/../QwkChat-Multimodal
if [ "${1:-}" = --chat ]; then chat=$2; fi
chat=$(cd "$chat" && pwd)

docker build -t qwk-linux-build - <<'DOCKER'
FROM docker.io/library/ubuntu:22.04
RUN apt-get update && apt-get install -y --no-install-recommends build-essential ca-certificates curl dpkg-dev libasound2-dev libfontconfig1-dev pkg-config squashfs-tools
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo
RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal
DOCKER

mkdir -p "$root/target/linux"
# (the sources are only read, and what's made belongs to the user who runs this)
docker run --rm --user "$(id -u):$(id -g)" \
    -e HOME=/tmp/home -e CARGO_HOME=/tmp/home/cargo -e PATH=/opt/cargo/bin:/usr/bin:/bin \
    -v "$root:/src/QwkTray-Model-Manager" -v "$chat:/src/QwkChat-Multimodal:ro" \
    qwk-linux-build bash -c 'mkdir -p "$HOME" && /src/QwkTray-Model-Manager/linux/build.sh --chat /src/QwkChat-Multimodal'
