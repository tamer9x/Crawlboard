FROM rust:1-slim AS build
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY public ./public
RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home crawlboard \
    && mkdir -p /app/data/logs /app/secrets \
    && chown -R crawlboard:crawlboard /app
WORKDIR /app
COPY --from=build /app/target/release/crawlboard /usr/local/bin/crawlboard
ENV DATA_DIR=/app/data
ENV PORT=3010
ENV CRAWLBOARD_INTERNAL_BIND=0.0.0.0
USER crawlboard
EXPOSE 3010
ENTRYPOINT ["/usr/local/bin/crawlboard"]
