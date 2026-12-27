FROM rust:1.85-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends \
    libsoapysdr-dev \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --workspace

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    ffmpeg \
    libsoapysdr0.8 \
    soapysdr-tools \
    soapysdr-module-rtlsdr \
    soapysdr-module-uhd \
    mesa-vulkan-drivers \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd -f video && groupadd -f render && groupadd -f plugdev \
    && useradd --system --create-home --groups video,render,plugdev openairwave

WORKDIR /app
COPY --from=builder /src/target/release/openairwave /usr/local/bin/openairwave
COPY web ./web
COPY config/openairwave.example.toml ./config/openairwave.toml
RUN sed -i 's/bind_addr = "127.0.0.1:8073"/bind_addr = "0.0.0.0:8073"/; s/require_login_for_audio = false/require_login_for_audio = true/' /app/config/openairwave.toml \
    && mkdir -p /app/data/recordings \
    && chown -R openairwave:openairwave /app

USER openairwave
EXPOSE 8073
VOLUME ["/app/data"]
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8073/api/health || exit 1
ENTRYPOINT ["openairwave"]
CMD ["/app/config/openairwave.toml"]
