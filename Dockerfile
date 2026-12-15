# The upstream Docker CLI image includes the official Compose plugin.
# Alpine/musl compatibility must be established by the CI smoke test.
FROM rust:1.100.1-alpine AS build
RUN apk add --no-cache build-base pkgconf cmake
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY migrations ./migrations
RUN cargo build --release --locked --bin theobot

FROM docker:28-cli
RUN apk add --no-cache ca-certificates tzdata
COPY --from=build /build/target/release/theobot /usr/local/bin/theobot
ENV TZ=Europe/Rome RUST_LOG=theobot=info,warn THEOBOT_MODE=observe
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 CMD wget -q -O /dev/null http://127.0.0.1:8080/healthz || exit 1
ENTRYPOINT ["/usr/local/bin/theobot"]
CMD []
