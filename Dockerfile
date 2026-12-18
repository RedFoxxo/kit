# kit in a container: a static Rust build on Alpine. Directories such as Glama
# build this image, start it and read tools/list; kit reaches Figma only on the
# first tool call, so the placeholder FIGMA_TOKEN below is enough for that. To
# use it, set your own:
#
#   docker run -i --rm -e FIGMA_TOKEN kit
#
# Browser sign-in (FIGMA_CLIENT_ID, FIGMA_CLIENT_SECRET) and the kit bridge
# plugin need a loopback port on the host, so they are for a local install.
FROM rust:1-alpine AS build
# aws-lc builds C and assembly: a C compiler (build-base) and musl-dev.
RUN apk add --no-cache musl-dev build-base
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
# The kit bridge plugin is embedded in the binary.
COPY plugin ./plugin
RUN cargo build --release --locked

FROM alpine:3
# rustls checks Figma's certificate against the system's CA store.
RUN apk add --no-cache ca-certificates
COPY --from=build /src/target/release/kit /usr/local/bin/kit
# nobody has no writable home: snapshots go to /tmp, and the bridge (useless in a
# container) stays off when its key cannot be written.
ENV FIGMA_TOKEN=placeholder KIT_CACHE_DIR=/tmp/kit-cache
USER nobody
ENTRYPOINT ["kit"]
