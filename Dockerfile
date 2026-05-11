# ---- Build stage ----
FROM rust:1.78-slim AS builder

WORKDIR /app

# Cache dependencies first
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo "fn main() {}" > src/main.rs
RUN cargo build --release
RUN rm src/main.rs

# Build the real binary
COPY src ./src
COPY config.json .
RUN touch src/main.rs && cargo build --release

# ---- Runtime stage ----
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y ca-certificates && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY --from=builder /app/target/release/eventful .
COPY config.json .

# Non-root user for security
RUN useradd -m appuser && chown appuser:appuser /app/eventful
USER appuser

EXPOSE 3000

CMD ["./eventful"]
