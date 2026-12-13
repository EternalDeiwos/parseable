# syntax=docker/dockerfile:1
#
# Images of the integration test of the Prometheus scope. The build stage
# is the build of `Dockerfile.debug`, with cache mounts so that a second
# build compiles only the changed crates.

FROM docker.io/rust:1.96.0-bookworm AS build
WORKDIR /parseable
COPY Cargo.toml Cargo.lock build.rs ./
COPY src ./src
COPY resources ./resources
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/parseable/target \
    cargo build && cp target/debug/parseable /usr/local/bin/parseable

FROM docker.io/debian:bookworm-20261123-slim AS parseable
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/parseable /usr/bin/parseable
CMD ["/usr/bin/parseable"]

FROM docker.io/debian:bookworm-20261123-slim AS checks
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl jq python3 \
    && rm -rf /var/lib/apt/lists/*
COPY tests/prom/compare /usr/local/compare
COPY tests/prom/checks.sh /usr/local/bin/checks.sh
CMD ["bash", "/usr/local/bin/checks.sh"]
