# Purpose: Zenith image: one static Rust binary on Alpine.
# Caller: scripts/deploy-vps.sh (built on the VPS), CI.
# Dependencies: Cargo.toml, Cargo.lock, src/, templates/, static/, migrations/ (embedded), web/.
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

# The frontend, from the pinned upstream source. See web/README.md.
FROM node:26.13.0-trixie-slim AS web
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl git librsvg2-bin unzip
COPY web /web
COPY static/zenith-mark.svg /static/
RUN /web/build.sh /work

# Fonts for the scripts the program does not carry, only the regular weight of each.
FROM alpine:3 AS fonts
RUN apk add --no-cache font-droid-nonlatin font-noto-bengali font-noto-devanagari font-noto-gujarati \
    font-noto-gurmukhi font-noto-kannada font-noto-khmer font-noto-lao font-noto-malayalam font-noto-myanmar \
    font-noto-oriya font-noto-sinhala font-noto-tamil font-noto-telugu font-noto-thai \
 && mkdir /fonts \
 && for script in Bengali Devanagari Gujarati Gurmukhi Kannada Khmer Lao Malayalam Myanmar Oriya Sinhala Tamil Telugu Thai; do \
      cp "/usr/share/fonts/noto/NotoSans$script-Regular.ttf" /fonts/ || exit 1; done \
 && cp /usr/share/fonts/droid-nonlatin/DroidSansFallbackFull.ttf /fonts/
# Emoji in one colour (SIL Open Font License), which Alpine does not package.
ADD --chmod=644 --checksum=sha256:de6c18832938afc99caf132b39d6a30a19bac7f2e812e28db2535b4608d27551 \
    https://raw.githubusercontent.com/google/fonts/ba5b6e57f9ba58c967fbe54dafb5eaa12fcc77c9/ofl/notoemoji/NotoEmoji%5Bwght%5D.ttf \
    /fonts/NotoEmoji.ttf

FROM alpine:3
RUN apk add --no-cache ca-certificates tzdata
COPY --from=build /out/zenith /usr/local/bin/zenith
COPY --from=fonts /fonts /usr/share/zenith/fonts
ENV ZENITH_FONTS=/usr/share/zenith/fonts
ENV ZENITH_UI=grafana
COPY --from=web /work/frontend /usr/share/zenith/frontend
ENV ZENITH_FRONTEND=/usr/share/zenith/frontend
# A volume mounted here takes this owner, so the server can store pictures in it.
RUN install -d -o 1000 -g 1000 /var/lib/zenith/images
ENV ZENITH_EXTERNAL_IMAGE_STORAGE_LOCAL_PATH=/var/lib/zenith/images
ENV ZENITH_BIND=0.0.0.0:3000
ARG COMMIT=
ENV ZENITH_COMMIT=$COMMIT
USER 1000:1000
EXPOSE 3000
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD wget -qO- http://127.0.0.1:3000/health >/dev/null 2>&1 || wget --no-check-certificate -qO- https://127.0.0.1:3000/health >/dev/null || exit 1
ENTRYPOINT ["/usr/local/bin/zenith"]
