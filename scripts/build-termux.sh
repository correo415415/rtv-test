#!/data/data/com.termux/files/usr/bin/bash
# build-termux.sh — builds rtv NATIVELY inside Termux (Android).
#
# Usage (from the repo root, in a Termux session):
#   bash scripts/build-termux.sh
#
# What it does:
#   1. Installs the build dependencies with pkg (rust, clang, etc.).
#   2. Builds FFmpeg 8.1.4 from source (minimal LGPL config, decode only)
#      into $HOME/rtv-ffmpeg — the same pinned version as every other
#      platform (Termux's own ffmpeg moves on its own schedule and pulls
#      in many more libraries). The result is cached: re-running the
#      script doesn't rebuild it.
#   3. Builds rtv with `--no-default-features --features pulse`:
#      cpal/AAudio doesn't work from a Termux console process; audio
#      goes through PulseAudio (pkg install pulseaudio, see README).
#
# Result: target/release/rtv (linked against $HOME/rtv-ffmpeg/lib) and
# an `rtv` wrapper in $PREFIX/bin with LD_LIBRARY_PATH already set.
set -euo pipefail

FF_VERSION="${FF_VERSION:-8.1.4}"   # keep in sync with FF_SRC_VERSION in build.yml
FF_PREFIX="${FF_PREFIX:-$HOME/rtv-ffmpeg}"
NPROC="$(nproc 2>/dev/null || echo 2)"

say() { printf '\033[1;36m== %s\033[0m\n' "$*"; }

if [ -z "${TERMUX_VERSION:-}" ] && ! echo "${PREFIX:-}" | grep -q com.termux; then
    echo "WARNING: this doesn't look like Termux (PREFIX=${PREFIX:-?}). Continuing..." >&2
fi

# Termux has no /bin/sh: #!/bin/sh shebangs are rewritten by the
# termux-exec shim, which the login shell loads through LD_PRELOAD. When
# we come in without a login (CI's docker exec, plain ssh...), load it
# by hand.
if [ -z "${LD_PRELOAD:-}" ] && [ -n "${PREFIX:-}" ]; then
    for _so in "$PREFIX/lib/libtermux-exec-ld-preload.so" \
               "$PREFIX/lib/libtermux-exec.so"; do
        [ -f "$_so" ] && { export LD_PRELOAD="$_so"; break; }
    done
fi

# ---------------------------------------------------------------- deps --
say "Installing build dependencies (pkg)"
# binutils: ar/ranlib for the *-sys crates. libdav1d = decent AV1 decode.
# libgnutls: TLS for libavformat's https protocol (network playback /
# yt-dlp). LGPLv2.1+, same license as the rest of the build.
# termux-pkg.sh ROTATES mirrors until it finds a consistent one: Termux
# mirrors fall out of sync often (indexes with "unexpected size" or
# impossible dependencies like "ncurses (= X) but Y is to be installed")
# and the only reliable cure is trying another mirror.
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
sh "$SCRIPT_DIR/termux-pkg.sh" rust clang make pkg-config binutils curl tar xz-utils libdav1d libgnutls

# nasm is only needed for the x86 asm (CI's x86_64 termux-docker; on an
# aarch64 phone the NEON asm is assembled by clang, no nasm). If it
# can't be installed, x86 asm is disabled (test build, not a release).
ARCH="$(uname -m)"
X86ASM_FLAG=""
if [ "$ARCH" = "x86_64" ] || [ "$ARCH" = "i686" ]; then
    if ! (pkg install -y nasm >/dev/null 2>&1 && command -v nasm >/dev/null); then
        X86ASM_FLAG="--disable-x86asm"
    fi
fi

# -------------------------------------------------------------- FFmpeg --
if [ -f "$FF_PREFIX/.rtv-ffmpeg-$FF_VERSION" ]; then
    say "FFmpeg $FF_VERSION already built in $FF_PREFIX (cached)"
else
    say "Building FFmpeg $FF_VERSION from source (takes a while)"
    SRC_DIR="$(mktemp -d)"
    # GitHub mirror first (ffmpeg.org resets connections sometimes).
    curl -fsSL --retry 5 --retry-all-errors --retry-delay 5 -o "$SRC_DIR/ff.tar" \
        "https://github.com/FFmpeg/FFmpeg/archive/refs/tags/n${FF_VERSION}.tar.gz" ||
    curl -fsSL --retry 5 --retry-all-errors --retry-delay 5 -o "$SRC_DIR/ff.tar" \
        "https://ffmpeg.org/releases/ffmpeg-${FF_VERSION}.tar.xz"
    tar -xf "$SRC_DIR/ff.tar" -C "$SRC_DIR" --strip-components=1
    cd "$SRC_DIR"
    # Minimal config for rtv: DECODE only (no avfilter/avdevice, no
    # encoders/muxers). Same as CI's Linux build minus VAAPI (no
    # accessible /dev/dri on Android without root).
    # `sh ./configure`: the tarball's shebang is #!/bin/sh, which doesn't
    # exist on Termux (extra belt in case the LD_PRELOAD above didn't apply).
    sh ./configure --prefix="$FF_PREFIX" \
        --enable-shared --disable-static \
        --disable-programs --disable-doc \
        --disable-avdevice --disable-avfilter \
        --disable-encoders --disable-muxers \
        --disable-xlib --disable-libxcb \
        --disable-vulkan \
        --enable-libdav1d --enable-gnutls $X86ASM_FLAG
    # https built in or bust: without TLS there's no network playback.
    grep -q "CONFIG_HTTPS_PROTOCOL 1" config_components.h
    make -j"$NPROC"
    make install
    cp COPYING.LGPLv2.1 "$FF_PREFIX/LICENSE.txt" 2>/dev/null || true
    touch "$FF_PREFIX/.rtv-ffmpeg-$FF_VERSION"
    cd - >/dev/null
    rm -rf "$SRC_DIR"
fi

# ------------------------------------------------------------------ rtv --
say "Building rtv (audio backend: pulse)"
export FFMPEG_DIR="$FF_PREFIX"
# bindgen needs libclang; on Termux it lives in $PREFIX/lib.
export LIBCLANG_PATH="${LIBCLANG_PATH:-$PREFIX/lib}"
cargo build --release --locked --no-default-features --features pulse

# Convenience wrapper: rtv on the PATH with LD_LIBRARY_PATH set.
say "Installing wrapper in \$PREFIX/bin/rtv"
BIN="$(pwd)/target/release/rtv"
cat > "$PREFIX/bin/rtv" << WRAP
#!/data/data/com.termux/files/usr/bin/bash
export LD_LIBRARY_PATH="$FF_PREFIX/lib:\${LD_LIBRARY_PATH:-}"
exec "$BIN" "\$@"
WRAP
chmod +x "$PREFIX/bin/rtv"

say "Done. Try:  rtv --version"
echo "For AUDIO install and start PulseAudio:"
echo "  pkg install pulseaudio"
echo "  pulseaudio --start --exit-idle-time=-1"
echo "and play as usual:  rtv video.mp4"
