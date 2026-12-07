#!/bin/sh
# Runs a command in shells/xteink inside the build image (Dockerfile here).
# The repository is mounted at /src; the cargo registry and the target
# directory are docker volumes. CARGO_TARGET_DIR is /target.
set -eu
repo=$(cd "$(dirname "$0")/../.." && pwd)
exec docker run --rm -v "$repo:/src" \
  -v paperpaw-cargo-registry:/opt/cargo/registry \
  -v paperpaw-cargo-git:/opt/cargo/git \
  -v paperpaw-target:/target -e CARGO_TARGET_DIR=/target \
  -w "/src/${PAPERPAW_DIR:-shells/xteink}" paperpaw-xteink "$@"
