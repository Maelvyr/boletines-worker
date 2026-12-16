FROM rust:bookworm AS builder
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update \
  && apt-get install -y --no-install-recommends \
     ca-certificates \
     coreutils \
     libreoffice-writer \
     libreoffice-core \
     fonts-liberation \
     fonts-crosextra-carlito \
     fonts-crosextra-caladea \
     fonts-dejavu-core \
     fonts-freefont-ttf \
     poppler-utils \
  && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/boletines-worker /usr/local/bin/boletines-worker
ENV PORT=10000
EXPOSE 10000
CMD ["boletines-worker"]
