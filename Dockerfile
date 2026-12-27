# syntax=docker/dockerfile:1
FROM rust:1-slim-trixie AS build
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends cmake make g++ pkg-config && rm -rf /var/lib/apt/lists/*
# Dependencies alone first: this layer is reused until Cargo.lock changes.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src/bin && echo 'fn main() {}' | tee src/main.rs > src/bin/simulate.rs && touch src/lib.rs \
    && cargo build --release --locked && rm -rf src
COPY migrations migrations
COPY web web
COPY src src
RUN touch src/lib.rs src/main.rs src/bin/simulate.rs && cargo build --release --locked

# No shell, no package manager, not root.
FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=build /app/target/release/tomato-live /app/target/release/simulate /usr/local/bin/
EXPOSE 8080
CMD ["tomato-live"]
