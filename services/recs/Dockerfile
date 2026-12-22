# Static musl build of the recs service. Context: services/recs.
#
# Dependencies build in their own layer, from the manifests alone, so CI's layer cache
# (type=gha) skips them until Cargo.lock changes; only recs itself compiles per commit.
# (Cache mounts would be lost between CI runners, and keep the output out of the layers.)
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY crates/recs/Cargo.toml crates/recs/
COPY crates/recs-shim/Cargo.toml crates/recs-shim/
RUN mkdir -p crates/recs/src crates/recs-shim/src \
 && echo 'fn main() {}' > crates/recs/src/main.rs \
 && echo 'fn main() {}' > crates/recs-shim/src/main.rs \
 && cargo build --release --locked -p recs \
 && rm -rf crates/recs/src target/release/recs target/release/deps/recs-*

COPY crates ./crates
COPY migrations ./migrations
# The stand-in main.rs was written after checkout, so make sure cargo sees the real one as newer.
RUN touch crates/recs/src/main.rs \
 && cargo build --release --locked -p recs \
 && cp target/release/recs /recs

# Nothing but the binary and the CA bundle (for HTTPS to Stash): no shell, no libc,
# no time zone data (recs works in UTC). Same non-root user ID as distroless's nonroot.
FROM scratch
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /recs /recs
USER 65532:65532
ENV LOG_FORMAT=json
EXPOSE 8000
ENTRYPOINT ["/recs"]
CMD ["serve"]
