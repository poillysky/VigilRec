# syntax=docker/dockerfile:1
#
# VigilRec 单一镜像：前端 Next 静态导出到 web/out → rust-embed 内嵌进 vigilrecd。
# 运行时依赖只有 ffmpeg/ffprobe（镜像已带 Debian 仓库版，也可挂载 tools/ 覆盖）。
#
# 用法（控制面默认监听 18080，与 config.example.yml / docs/05 一致）：
#   docker run -d --name vigilrec --restart unless-stopped --stop-timeout 60 \
#     -p 18080:18080 \
#     -v $PWD/config.yml:/app/config.yml:ro \
#     -v $PWD/data:/app/data -v $PWD/media:/app/media -v $PWD/logs:/app/logs \
#     -v $PWD/tools:/app/tools -v $PWD/modules:/app/modules:ro \
#     poillysky/vigilrec:1.0.0
#
# 注意：
#   - `data/` 必须放本地卷（redb 单实例锁 + fsync），不要放 SMB/NFS 共享盘；
#   - `media/` 可以是 NAS 共享目录（staging/archive 都在其下）；
#   - 停止给足 60s：SIGTERM 后要做录制收尾与遗留会话归档；
#   - 若改了 rpc.bind 端口，下面 HEALTHCHECK 的地址要一起改（或用 compose 覆盖 healthcheck）。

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
      ca-certificates curl ffmpeg tzdata \
    && rm -rf /var/lib/apt/lists/*
ENV TZ=Asia/Shanghai \
    PATH="/app/tools:${PATH}"
WORKDIR /app
COPY --from=builder /app/target/release/vigilrecd /usr/local/bin/vigilrecd
COPY config.example.yml /app/config.yml
COPY config.example.yml /app/config.example.yml
RUN mkdir -p /app/data /app/media /app/logs /app/tools /app/modules
EXPOSE 18080
VOLUME ["/app/data", "/app/media", "/app/logs", "/app/tools"]
# 健康检查端口跟随挂载配置的 rpc.bind（如 `:8080` / `127.0.0.1:8080`），
# 避免自定义端口时容器永远 unhealthy；解析不到时回落默认 18080。
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
  CMD-SHELL port=$(awk '/^rpc:/{r=1;next} r&&/^[^[:space:]]/{r=0} r&&/^[[:space:]]+bind:/{print $2;exit}' /app/config.yml | tr -d "\"'"); port=${port##*:}; [ -n "$port" ] || port=18080; curl -fsS "http://127.0.0.1:${port}/healthz" || exit 1
STOPSIGNAL SIGTERM
ENTRYPOINT ["vigilrecd"]
CMD ["-c", "/app/config.yml"]
