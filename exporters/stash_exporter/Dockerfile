# Static musl build of stash-exporter (amd64). Context: exporters/stash_exporter.
#
# Dependencies build in their own layer, from the manifests alone, so CI's layer cache
# (type=gha) skips them until Cargo.lock changes; only the exporter compiles per commit.
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src

COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs \
 && cargo build --release --locked \
 && rm -rf src target/release/stash-exporter target/release/deps/stash_exporter-*

COPY src ./src
# The stand-in main.rs was written after checkout, so make sure cargo sees the real one as newer.
RUN touch src/main.rs \
 && cargo build --release --locked \
 && cp target/release/stash-exporter /stash-exporter

# Nothing but the binary and the CA bundle (for HTTPS to Stash): no shell, no libc.
# Same user ID as the earlier Python image, so mounted key files stay readable.
FROM scratch
LABEL org.opencontainers.image.title="stash-exporter" \
      org.opencontainers.image.description="Prometheus exporter for Stash: library stats and health, tag counts, jobs, task durations, log levels and API latency"
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /stash-exporter /stash-exporter
USER 10001:10001
ENV LISTEN_ADDRESS=:9877
EXPOSE 9877

# Checks the exporter's own HTTP server, on whatever port LISTEN_ADDRESS sets.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s \
    CMD ["/stash-exporter", "--healthcheck"]

ENTRYPOINT ["/stash-exporter"]
