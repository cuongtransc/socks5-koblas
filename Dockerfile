# Build on the target platform: `cargo install` has no --target, so a $BUILDPLATFORM
# builder would copy a host-arch binary into a foreign-arch image.
FROM rust:1.95-alpine3.23@sha256:606fd313a0f49743ee2a7bd49a0914bab7deedb12791f3a846a34a4711db7ed2 AS builder
RUN apk add --no-cache musl-dev
WORKDIR /usr/src/koblas
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo install --locked --path .

RUN addgroup -g 1000 -S koblas && \
    adduser -u 1000 -G koblas -S koblas

FROM scratch
COPY --from=builder /usr/local/cargo/bin/koblas /koblas
COPY --from=builder /etc/passwd /etc/passwd

USER koblas

ENV KOBLAS_ADDRESS=0.0.0.0 \
    KOBLAS_PORT=1080 \
    KOBLAS_CONFIG_PATH=/etc/koblas/config.toml

EXPOSE 1080

ENTRYPOINT ["/koblas"]
