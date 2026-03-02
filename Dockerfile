# syntax=docker/dockerfile:1.7

# ---- Build stage ----
# Use a recent stable that supports edition 2024 (e.g. 1.93.x at the time of writing)
FROM rust:1.93-slim AS build
WORKDIR /app

# Optional: install native deps some crates might need
RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config ca-certificates && \
    rm -rf /var/lib/apt/lists/*

# Cache dependency compilation
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src && echo "fn main(){}" > src/main.rs && \
    cargo build --release --locked && \
    rm -rf src

# Build the real binary
COPY . .
RUN cargo build --release --locked

# ---- Runtime stage ----
FROM debian:bookworm-slim AS runtime
WORKDIR /app

# Copy the built binary (adjust name if your bin differs)
COPY --from=build /app/target/release/modbus-tcp2rtu /usr/local/bin/modbus-tcp2rtu

# CA certs are useful in many environments
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && \
    rm -rf /var/lib/apt/lists/*

EXPOSE 5020/tcp
ENTRYPOINT ["/usr/local/bin/modbus-tcp2rtu"]
CMD ["--tcp-bind","0.0.0.0:5020","--serial-port","/dev/ttyUSB0","--baud-rate","9600"]

