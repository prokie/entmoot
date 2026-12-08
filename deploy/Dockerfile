# syntax=docker/dockerfile:1
#
# `entmoot-server` as a static (musl) binary in a small Alpine image. Build from the repo root:
#
#   docker build -f deploy/Dockerfile -t entmoot-server .
#
# The `binary` target exports only the static binary, which runs on any x86_64 Linux:
#
#   docker build -f deploy/Dockerfile --target binary --output dist .

FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev protoc protobuf-dev cmake make perl clang-dev
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p entmoot-server \
    && cp target/release/entmoot-server /entmoot-server

FROM scratch AS binary
COPY --from=build /entmoot-server /

FROM alpine:3
RUN adduser -D -H -u 10001 entmoot \
    && mkdir -p /etc/entmoot /var/lib/entmoot \
    && chown entmoot:entmoot /etc/entmoot /var/lib/entmoot
COPY --from=build /entmoot-server /usr/local/bin/entmoot-server
USER entmoot
WORKDIR /var/lib/entmoot
VOLUME /var/lib/entmoot
EXPOSE 4433/udp
ENTRYPOINT ["entmoot-server", "--config", "/etc/entmoot/entmoot.toml"]
CMD ["serve"]
