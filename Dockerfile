# vContext server image: static Rustls stack, no OpenSSL, no build tools at runtime.

FROM rust:1-slim-trixie AS builder
# g++: the prebuilt ONNX Runtime needs -lstdc++ at link time. Trixie (not
# Bookworm) because the prebuilt libonnxruntime.a references glibc >= 2.38
# (__isoc23_*) and GCC >= 13 libstdc++ (_M_replace_cold).
RUN apt-get update \
 && apt-get install -y --no-install-recommends g++ \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
# Dependency layer: refreshes only when manifests change.
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release -p vctx-server \
 && cp target/release/vcontext /usr/local/bin/vcontext

FROM debian:trixie-slim
# libstdc++6: the binary statically embeds the ONNX Runtime and links libstdc++.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl libstdc++6 \
 && rm -rf /var/lib/apt/lists/*
RUN useradd -m -u 10001 vctx
WORKDIR /app
COPY --from=builder /usr/local/bin/vcontext /usr/local/bin/vcontext
# VCTX_DATA holds the git interchange repos; HF_HOME is the exact cache path
# fastembed uses (its default is CWD/.fastembed_cache, unwritable under /app).
ENV VCTX_ADDR=0.0.0.0:8080 \
    VCTX_DATA=/data \
    HOME=/data \
    HF_HOME=/data/models
RUN mkdir -p /data && chown vctx /data
VOLUME /data
EXPOSE 8080
USER vctx
HEALTHCHECK --interval=15s --timeout=3s --start-period=120s \
  CMD curl -fsS http://127.0.0.1:8080/healthz || exit 1
ENTRYPOINT ["vcontext"]
