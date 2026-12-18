#!/usr/bin/env bash
# Build the universal tarball bundle: muktosur-<version>-x86_64.tar.xz
#
# The binary is built inside an Ubuntu 22.04 (glibc 2.35) container so it
# runs on every current distro, with all non-libc/non-glib shared libraries
# bundled next to it. Flat library (no GTK 4.14 APIs, no TreeListModel) to
# match the oldest supported platform. The native PipeWire backend is left
# out: the bundled PulseAudio library reaches PipeWire systems through
# pipewire-pulse, and our libspa bindings need newer headers than jammy's.
#
# Requires: podman, network for apt/rustup on first run.
# Output: target/dist/muktosur-<version>-x86_64.tar.xz
set -euo pipefail

cd "$(dirname "$0")/../../.."
ROOT="$PWD"
VERSION="$(grep -m1 '^version' Cargo.toml | sed 's/.*= *"//; s/".*//')"
OUT="$ROOT/target/dist"
STAGE="$OUT/muktosur-$VERSION-x86_64"
mkdir -p "$OUT"
STAGE_OUT="$(mktemp -d "$OUT/stage-out.XXXXXX")"
trap 'rm -rf "$STAGE_OUT"' EXIT

echo "== building in ubuntu:22.04 container (glibc 2.35 floor)"
podman run --rm \
    -v "$ROOT:/src:ro" \
    -v "$STAGE_OUT:/out" \
    -w /src \
    ubuntu:22.04 \
    bash -c '
        set -euo pipefail
        export DEBIAN_FRONTEND=noninteractive
        apt-get update -qq
        apt-get install -y -qq --no-install-recommends \
            curl ca-certificates build-essential pkg-config \
            libgtk-4-dev libasound2-dev libpulse-dev > /dev/null
        if [ ! -x "$HOME/.cargo/bin/cargo" ]; then
            curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs \
                | sh -s -- -y --profile minimal --default-toolchain stable
        fi
        export PATH="$HOME/.cargo/bin:$PATH"
        export CARGO_TARGET_DIR=/tmp/muktosur-target
        cargo build --locked --release -p muktosur-app \
            --no-default-features --features gui
        cp "$CARGO_TARGET_DIR/release/muktosur" /out/muktosur
        # Collect libraries HERE, where the ldd paths are valid; copying
        # from the host afterwards breaks when host lib versions differ.
        mkdir -p /out/libs
        ldd "$CARGO_TARGET_DIR/release/muktosur" \
            | awk "/=> \// {print \$3}" \
            | while IFS= read -r lib; do cp -L "$lib" /out/libs/; done
        # gdk-pixbuf loaders are dlopen modules ldd cannot see; generate
        # loaders.cache inside the container so its ABI matches the loaders,
        # and collect loader shared-library dependencies too.
        mkdir -p /out/pixbuf-loaders
        cp /usr/lib/*/gdk-pixbuf-2.0/*/loaders/*.so /out/pixbuf-loaders/ \
            2>/dev/null || true
        for loader in /out/pixbuf-loaders/*.so; do
            [ -e "$loader" ] || continue
            ldd "$loader" \
                | awk "/=> \// {print \$3}" \
                | while IFS= read -r lib; do cp -L "$lib" /out/libs/ 2>/dev/null || true; done
        done
        QUERY_LOADERS="$(command -v gdk-pixbuf-query-loaders || find /usr/lib -name gdk-pixbuf-query-loaders -type f 2>/dev/null | head -n1 || true)"
        if [ -n "$QUERY_LOADERS" ] && [ -n "$(ls -A /out/pixbuf-loaders 2>/dev/null)" ]; then
            "$QUERY_LOADERS" /out/pixbuf-loaders/*.so > /out/loaders.cache || true
        fi
    '

echo "== assembling bundle in $STAGE"
rm -rf "$STAGE"
mkdir -p "$STAGE/bin" "$STAGE/lib" \
    "$STAGE/share/applications" "$STAGE/share/icons/hicolor/scalable/apps"
cp "$STAGE_OUT/muktosur" "$STAGE/bin/muktosur"
chmod +x "$STAGE/bin/muktosur"

# Bundle every collected library except the glibc core set, which must
# come from the host loader (bundling libc causes subtle mismatches), and
# except the glib stack: any host with GTK 4.6+ ships glib >= 2.72, glib
# is backward compatible, and host dlopen'd modules (IM, GIO) must match
# the host glib rather than our bundled older one.
for lib in "$STAGE_OUT/libs"/*.so*; do
    [ -e "$lib" ] || continue
    case "$(basename "$lib")" in
        libc.so.*|ld-linux*.so*|libpthread.so.*|libdl.so.*|libm.so.*|\
        librt.so.*|libutil.so.*|libresolv.so.*|libgcc_s.so.*|\
        libglib-2.0.so.*|libgobject-2.0.so.*|libgio-2.0.so.*|libgmodule-2.0.so.*)
            continue ;;
    esac
    cp -L "$lib" "$STAGE/lib/"
done

# gdk-pixbuf loaders (PNG/JPEG cover art) with relocatable cache template.
if [ -d "$STAGE_OUT/pixbuf-loaders" ] && [ -n "$(ls -A "$STAGE_OUT/pixbuf-loaders" 2>/dev/null)" ]; then
    mkdir -p "$STAGE/lib/gdk-pixbuf-2.0/2.10.0/loaders"
    cp "$STAGE_OUT/pixbuf-loaders"/*.so "$STAGE/lib/gdk-pixbuf-2.0/2.10.0/loaders/"
    if [ -f "$STAGE_OUT/loaders.cache" ]; then
        sed 's|"/out/pixbuf-loaders/|"@BUNDLE_DIR@/lib/gdk-pixbuf-2.0/2.10.0/loaders/|g' \
            "$STAGE_OUT/loaders.cache" \
            > "$STAGE/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache.in"
    fi
fi

# Desktop entry + app icon (same files the .deb ships).
cp crates/app/packaging/muktosur.desktop \
    "$STAGE/share/applications/io.github.muktosur.Muktosur.desktop"
cp crates/app/packaging/icons/muktosur.svg \
    "$STAGE/share/icons/hicolor/scalable/apps/"
for size in 48x48 128x128 256x256 512x512; do
    mkdir -p "$STAGE/share/icons/hicolor/$size/apps"
    cp "crates/app/packaging/icons/hicolor/$size/apps/muktosur.png" \
        "$STAGE/share/icons/hicolor/$size/apps/"
done

cat > "$STAGE/run.sh" <<'LAUNCHER'
#!/bin/sh
SCRIPT="$(readlink -f "$0" 2>/dev/null || printf '%s' "$0")"
DIR="$(cd "$(dirname "$SCRIPT")" && pwd)"
export LD_LIBRARY_PATH="$DIR/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
if [ -d "$DIR/lib/gdk-pixbuf-2.0/2.10.0/loaders" ]; then
    export GDK_PIXBUF_MODULEDIR="$DIR/lib/gdk-pixbuf-2.0/2.10.0/loaders"
    if [ -f "$DIR/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache.in" ]; then
        CACHE_DIR="${XDG_CACHE_HOME:-$HOME/.cache}/muktosur"
        mkdir -p "$CACHE_DIR"
        sed "s|@BUNDLE_DIR@|$DIR|g" \
            "$DIR/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache.in" \
            > "$CACHE_DIR/loaders.cache"
        export GDK_PIXBUF_MODULE_FILE="$CACHE_DIR/loaders.cache"
    fi
fi
export XDG_DATA_DIRS="$DIR/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
# Host GIO and IM modules are used directly because GLib itself comes from the host.
exec "$DIR/bin/muktosur" "$@"
LAUNCHER
chmod +x "$STAGE/run.sh"

cat > "$STAGE/README.txt" <<'README'
Muktosur universal bundle (x86_64 Linux)

Run:  ./run.sh [audio files...]

The binary and most libraries are bundled; the host provides glibc
(>= 2.35), GLib >= 2.72 (present on any GTK 4 desktop), a D-Bus session,
and an audio stack (ALSA / PulseAudio / PipeWire). For desktop integration, copy
share/applications/*.desktop and share/icons into ~/.local/share/.
README
tar -cJf "$OUT/muktosur-$VERSION-x86_64.tar.xz" -C "$OUT" "muktosur-$VERSION-x86_64"
echo "== done: $OUT/muktosur-$VERSION-x86_64.tar.xz"
du -h "$OUT/muktosur-$VERSION-x86_64.tar.xz"
