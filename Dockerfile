FROM rust:1.100-slim-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential libopus-dev ca-certificates \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
RUN mkdir -p /opt/opus/lib && cp /usr/lib/*-linux-gnu/libopus.a /opt/opus/lib/
ENV OPUS_STATIC=1 OPUS_NO_PKG=1 OPUS_LIB_DIR=/opt/opus
RUN cargo build --locked --release -j 3 \
    && mkdir -p /out/data \
    && strip -o /out/bot target/release/discord-ittop-music \
    && ! ldd /out/bot | grep -q 'libopus.so'

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=builder --chown=65532:65532 /out/ /app/
WORKDIR /app
USER 65532:65532
ENTRYPOINT ["/app/bot"]
