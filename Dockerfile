# syntax=docker/dockerfile:1
FROM rust:1-alpine3.23 AS build
RUN apk add --no-cache build-base
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
COPY token-data/ token-data/
COPY seeds/ seeds/
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    cargo build --release --locked --bin sift && cp target/release/sift /sift

FROM alpine:3.23
RUN addgroup -g 10001 -S sift && adduser -S -D -H -u 10001 -G sift sift \
    && mkdir /data && chown 10001:10001 /data
COPY --from=build --chmod=0755 /sift /usr/local/bin/sift
COPY --chmod=0755 docker/entrypoint.sh /usr/local/bin/sift-container
COPY licenses/ /usr/share/licenses/sift/
USER 10001:10001
WORKDIR /data
VOLUME ["/data"]
EXPOSE 8787
HEALTHCHECK --interval=15s --timeout=4s --start-period=5s --retries=4 \
    CMD wget -q -T 3 -O /dev/null http://127.0.0.1:8787/health || exit 1
ENTRYPOINT ["/usr/local/bin/sift-container"]
