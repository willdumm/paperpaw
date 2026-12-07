# The firmware's build tools for a host that cannot run espup's prebuilt
# toolchains (NixOS): what .github/actions/xteink-tools installs, at the
# versions of shells/xteink/versions.env. Personal fork only.
#
#   docker build -t paperpaw-xteink tools/xteink-docker
#   tools/xteink-docker/run.sh cargo +esp x4classic
FROM ubuntu:24.04
ARG ESP_RUST_VERSION=1.97.0.0
ARG ESP_GCC_VERSION=14.2.0_20241119
ARG ESPUP_VERSION=0.17.1
ARG ESPUP_SHA256=dbe54e9907b687809dbe1b955731569ed6df2b525362710d676256c5c8cf9ccd
ARG RUST_VERSION=1.99.0
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      ca-certificates curl git build-essential pkg-config clang-18 cmake ninja-build python3 libudev-dev \
    && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal --default-toolchain ${RUST_VERSION} \
    && rustup component add rustfmt clippy rust-src llvm-tools \
    && rustup target add riscv32imc-unknown-none-elf
RUN curl -sSfL --retry 3 -o /opt/cargo/bin/espup \
      https://github.com/esp-rs/espup/releases/download/v${ESPUP_VERSION}/espup-x86_64-unknown-linux-gnu \
    && echo "${ESPUP_SHA256}  /opt/cargo/bin/espup" | sha256sum -c - \
    && chmod +x /opt/cargo/bin/espup \
    && espup install --targets esp32s3 --toolchain-version ${ESP_RUST_VERSION} \
         --crosstool-toolchain-version ${ESP_GCC_VERSION} --export-file /opt/export-esp.sh \
    && rustc +esp --version | grep -qF "(${ESP_RUST_VERSION})"
# The registry and the build outputs live in volumes (run.sh), so the tree
# mounted from the host gets no root-owned target directory.
RUN printf '#!/bin/sh\n. /opt/export-esp.sh\nexec "$@"\n' > /usr/local/bin/with-esp && chmod +x /usr/local/bin/with-esp
# mbedTLS for the X4 (C3) is compiled by a `clang` (CI: the named clang-18).
RUN ln -s /usr/bin/clang-18 /usr/local/bin/clang && ln -s /usr/bin/clang++-18 /usr/local/bin/clang++
ENTRYPOINT ["/usr/local/bin/with-esp"]
