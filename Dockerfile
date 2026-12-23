# Multi-stage Dockerfile for Omnia Music Discord bot (Rust)
FROM rust:1-bookworm AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config \
    cmake \
    libopus-dev \
  && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY Cargo.toml Cargo.lock /app/
RUN mkdir -p src && echo "fn main(){}" > src/main.rs && echo "" > src/lib.rs \
  && cargo build --release --locked \
  && rm -rf src

COPY src /app/src
RUN touch src/lib.rs src/main.rs && cargo build --release --locked

FROM mwader/static-ffmpeg:7.1 AS ffmpeg

FROM debian:bookworm-slim

COPY --from=ffmpeg /ffmpeg /usr/local/bin/ffmpeg

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    libopus0 \
    python3 \
    unzip \
  && curl -L https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp -o /usr/local/bin/yt-dlp \
  && chmod a+rx /usr/local/bin/yt-dlp \
  && curl -fsSL https://deno.land/install.sh | sh \
  && ln -sf /root/.deno/bin/deno /usr/local/bin/deno \
  && mkdir -p /root/yt-dlp-plugins \
  && curl -L https://github.com/jim60105/bgutil-ytdlp-pot-provider-rs/releases/latest/download/bgutil-ytdlp-pot-provider-rs.zip -o /tmp/bgutil-pot.zip \
  && unzip /tmp/bgutil-pot.zip -d /root/yt-dlp-plugins \
  && rm -f /tmp/bgutil-pot.zip \
  && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY --from=builder /app/target/release/omnia-music /usr/local/bin/omnia-music
COPY .env.example /app/.env.example

RUN mkdir -p /app/config /app/storage && mkdir -p /root/.yt-dlp && cp -r /root/yt-dlp-plugins /root/.yt-dlp/plugins

ENV FFMPEG_PATH=/usr/local/bin/ffmpeg
ENV YTDLP_PATH=/usr/local/bin/yt-dlp
ENV HOME=/root
ENV PYTHONPATH=/root/yt-dlp-plugins

HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
  CMD python3 -c "import time,sys; age=time.time()-int(open('/tmp/omnia-health').read())/1000; sys.exit(0 if 0<=age<=90 else 1)"

CMD ["omnia-music"]
