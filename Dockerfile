# syntax=docker/dockerfile:1
#
# VigilRec 单一镜像：前端 Next 静态导出 → rust-embed 内嵌进 vigilrecd。
# 运行时依赖只有 ffmpeg/ffprobe（见 config.example.yml 的 recorder.*）。
#
# 用法：
#   docker run -d --name vigilrec -p 8080:8080 \
#     -v $PWD/config.yml:/app/config.yml \
#     -v $PWD/data:/app/data -v $PWD/media:/app/media -v $PWD/logs:/app/logs \
#     poillysky/vigilrec:1.0.0

# ---------- 1. 前端构建：web/out ----------
FROM node:24-bookworm-slim AS web
WORKDIR /app/web
ENV NEXT_TELEMETRY_DISABLED=1 \
    NPM_CONFIG_REGISTRY=https://registry.npmmirror.com
COPY web/package.json web/package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY web/ ./
RUN npm run build

# ---------- 2. Rust 构建：release vigilrecd ----------
FROM rust:1.100-bookworm AS builder
WORKDIR /app
# btls-sys 的 build.rs 走 cmake + bindgen（clang/libclang）
RUN apt-get update && apt-get install -y --no-install-recommends \
      cmake build-essential pkg-config clang libclang-dev perl \
    && rm -rf /var/lib/apt/lists/*
COPY . .
COPY --from=web /app/web/out ./web/out
RUN cargo build --release --locked -p vigilrecd

# ---------- 3. 运行时 ----------
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates ffmpeg tzdata \
    && rm -rf /var/lib/apt/lists/*
ENV TZ=Asia/Shanghai
WORKDIR /app
COPY --from=builder /app/target/release/vigilrecd /usr/local/bin/vigilrecd
COPY config.example.yml /app/config.example.yml
EXPOSE 8080
VOLUME ["/app/data", "/app/media", "/app/logs"]
ENTRYPOINT ["vigilrecd"]
CMD ["-c", "/app/config.yml"]
