# syntax=docker/dockerfile:1
# ursa-gateway: build with the workspace, run on distroless as a non-root user.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY .cargo .cargo
COPY crates crates
# The default relay token is baked in at build time (crates/ursa-proto/src/relays.rs), as for the
# node: a BuildKit secret, so it is in no layer or build arg; RELAY_TOKEN_ID (a short hash of it)
# only makes a new token rebuild instead of reusing a cached binary. Without the secret: no token.
ARG RELAY_TOKEN_ID=none
RUN --mount=type=secret,id=relay_token,env=URSA_DEFAULT_RELAY_TOKEN \
    echo "relay token: ${RELAY_TOKEN_ID}" && cargo build --release --locked -p ursa-gateway \
 && cp target/release/ursa-gateway /

# The web reader (crates/ursa-web and web/): wasm and a static page, the same on every platform,
# so it is built once on the build machine's own architecture.
FROM --platform=$BUILDPLATFORM rust:1-bookworm AS web
WORKDIR /src
RUN rustup target add wasm32-unknown-unknown
COPY Cargo.lock ./
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    cargo install wasm-bindgen-cli --locked --version "$(awk '/^name = "wasm-bindgen"$/ { getline; gsub(/version = |"/, ""); print; exit }' Cargo.lock)"
COPY Cargo.toml ./
COPY .cargo .cargo
COPY crates crates
COPY web web
RUN --mount=type=cache,target=/usr/local/cargo/registry web/build.sh /web

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /ursa-gateway /usr/local/bin/ursa-gateway
COPY --from=web /web /usr/share/ursa/web
COPY LICENSE /usr/share/doc/ursa/LICENSE
USER nonroot:nonroot
# 8080: HTTP (TLS in front of it). The iroh UDP port, if fixed, is set with URSA_PORT.
EXPOSE 8080
ENV URSA_DATA_DIR=/data
# Served at /: opens share links in the browser.
ENV URSA_WEB_DIR=/usr/share/ursa/web
ENTRYPOINT ["/usr/local/bin/ursa-gateway"]
