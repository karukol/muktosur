#!/bin/sh
# Build the universal tarball bundle: muktosur-<version>-x86_64.tar.xz
#
# The binary is built inside an Ubuntu 22.04 (glibc 2.35) container so it
# runs on every current distro, with all non-libc shared libraries bundled
# next to it. Flat library (no GTK 4.14 APIs, no TreeListModel) to match
# the oldest supported platform. The native PipeWire backend is left out:
# the bundled PulseAudio library reaches PipeWire systems through
# pipewire-pulse, and our libspa bindings need newer headers than jammy's.
#
# Requires: podman (or docker), network for apt/rustup on first run.
# Output: target/dist/muktosur-<version>-x86_64.tar.xz
set -eu

cd "$(dirname "$0")/../../.."
ROOT="$PWD"
VERSION="$(grep -m1 '^version' Cargo.toml | sed 's/.*= *"//; s/".*//')"
OUT="$ROOT/target/dist"
STAGE="$OUT/muktosur-$VERSION-x86_64"
mkdir -p "$OUT/stage-out"

echo "== building in ubuntu:22.04 container (glibc 2.35 floor)"
podman run --rm \
    -v "$ROOT:/src:ro" \
    -v "$OUT/stage-out:/out" \
    -w /src \
    ubuntu:22.04 \
    sh -c '
        set -eu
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
        cargo build --release -p muktosur-app \
            --no-default-features --features gui
        cp "$CARGO_TARGET_DIR/release/muktosur" /out/muktosur
        # Collect libraries HERE, where the ldd paths are valid; copying
        # from the host afterwards breaks when host lib versions differ.
        mkdir -p /out/libs
        ldd "$CARGO_TARGET_DIR/release/muktosur" \
            | awk "/=> \// {print \$3}" \
            | while read -r lib; do cp -L "$lib" /out/libs/ || true; done
        # gdk-pixbuf loaders are dlopen modules ldd cannot see.
        mkdir -p /out/pixbuf-loaders
        cp /usr/lib/*/gdk-pixbuf-2.0/*/loaders/*.so /out/pixbuf-loaders/ \
            2>/dev/null || true
        mkdir -p /out/gio-modules
        cp /usr/lib/*/gio/modules/*.so /out/gio-modules/ 2>/dev/null || true
    '

echo "== assembling bundle in $STAGE"
rm -rf "$STAGE"
mkdir -p "$STAGE/bin" "$STAGE/lib" \
    "$STAGE/share/applications" "$STAGE/share/icons/hicolor/scalable/apps"
cp "$OUT/stage-out/muktosur" "$STAGE/bin/muktosur"
chmod +x "$STAGE/bin/muktosur"

# Bundle every collected library except the glibc core set, which must
# come from the host loader (bundling libc causes subtle mismatches), and
# except the glib stack: any host with GTK 4.6+ ships glib >= 2.72, glib
# is backward compatible, and host dlopen'd modules (IM, GIO) must match
# the host glib rather than our bundled older one.
for lib in "$OUT/stage-out/libs"/*.so*; do
    [ -e "$lib" ] || continue
    case "$(basename "$lib")" in
        libc.so.*|ld-linux*.so*|libpthread.so.*|libdl.so.*|libm.so.*|\
        librt.so.*|libutil.so.*|libresolv.so.*|libgcc_s.so.*|\
        libglib-2.0.so.*|libgobject-2.0.so.*|libgio-2.0.so.*|libgmodule-2.0.so.*)
            continue ;;
    esac
    cp -L "$lib" "$STAGE/lib/"
done

# gdk-pixbuf loaders (PNG/JPEG cover art) are dlopen modules ldd cannot see.
if [ -d "$OUT/stage-out/pixbuf-loaders" ] && [ -n "$(ls -A "$OUT/stage-out/pixbuf-loaders" 2>/dev/null)" ]; then
    mkdir -p "$STAGE/lib/gdk-pixbuf-2.0/2.10.0/loaders"
    cp "$OUT/stage-out/pixbuf-loaders"/*.so "$STAGE/lib/gdk-pixbuf-2.0/2.10.0/loaders/"
    if command -v gdk-pixbuf-query-loaders >/dev/null; then
        gdk-pixbuf-query-loaders \
            "$STAGE"/lib/gdk-pixbuf-2.0/2.10.0/loaders/*.so \
            > "$STAGE/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache" 2>/dev/null || true
    fi
fi

# GIO modules (dconf settings backend etc.), if the build has any.
if [ -d "$OUT/stage-out/gio-modules" ] && [ -n "$(ls -A "$OUT/stage-out/gio-modules" 2>/dev/null)" ]; then
    mkdir -p "$STAGE/lib/gio/modules"
    cp "$OUT/stage-out/gio-modules"/*.so "$STAGE/lib/gio/modules/"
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
DIR="$(cd "$(dirname "$0")" && pwd)"
export LD_LIBRARY_PATH="$DIR/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
if [ -d "$DIR/lib/gdk-pixbuf-2.0/2.10.0/loaders" ]; then
    export GDK_PIXBUF_MODULEDIR="$DIR/lib/gdk-pixbuf-2.0/2.10.0/loaders"
    [ -f "$DIR/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache" ] && \
        export GDK_PIXBUF_MODULE_FILE="$DIR/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache"
fi
export XDG_DATA_DIRS="$DIR/share${XDG_DATA_DIRS:+:$XDG_DATA_DIRS}"
# Prefer bundled GIO modules (host ones may expect a newer glib than the
# bundled one); IM modules are unnecessary for a music player and host
# ones can mismatch the bundled glib the same way.
[ -d "$DIR/lib/gio/modules" ] && export GIO_MODULE_DIR="$DIR/lib/gio/modules"
export GTK_IM_MODULE=""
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
