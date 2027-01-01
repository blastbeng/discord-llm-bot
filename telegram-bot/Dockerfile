FROM rust:1.100-slim AS chef
RUN cargo install cargo-chef --locked
WORKDIR /app

FROM chef AS planner
COPY Cargo.toml Cargo.lock* ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder

RUN apt-get update && \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    pkg-config \
    libssl-dev \
    cmake \
    make \
    git \
    binutils \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json

COPY Cargo.toml Cargo.lock* ./
COPY src ./src

RUN cargo build --release --locked
RUN test -f target/release/telegram-bot

# teloxide 0.17 requires rustc 1.96, whose binary needs a newer glibc than
# bookworm provides — so use trixie-slim (glibc 2.39) for the runtime.
FROM debian:trixie-slim

RUN apt-get update && \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    ffmpeg \
    praat \
    ca-certificates \
    procps \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
RUN groupadd --gid 1000 app && \
    useradd --uid 1000 --gid app --create-home --shell /usr/sbin/nologin app && \
    mkdir -p /app/audios /app/config /tmp/discord-llm-bot && \
    chown -R app:app /app /tmp/discord-llm-bot
COPY --from=builder --chown=app:app /app/target/release/telegram-bot .

USER app
HEALTHCHECK --interval=30s --timeout=10s --start-period=20s --retries=5 \
    CMD pgrep -f telegram-bot || exit 1

CMD ["./telegram-bot"]
