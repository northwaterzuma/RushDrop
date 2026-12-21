#!/usr/bin/env bash
set -euo pipefail

# Build a minimal lossless-remux-only FFmpeg + ffprobe (zero encoders, minimal aac probe decoder for ADTS/HLS, no filters).
# Usage: scripts/build_remux_ffmpeg.sh <windows|linux|macos> <output_dir> [ffmpeg_tag]

PLATFORM="${1:?missing platform (windows|linux|macos)}"
OUT_DIR="${2:?missing output directory}"
FFMPEG_TAG="${3:-n9.1}"
TARBALL_URL="https://github.com/FFmpeg/FFmpeg/archive/refs/tags/${FFMPEG_TAG}.tar.gz"

mkdir -p "$OUT_DIR"
WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

TARBALL="${WORK_DIR}/ffmpeg-${FFMPEG_TAG}.tar.gz"
echo "Downloading FFmpeg ${FFMPEG_TAG} from ${TARBALL_URL} ..."
curl -fsSL "$TARBALL_URL" -o "$TARBALL"
tar -xzf "$TARBALL" -C "$WORK_DIR"
SRC_DIR="$(find "$WORK_DIR" -maxdepth 1 -type d -name 'FFmpeg-*' | head -n 1)"
if [[ -z "$SRC_DIR" ]]; then
  echo "ERROR: extracted FFmpeg source directory not found" >&2
  exit 1
fi

COMMON_FLAGS=(
  --disable-everything
  --disable-encoders
  --disable-decoders
  --enable-decoder=aac
  --disable-filters
  --disable-doc
  --disable-debug
  --disable-autodetect
  --disable-avdevice
  --disable-asm
  --enable-ffmpeg
  --enable-ffprobe
  --enable-small
  --enable-network
  --enable-zlib
  --enable-demuxers
  --enable-muxers
  --enable-parsers
  --enable-bsfs
  --enable-protocol=file,pipe,http,https,tls,tcp,udp,crypto,concat,concatf,data,subfile,httpproxy,async,cache,tee
  --enable-static
  --disable-shared
)

EXTRA_FLAGS=()
EXE_SUFFIX=""
STRIP_BIN="strip"
JOBS=4

case "$PLATFORM" in
  windows)
    EXTRA_FLAGS+=(
      --enable-schannel
      --enable-w32threads
      --pkg-config-flags=--static
      --extra-ldflags=-static
    )
    EXE_SUFFIX=".exe"
    JOBS="$(nproc 2>/dev/null || echo 4)"
    ;;
  linux)
    EXTRA_FLAGS+=(
      --enable-version3
      --enable-openssl
      --enable-pthreads
    )
    JOBS="$(nproc 2>/dev/null || echo 4)"
    ;;
  macos)
    EXTRA_FLAGS+=(
      --enable-securetransport
      --enable-pthreads
    )
    JOBS="$(sysctl -n hw.ncpu 2>/dev/null || echo 4)"
    STRIP_BIN="strip -x"
    ;;
  *)
    echo "ERROR: unsupported platform '$PLATFORM' (expected windows|linux|macos)" >&2
    exit 1
    ;;
esac

cd "$SRC_DIR"
echo "Configuring FFmpeg ${FFMPEG_TAG} for ${PLATFORM} (jobs=${JOBS}) ..."
./configure "${COMMON_FLAGS[@]}" "${EXTRA_FLAGS[@]}"

echo "Building ffmpeg & ffprobe ..."
make -j"${JOBS}" "ffmpeg${EXE_SUFFIX}" "ffprobe${EXE_SUFFIX}"

cp "ffmpeg${EXE_SUFFIX}" "${OUT_DIR}/ffmpeg${EXE_SUFFIX}"
cp "ffprobe${EXE_SUFFIX}" "${OUT_DIR}/ffprobe${EXE_SUFFIX}"
${STRIP_BIN} "${OUT_DIR}/ffmpeg${EXE_SUFFIX}" "${OUT_DIR}/ffprobe${EXE_SUFFIX}" || true
chmod +x "${OUT_DIR}/ffmpeg${EXE_SUFFIX}" "${OUT_DIR}/ffprobe${EXE_SUFFIX}"

echo "Built minimal remux FFmpeg ${FFMPEG_TAG} for ${PLATFORM}:"
ls -lh "${OUT_DIR}/ffmpeg${EXE_SUFFIX}" "${OUT_DIR}/ffprobe${EXE_SUFFIX}"
