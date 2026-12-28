# syntax=docker/dockerfile:1
# E6a dev worker image: the B5b/C2 node controller with the docker-local backend,
# built from this checkout. Build from the repository root:
#   docker build -f packaging/worker/Dockerfile -t aq-worker:dev .
# It talks only to the dedicated rootless sandbox daemon socket mounted at
# /run/aq-sandbox; it never needs or accepts the host Docker socket.
# Trusted node Git closure; no sandbox, credential or model inputs.
FROM debian:bookworm-slim@sha256:99c0b25c46d0214d5a2091092e7908907dcaecd6a962cde0ac700acee222b6f3 AS git-tools
RUN apt-get update && apt-get install -y --no-install-recommends \
    python3 ca-certificates build-essential xz-utils libssl-dev libcurl4-openssl-dev \
    libexpat1-dev zlib1g-dev && rm -rf /var/lib/apt/lists/*
COPY packaging/native-runtime/pins.json /inputs/pins.json
COPY scripts/prepare-git-runtime.py /inputs/prepare-git-runtime.py
RUN python3 /inputs/prepare-git-runtime.py /inputs/pins.json /inputs \
    && mkdir /git /git-lfs \
    && tar -xf /inputs/git-2.56.0.tar.xz -C /git --strip-components=1 \
    && tar --no-same-owner -xzf /inputs/git-lfs-linux-amd64-v3.8.1.tar.gz -C /git-lfs --strip-components=1
WORKDIR /git
# Git 2.56 enables optional Rust code by default; this stage uses the C toolchain.
RUN make -j2 prefix=/opt/aq-git-runtime RUNTIME_PREFIX=YesPlease NO_RUST=YesPlease NO_TCLTK=YesPlease NO_GETTEXT=YesPlease all \
    && make prefix=/opt/aq-git-runtime RUNTIME_PREFIX=YesPlease NO_RUST=YesPlease NO_TCLTK=YesPlease NO_GETTEXT=YesPlease install \
    && install -m 0755 /git-lfs/git-lfs /opt/aq-git-runtime/bin/git-lfs

FROM debian:bookworm-slim@sha256:99c0b25c46d0214d5a2091092e7908907dcaecd6a962cde0ac700acee222b6f3 AS git-lfs-check
RUN apt-get update && apt-get install -y --no-install-recommends \
    python3 ca-certificates libcurl4 libexpat1 libssl3 zlib1g \
    && rm -rf /var/lib/apt/lists/* && mkdir -p /usr/share/agent-q
COPY --from=git-tools /opt/aq-git-runtime /opt/aq-git-runtime
COPY packaging/native-runtime/pins.json /usr/share/agent-q/pins.json
COPY packaging/native-runtime/smoke.py /usr/local/lib/aq-native-runtime-smoke.py
RUN ln -s /opt/aq-git-runtime/bin/git /usr/bin/git \
    && ln -s /opt/aq-git-runtime/bin/git-lfs /usr/bin/git-lfs \
    && python3 /usr/local/lib/aq-native-runtime-smoke.py --record-git-runtime
RUN --network=none python3 /usr/local/lib/aq-native-runtime-smoke.py --check-git-lfs

FROM debian:bookworm-slim@sha256:99c0b25c46d0214d5a2091092e7908907dcaecd6a962cde0ac700acee222b6f3 AS harnesses
RUN apt-get update && apt-get install -y --no-install-recommends python3 ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY packaging/sandbox/pins.json /inputs/pins.json
COPY packaging/sandbox/catalog_pins.py /inputs/packaging/sandbox/catalog_pins.py
COPY crates/aq-harness-catalog/harness-catalog.json /inputs/crates/aq-harness-catalog/harness-catalog.json
COPY packaging/worker/install-harness.py /inputs/install-harness.py
RUN python3 /inputs/packaging/sandbox/catalog_pins.py /inputs/pins.json > /inputs/resolved-pins.json \
    && mv /inputs/resolved-pins.json /inputs/pins.json
RUN test "$(uname -m)" = x86_64 \
    && python3 /inputs/install-harness.py /inputs/pins.json opencode /opt/aq/bin/opencode \
    && python3 /inputs/install-harness.py /inputs/pins.json antigravity /opt/aq/harnesses/antigravity/agy \
    && python3 -c 'import json; print(json.load(open("/inputs/pins.json"))["inputs"]["antigravity"]["version"])' > /inputs/antigravity.version

FROM rust:1.96.1-bookworm@sha256:a339861ae23e9abb272cea45dfafde21760d2ce6577a70f8a926153677902663 AS build
WORKDIR /src
COPY . .
# .git is not in the context: CI stamps the revision (crates/aq-worker/build.rs).
# The target cache is shared by every tree on the host: the touch makes this
# context newer than any cached artifact of the path crates (AGENTS.md).
ARG AQ_SOURCE_REVISION=
# Compile-time epic flags, e.g. project_environments.
ARG CARGO_FEATURES=
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    find crates vendor protocol tools -type f -exec touch {} + \
    && AQ_SOURCE_REVISION="$AQ_SOURCE_REVISION" cargo build --locked --release -p aq-worker --bin aq-worker \
      ${CARGO_FEATURES:+--features $CARGO_FEATURES} \
    && cargo build --locked --release -p aq-session-host --bin aq-session-host \
    && install -Dm755 target/release/aq-worker /out/aq-worker \
    && install -Dm755 target/release/aq-session-host /out/aq-session-host

FROM git-lfs-check
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /config /state /run/aq-sandbox
# The session host ships with the worker it was built with: a worker roll takes both from this image.
COPY --from=build /out/aq-worker /out/aq-session-host /usr/local/bin/
COPY --from=harnesses /opt/aq/ /opt/aq/
COPY --from=harnesses /inputs/antigravity.version /tmp/antigravity.version
# Exercise the native dependency closure without npm or network access.
RUN --network=none HOME=/tmp OPENCODE_DISABLE_AUTOUPDATE=1 npm_config_offline=true \
    /opt/aq/bin/opencode --version \
    && test "$(HOME=/tmp AGY_CLI_DISABLE_AUTO_UPDATE=true /opt/aq/harnesses/antigravity/agy --version)" = "$(cat /tmp/antigravity.version)" \
    && rm /tmp/antigravity.version
# Runs as the WSL user (--user 1000:1000) so the sandbox socket owner check passes.
ENV XDG_CONFIG_HOME=/config HOME=/state LANG=C.UTF-8
VOLUME ["/config", "/state"]
WORKDIR /state
ENTRYPOINT ["/usr/local/bin/aq-worker"]
CMD ["--help"]
