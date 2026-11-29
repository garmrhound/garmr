# syntax=docker/dockerfile:1
#
# Garmr container image.
#
#   docker build -t garmr .
#   docker run --rm -p 127.0.0.1:8080:8080 -e ANTHROPIC_API_KEY garmr
#
# With no config file and no DATABASE_URL, that is ephemeral mode: keys,
# budgets and spend in memory, a dev key printed once to stderr. For durable
# mode, mount a config and pass DATABASE_URL:
#
#   docker run --rm -p 127.0.0.1:8080:8080 \
#     -v "$PWD/config/gateway.toml:/etc/garmr/gateway.toml:ro" \
#     -e GARMR_CONFIG=/etc/garmr/gateway.toml \
#     -e ANTHROPIC_API_KEY -e DATABASE_URL garmr
#
# GARMR_LISTEN_ADDR binds 0.0.0.0:8080 inside the container, replacing any
# server.listen_addr; a platform's PORT then changes only the port. Keep the
# gateway behind TLS: it speaks plain HTTP.
#
# Base images are pinned by multi-arch digest so builds are reproducible;
# bump them deliberately (tag kept alongside for readability). Local builds
# use the stable channel (rust-toolchain.toml, kept out of the image build by
# .dockerignore); keep this tag at the stable version you develop and test on.

# --- build -------------------------------------------------------------------
FROM rust:1.99.1-slim-trixie@sha256:f6c4a35d21dbb3c89d7a8d056c193e94fc09037f2b58dd858b09c39a47dd02d7 AS build
WORKDIR /src

COPY Cargo.toml Cargo.lock build.rs ./
COPY src ./src
# Embedded into the binary by `sqlx::migrate!`.
COPY migrations ./migrations
# The built-in price catalog, embedded with `include_str!`.
COPY catalog ./catalog
# The commit `garmr version` prints: .dockerignore keeps .git out, so
# build.rs can't ask git. release.yml passes the tagged commit; locally,
#   docker build --build-arg GARMR_GIT_COMMIT="$(git rev-parse HEAD)" -t garmr .
# Unset, the image says `commit unknown`. build.rs checks it is hex.
ARG GARMR_GIT_COMMIT

# Cache mounts keep the registry and build artefacts between builds;
# the binary is copied out because cache mounts are not part of the layer.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin garmr \
    && cp target/release/garmr /garmr

# --- runtime -----------------------------------------------------------------
# distroless/cc: glibc, libgcc, CA certificates and a `nonroot` user only.
# No shell or package manager, so there is little to patch.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:cb87acc574abe719b6e5c547384defa2f7b1f24af9605d3f618cf852495d8be2

COPY --from=build /garmr /usr/local/bin/garmr

ENV GARMR_LISTEN_ADDR=0.0.0.0:8080
EXPOSE 8080
USER nonroot:nonroot

# SIGTERM (the default stop signal) drains open requests for up to 7 s, then
# writes their settlements for up to 2 s, plus up to 3 s for a write already
# under way. Run with --stop-timeout 15 (or more): Docker Desktop has been
# seen to SIGKILL after ~3 s otherwise, losing records of cut streams.
ENTRYPOINT ["/usr/local/bin/garmr"]
