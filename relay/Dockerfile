# From the root of the repository: docker build -f relay/Dockerfile -t daepilot-relay .
FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY protocol protocol
COPY client client
COPY daemon daemon
COPY relay relay
RUN cargo build --release --locked -p daepilot-relay

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /src/target/release/daepilot-relay /daepilot-relay
ENV DAEPILOT_RELAY_LISTEN=0.0.0.0:8787
EXPOSE 8787
ENTRYPOINT ["/daepilot-relay"]
