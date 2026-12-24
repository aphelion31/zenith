# Purpose: Zenith image: one static Rust binary on Alpine.
# Caller: scripts/deploy-vps.sh (built on the VPS), CI.
# Dependencies: Cargo.toml, Cargo.lock, src/, templates/, static/, migrations/ (embedded).
# Main functions: Compile `zenith` with capped Cargo jobs, run it as a non-root user.
# Side effects: None.
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY templates ./templates
COPY static ./static
COPY migrations ./migrations
ARG CARGO_BUILD_JOBS
RUN --mount=type=cache,id=zenith-cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=zenith-target,target=/app/target,sharing=locked \
    if [ -n "$CARGO_BUILD_JOBS" ]; then export CARGO_BUILD_JOBS; else unset CARGO_BUILD_JOBS; fi \
 && cargo build --locked --release \
 && install -D target/release/zenith /out/zenith

FROM alpine:3
RUN apk add --no-cache ca-certificates tzdata
COPY --from=build /out/zenith /usr/local/bin/zenith
# A volume mounted here takes this owner, so the server can store pictures in it.
RUN install -d -o 1000 -g 1000 /var/lib/zenith/images
ENV ZENITH_EXTERNAL_IMAGE_STORAGE_LOCAL_PATH=/var/lib/zenith/images
ENV ZENITH_BIND=0.0.0.0:3000
USER 1000:1000
EXPOSE 3000
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD wget -qO- http://127.0.0.1:3000/health >/dev/null || exit 1
ENTRYPOINT ["/usr/local/bin/zenith"]
