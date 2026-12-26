#!/usr/bin/env bash
# Cross-compile official Tuxera ntfs-3g 2022.10.3 as a stripped, statically
# linked Android aarch64 (API 30) binary using built-in libfuse-lite.
#
# Usage:
#   scripts/build_ntfs3g_android.sh --out <path> [--ndk <ndk-dir>] [--api 30] [--tarball <tgz>] [--work-dir <dir>]
set -euo pipefail

readonly NTFS3G_VERSION="2022.10.3"
readonly NTFS3G_TARBALL="ntfs-3g_ntfsprogs-${NTFS3G_VERSION}.tgz"
readonly NTFS3G_URL="${NTFS3G_URL:-https://tuxera.com/opensource/${NTFS3G_TARBALL}}"
readonly NTFS3G_SHA256="f20e36ee68074b845e3629e6bced4706ad053804cbaf062fbae60738f854170c"

OUT=""
NDK="${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-}}"
API="30"
TARBALL_PATH=""
WORK_DIR=""
CLEANUP_WORK=0

usage() {
  cat <<'EOF'
Usage: build_ntfs3g_android.sh --out <path> [options]

Options:
  --out <path>       Output path for stripped static aarch64 ntfs-3g binary (required)
  --ndk <dir>        Android NDK root (defaults to $ANDROID_NDK_HOME or $ANDROID_NDK_ROOT)
  --api <level>      Android API level (default: 30)
  --tarball <path>   Pre-downloaded ntfs-3g_ntfsprogs-2022.10.3.tgz (verified against pinned SHA-256)
  --work-dir <dir>   Working directory for download/build (default: temporary directory)
  -h, --help         Show this help
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --out)
      [ $# -ge 2 ] || { echo "error: --out requires an argument" >&2; exit 2; }
      OUT="$2"
      shift 2
      ;;
    --ndk)
      [ $# -ge 2 ] || { echo "error: --ndk requires an argument" >&2; exit 2; }
      NDK="$2"
      shift 2
      ;;
    --api)
      [ $# -ge 2 ] || { echo "error: --api requires an argument" >&2; exit 2; }
      API="$2"
      shift 2
      ;;
    --tarball)
      [ $# -ge 2 ] || { echo "error: --tarball requires an argument" >&2; exit 2; }
      TARBALL_PATH="$2"
      shift 2
      ;;
    --work-dir)
      [ $# -ge 2 ] || { echo "error: --work-dir requires an argument" >&2; exit 2; }
      WORK_DIR="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [ -z "$OUT" ]; then
  echo "error: --out <path> is required" >&2
  usage >&2
  exit 2
fi

if [ -z "$NDK" ] || [ ! -d "$NDK" ]; then
  echo "error: Android NDK directory not found (set ANDROID_NDK_HOME or pass --ndk)" >&2
  exit 1
fi

case "$API" in
  ''|*[!0-9]*)
    echo "error: --api must be a positive integer (got '$API')" >&2
    exit 2
    ;;
esac

TOOLCHAIN="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin"
CC="$TOOLCHAIN/aarch64-linux-android${API}-clang"
AR="$TOOLCHAIN/llvm-ar"
RANLIB="$TOOLCHAIN/llvm-ranlib"
STRIP="$TOOLCHAIN/llvm-strip"
NM="$TOOLCHAIN/llvm-nm"

for tool in "$CC" "$AR" "$RANLIB" "$STRIP" "$NM"; do
  if [ ! -x "$tool" ]; then
    echo "error: required NDK tool not executable: $tool" >&2
    exit 1
  fi
done

for host_tool in curl tar make sha256sum; do
  if ! command -v "$host_tool" >/dev/null 2>&1; then
    echo "error: required host tool missing: $host_tool" >&2
    exit 1
  fi
done

if [ -z "$WORK_DIR" ]; then
  WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/skyward-ntfs3g.XXXXXX")"
  CLEANUP_WORK=1
else
  mkdir -p "$WORK_DIR"
fi

cleanup() {
  if [ "$CLEANUP_WORK" -eq 1 ] && [ -n "$WORK_DIR" ]; then
    rm -rf "$WORK_DIR"
  fi
}
trap cleanup EXIT

# Resolve OUT to an absolute path before changing directories.
OUT_DIR="$(dirname "$OUT")"
OUT_BASE="$(basename "$OUT")"
mkdir -p "$OUT_DIR"
OUT_ABS="$(cd "$OUT_DIR" && pwd)/$OUT_BASE"

if [ -n "$TARBALL_PATH" ]; then
  if [ ! -f "$TARBALL_PATH" ]; then
    echo "error: tarball not found: $TARBALL_PATH" >&2
    exit 1
  fi
  TARBALL="$(cd "$(dirname "$TARBALL_PATH")" && pwd)/$(basename "$TARBALL_PATH")"
else
  TARBALL="$WORK_DIR/$NTFS3G_TARBALL"
  if [ ! -f "$TARBALL" ]; then
    echo "Downloading ntfs-3g ${NTFS3G_VERSION} from ${NTFS3G_URL}..." >&2
    TMP_DL="${TARBALL}.part.$$"
    rm -f "$TMP_DL"
    curl -fLsS --connect-timeout 30 --max-time 180 --retry 3 --retry-delay 2 \
      "$NTFS3G_URL" -o "$TMP_DL"
    mv -f "$TMP_DL" "$TARBALL"
  fi
fi

echo "Verifying SHA-256 of ${TARBALL}..." >&2
echo "${NTFS3G_SHA256}  ${TARBALL}" | sha256sum --check - >&2

SRC_ROOT="$WORK_DIR/src"
BUILD_DIR="$WORK_DIR/build"
rm -rf "$SRC_ROOT" "$BUILD_DIR"
mkdir -p "$SRC_ROOT" "$BUILD_DIR"

tar -xzf "$TARBALL" -C "$SRC_ROOT"
SRC_DIR="$SRC_ROOT/ntfs-3g_ntfsprogs-${NTFS3G_VERSION}"
if [ ! -x "$SRC_DIR/configure" ]; then
  echo "error: extracted archive lacks $SRC_DIR/configure" >&2
  exit 1
fi

JOBS="$(nproc 2>/dev/null || echo 4)"

(
  cd "$BUILD_DIR"
  export LC_ALL=C
  export CC AR RANLIB STRIP NM
  export CFLAGS="-Os -ffunction-sections -fdata-sections -ftrivial-auto-var-init=zero"
  export LDFLAGS="-Wl,--gc-sections"

  # Android Bionic integrates pthreads directly into libc (no separate libpthread),
  # so seed autoconf's pthread check and clear LIBFUSE_LITE_LIBS during make.
  # --with-fuse=internal embeds libfuse-lite directly (no external libfuse or
  # fusermount binary needed), --disable-mtab avoids touching /etc/mtab in
  # recovery, --disable-plugins avoids dlopen() in static Bionic, and
  # --enable-really-static produces a self-contained static aarch64 binary.
  "$SRC_DIR/configure" \
    --host=aarch64-linux-android \
    --with-fuse=internal \
    --disable-library \
    --disable-ntfsprogs \
    --disable-ldconfig \
    --disable-mtab \
    --disable-plugins \
    --disable-crypto \
    --disable-quarantined \
    --disable-extras \
    --without-uuid \
    --without-hd \
    --enable-really-static \
    ac_cv_lib_pthread_pthread_create=yes

  make -j"$JOBS" LIBFUSE_LITE_LIBS="" -C libfuse-lite
  make -j"$JOBS" LIBFUSE_LITE_LIBS="" -C libntfs-3g
  make -j"$JOBS" LIBFUSE_LITE_LIBS="" -C src ntfs-3g
)

BUILT="$BUILD_DIR/src/ntfs-3g"
if [ ! -f "$BUILT" ]; then
  echo "error: build did not produce $BUILT" >&2
  exit 1
fi

STAGE="${OUT_ABS}.tmp.$$"
cp "$BUILT" "$STAGE"
"$STRIP" --strip-all "$STAGE"
chmod 0755 "$STAGE"

# Verify static ELF64 little-endian AArch64 output with zero dynamic deps.
if command -v readelf >/dev/null 2>&1; then
  hdr="$(LC_ALL=C readelf -h "$STAGE")"
  echo "$hdr" | grep -Fq "Class:                             ELF64" || {
    echo "error: output is not ELF64" >&2; rm -f "$STAGE"; exit 1;
  }
  echo "$hdr" | grep -Fq "Machine:                           AArch64" || {
    echo "error: output is not AArch64" >&2; rm -f "$STAGE"; exit 1;
  }
  if LC_ALL=C readelf -d "$STAGE" 2>/dev/null | grep -Fq "(NEEDED)"; then
    echo "error: output has unexpected DT_NEEDED shared library dependencies" >&2
    LC_ALL=C readelf -d "$STAGE" >&2 || true
    rm -f "$STAGE"
    exit 1
  fi
fi

mv -f "$STAGE" "$OUT_ABS"
echo "Built static Android aarch64 (API ${API}) ntfs-3g ${NTFS3G_VERSION}: ${OUT_ABS} ($(wc -c < "$OUT_ABS") bytes)" >&2
