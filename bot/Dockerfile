# =============================================================================
# Stage 1: Plan — generate cargo-chef recipe from Cargo.toml
# =============================================================================
FROM rust:1.100-slim AS chef
RUN cargo install cargo-chef --locked
WORKDIR /app

FROM chef AS planner
COPY Cargo.toml Cargo.lock* ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs
RUN cargo chef prepare --recipe-path recipe.json

# =============================================================================
# Stage 2: Cook — compile all dependencies (cached unless Cargo.toml deps change)
# =============================================================================
FROM chef AS builder

# Install build dependencies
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

# Cook dependencies from the recipe — this layer is cached as long as
# the dependency set (Cargo.toml) doesn't change
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json

# =============================================================================
# Stage 3: Build — compile the actual application (only recompiles your code)
# =============================================================================
COPY Cargo.toml Cargo.lock* ./
COPY src ./src

# Build the real binary; dependencies are already compiled in the cook layer
RUN cargo build --release --locked

# Verify the binary is real (not a dummy)
RUN test -f target/release/discord-llm-bot

# =============================================================================
# Stage 4: Runtime — minimal image with only the binary and runtime deps
# =============================================================================
FROM debian:trixie-slim

RUN apt-get update && \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    ffmpeg \
    praat \
    yt-dlp \
    ca-certificates \
    procps \
    && rm -rf /var/lib/apt/lists/*

# Prefer IPv4 for outbound hostname resolution. The home IPv6 path is dynamic
# and has already been seen to kill long-lived connections (the LLM/TTS clients
# force IPv4 for the same reason); the Discord voice websocket otherwise picks
# IPv6 and can die silently while the bot still looks connected.
RUN printf 'precedence ::ffff:0:0/96  100\n' > /etc/gai.conf

WORKDIR /app
RUN groupadd --gid 1000 app && \
    useradd --uid 1000 --gid app --create-home --shell /usr/sbin/nologin app && \
    mkdir -p /app/audios /app/config /tmp/discord-llm-bot && \
    chown -R app:app /app /tmp/discord-llm-bot
COPY --from=builder --chown=app:app /app/target/release/discord-llm-bot .

USER app
HEALTHCHECK --interval=30s --timeout=10s --start-period=20s --retries=5 \
    CMD pgrep -f discord-llm-bot || exit 1

CMD ["./discord-llm-bot"]