FROM ubuntu:24.04

ARG DIST_DIR=dist/rushdrop-linux-x86_64

ENV DEBIAN_FRONTEND=noninteractive \
    TZ=Asia/Shanghai \
    RUSHDROP_NAS_MODE=1 \
    RUSHDROP_LAN_DROP_ENABLED=1 \
    RUSHDROP_LAN_DROP_BIND=0.0.0.0 \
    RUSHDROP_LAN_DROP_PORT=18765 \
    RUSHDROP_ARIA2_RPC_ENABLED=0 \
    RUSHDROP_ARIA2_RPC_PORT=6800 \
    RUSHDROP_DATA_DIR=/data \
    RUSHDROP_LOG_DIR=/logs \
    RUSHDROP_DOWNLOAD_DIR=/downloads

RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates \
      tzdata \
      libssl3t64 \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /opt/rushdrop /downloads /data /logs

COPY ${DIST_DIR}/rushdrop /opt/rushdrop/rushdrop
COPY ${DIST_DIR}/rushdrop-cli /opt/rushdrop/rushdrop-cli
COPY ${DIST_DIR}/COMPONENT_LOCK.json /opt/rushdrop/COMPONENT_LOCK.json
COPY ${DIST_DIR}/components /opt/rushdrop/components
COPY ${DIST_DIR}/LICENSE /opt/rushdrop/LICENSE
COPY ${DIST_DIR}/THIRD_PARTY_NOTICES /opt/rushdrop/THIRD_PARTY_NOTICES

RUN chmod +x /opt/rushdrop/rushdrop /opt/rushdrop/rushdrop-cli \
    && chmod +x /opt/rushdrop/components/ffmpeg/ffmpeg \
                /opt/rushdrop/components/ffmpeg/ffprobe \
    && (test ! -f /opt/rushdrop/components/yt-dlp/yt-dlp || chmod +x /opt/rushdrop/components/yt-dlp/yt-dlp) \
    && (test ! -f /opt/rushdrop/components/yt-dlp/yt-dlp_linux || chmod +x /opt/rushdrop/components/yt-dlp/yt-dlp_linux) \
    && (test ! -f /opt/rushdrop/components/quickjs/qjs || chmod +x /opt/rushdrop/components/quickjs/qjs) \
    && (test ! -f /opt/rushdrop/components/deno/deno || chmod +x /opt/rushdrop/components/deno/deno) \
    && (! ldd /opt/rushdrop/rushdrop | grep -q "not found" || (ldd /opt/rushdrop/rushdrop && exit 1)) \
    && (! ldd /opt/rushdrop/rushdrop-cli | grep -q "not found" || (ldd /opt/rushdrop/rushdrop-cli && exit 1)) \
    && (! ldd /opt/rushdrop/components/ffmpeg/ffmpeg | grep -q "not found" || (ldd /opt/rushdrop/components/ffmpeg/ffmpeg && exit 1)) \
    && (! ldd /opt/rushdrop/components/ffmpeg/ffprobe | grep -q "not found" || (ldd /opt/rushdrop/components/ffmpeg/ffprobe && exit 1))

ENV PATH="/opt/rushdrop:${PATH}"

WORKDIR /opt/rushdrop
VOLUME ["/downloads", "/data", "/logs"]
EXPOSE 18765 6800

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/opt/rushdrop/rushdrop-cli", "--no-autostart", "--json", "daemon", "status"]

ENTRYPOINT ["/opt/rushdrop/rushdrop", "--headless", "--nas"]
