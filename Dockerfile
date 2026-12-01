# syntax=docker/dockerfile:1

# Full-stack single image: builds the wasm frontend and the note-server binary, then serves the UI
# (from NOTE_STATIC_DIR) alongside the REST API and the MCP Streamable HTTP endpoint on one port.

# ---- Stage 1: build the Yew/Wasm frontend into a static bundle ----
FROM rust:1-bookworm AS frontend
ENV CARGO_HTTP_TIMEOUT=600 \
    CARGO_NET_RETRY=5
RUN mkdir -p /usr/local/cargo \
    && printf '[source.crates-io]\nreplace-with = "rsproxy"\n\n[source.rsproxy]\nregistry = "sparse+https://rsproxy.cn/index/"\n\n[net]\nretry = 5\n' > /usr/local/cargo/config.toml
ARG CARGO_BUILD_JOBS=4
RUN rustup target add wasm32-unknown-unknown \
    && cargo install --locked wasm-bindgen-cli --version 0.2.130 \
    && cargo install --locked trunk
WORKDIR /build
COPY . .
# note-frontend is excluded from the workspace (own Cargo.lock); build it from its own dir.
RUN cd crates/note-frontend && trunk build --release
# -> /build/crates/note-frontend/dist

# ---- Stage 2: build the note-server binary (release) ----
FROM rust:1-bookworm AS backend
ENV CARGO_HTTP_TIMEOUT=600 \
    CARGO_NET_RETRY=5
RUN mkdir -p /usr/local/cargo \
    && printf '[source.crates-io]\nreplace-with = "rsproxy"\n\n[source.rsproxy]\nregistry = "sparse+https://rsproxy.cn/index/"\n\n[net]\nretry = 5\n' > /usr/local/cargo/config.toml
WORKDIR /build
COPY . .
ARG CARGO_BUILD_JOBS=4
RUN cargo build --release -p note-server --bins
# -> /build/target/release/note-server

# ---- Stage 3: slim runtime ----
FROM debian:bookworm-slim AS runtime
# fonts-dejavu-core gives mermaid-rs-renderer a font for diagram text metrics (the slim base has
# none, which would break server-side mermaid rendering).
RUN sed -i \
        -e 's|http://deb.debian.org/debian-security|http://mirrors.tuna.tsinghua.edu.cn/debian-security|g' \
        -e 's|http://deb.debian.org/debian|http://mirrors.tuna.tsinghua.edu.cn/debian|g' \
        /etc/apt/sources.list.d/debian.sources \
    && apt-get -o Acquire::Retries=5 -o Acquire::http::Timeout=60 update \
    && apt-get install -y --no-install-recommends ca-certificates fonts-dejavu-core openssh-client \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=backend /build/target/release/note-server /usr/local/bin/note-server
COPY --from=frontend /build/crates/note-frontend/dist /app/static
# 0.0.0.0 makes the container reachable via `docker run -p`; the embedded Rust Turso Database and
# attachments live on a volume so notes survive restarts. Exact dense retrieval needs no index
# maintenance. Set NOTE_EMBEDDING_BASE_URL to enable semantic search through an external API.
ENV NOTE_BIND_ADDR=0.0.0.0:6222 \
    NOTE_STATIC_DIR=/app/static \
    NOTE_DB_PATH=/app/data/notes.db \
    NOTE_ATTACHMENTS_DIR=/app/data/attachments
RUN mkdir -p /app/data
EXPOSE 6222
VOLUME ["/app/data"]
CMD ["note-server"]
