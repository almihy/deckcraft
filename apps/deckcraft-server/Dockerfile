# DeckCraft's live session server. Build from the repository root:
#   docker build -f apps/deckcraft-server/Dockerfile -t deckcraft-server .
# Run: docker run -p 8792:8792 -e DECKCRAFT_SESSION_SECRET=… -v deckcraft-data:/data deckcraft-server
FROM rust:1.95-bookworm AS build
WORKDIR /src
COPY . .
# The server needs no fonts (it never lays out text): no craft-fonts checkout.
RUN cargo build --release --locked -p deckcraft-server \
 && strip target/release/deckcraft-server

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
 && useradd --system --home /data deckcraft && mkdir -p /data && chown deckcraft /data
COPY --from=build /src/target/release/deckcraft-server /usr/local/bin/deckcraft-server
USER deckcraft
ENV DECKCRAFT_DATA_DIR=/data DECKCRAFT_LISTEN=0.0.0.0:8792
VOLUME /data
EXPOSE 8792
HEALTHCHECK --interval=30s --timeout=5s CMD ["/bin/bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/8792 && printf 'GET /health HTTP/1.1\r\nHost: x\r\n\r\n' >&3 && grep -q '\"ok\":true' <&3"]
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/deckcraft-server"]
