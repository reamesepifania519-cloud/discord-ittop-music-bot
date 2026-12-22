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

FROM python:3.11-slim-bookworm
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends libstdc++6 tini curl \
    && rm -rf /var/lib/apt/lists/* \
    && pip install --no-cache-dir vosk==0.3.45 websockets==12.0
ENV HOME=/tmp OPENBLAS_NUM_THREADS=1 VOSK_MODEL_PATH=vosk-model-small-ru-0.22
RUN curl -fsSL --retry 4 --connect-timeout 15 --max-time 180 \
        "https://alphacephei.com/vosk/models/${VOSK_MODEL_PATH}.zip" -o model.zip \
    && python -m zipfile -e model.zip . \
    && rm model.zip
ADD --chmod=644 https://raw.githubusercontent.com/alphacep/vosk-server/47998a26f232252f7baaed53dd8ce89d38bbfbce/websocket/asr_server.py /app/asr_server.py
USER 65532:65532
RUN python -B -c "import os, vosk, resource; r = vosk.KaldiRecognizer(vosk.Model(os.environ['VOSK_MODEL_PATH']), 16000); r.AcceptWaveform(bytes(32000)); print('Vosk peak KiB', resource.getrusage(resource.RUSAGE_SELF).ru_maxrss)"
COPY --from=builder --chown=65532:65532 /out/ /app/
COPY start.sh ./
ENTRYPOINT ["/usr/bin/tini", "-g", "--", "/bin/bash", "start.sh"]
