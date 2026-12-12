# 多阶段构建：Rust 编译 → 精简运行镜像
FROM rust:1.90-bookworm AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY templates ./templates
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates tzdata \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=build /build/target/release/iptv-server /usr/local/bin/iptv-server
ENV IPTV_ROOT=/data \
    IPTV_ADDR=0.0.0.0:8090 \
    TZ=Asia/Shanghai
EXPOSE 8090
VOLUME ["/data"]
ENTRYPOINT ["iptv-server"]
