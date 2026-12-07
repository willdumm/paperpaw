#!/bin/sh
# Builds code plugins as files for the X4 Classic (S3), inside the build
# image: the S3's core libraries (tools/xtensa-std) installed into the esp
# toolchain first, then tools/plugin-files7/build.sh. Personal fork only.
#
#   tools/xteink-docker/plugin-s3.sh <out-dir> <plugin-id>
set -eu
out=$(mkdir -p "$1" && cd "$1" && pwd)
id=$2
repo=$(cd "$(dirname "$0")/../.." && pwd)
exec docker run --rm -v "$repo:/src" -v "$out:/out" \
  -v paperpaw-cargo-registry:/opt/cargo/registry \
  -v paperpaw-cargo-git:/opt/cargo/git \
  -v paperpaw-target:/target -e CARGO_TARGET_DIR=/target \
  -e HOST_IDS="$(id -u):$(id -g)" -e ID="$id" -w /src paperpaw-xteink sh -euc '
    mkdir -p /target/std /target/ppn
    tools/xtensa-std/build.sh /target/std
    tools/xtensa-std/install.sh /target/std/paperpaw-xtensa-std-*.tar.gz
    # A new plugin enters the lock file; nothing else moves.
    (cd tools/plugin-files7 && cargo +esp tree -q -e normal > /dev/null)
    tools/plugin-files7/build.sh x4-classic /target/ppn --only "$ID"
    install -m 644 -o "${HOST_IDS%:*}" -g "${HOST_IDS#*:}" /target/ppn/"$ID"-*-x4-classic.ppn /out/
  '
