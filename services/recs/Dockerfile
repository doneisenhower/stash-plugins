# Static musl build of the recs service. Context: services/recs.
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY migrations ./migrations
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p recs && cp target/release/recs /recs

FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=build /recs /recs
ENV LOG_FORMAT=json
EXPOSE 8000
ENTRYPOINT ["/recs"]
CMD ["serve"]
