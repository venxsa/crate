#!/bin/bash
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

# Build libslirp (BSD-3-Clause) and the GLib it needs (LGPL-2.1-or-later) from
# their releases' sources for arm64 Android: the VM's user-mode networking.
# crate links libslirp; an app packages both libraries beside libcrate.so.
#
#     ANDROID_NDK_HOME=/path/to/ndk ./tools/android/build-slirp.sh <output-dir>
#
# <output-dir>/lib gets libslirp.so and libglib-2.0.so: the ones to link against
# (SLIRP_LIB_DIR=<output-dir>/lib) and to package. GLib stays a library of its
# own because its license asks that it stay replaceable. GLib's dependencies
# (pcre2, libffi, intl) come from its meson subprojects, linked into it.
# Runs on Linux. Needs meson, ninja, pkg-config, curl and patchelf.
set -euo pipefail

GLIB_VERSION=2.90.1
GLIB_SHA256=93c941aa17d5eb1d53fe838365f29a8b4e539c222a256d974ec8f30fc413e396
SLIRP_VERSION=4.9.7
SLIRP_SHA256=d2567fa06a6357c7755d61c67293b2c0bf069b3f2173bde6b76cf768529a1938
API=30

if [ $# -ne 1 ]; then
    echo "usage: $0 <output-dir>" >&2
    exit 2
fi
: "${ANDROID_NDK_HOME:?set it to the Android NDK (r26b or later)}"
TOOLCHAIN="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin"
[ -x "$TOOLCHAIN/aarch64-linux-android$API-clang" ] || {
    echo "no aarch64-linux-android$API-clang in $TOOLCHAIN" >&2
    exit 1
}

mkdir -p "$1"
OUT="$(cd "$1" && pwd)"
SRC="$OUT/src"
WORK="$OUT/build"
PREFIX="$WORK/prefix"
mkdir -p "$SRC" "$OUT/lib"
rm -rf "$WORK"
mkdir -p "$PREFIX/lib/pkgconfig"

fetch() {  # url file sha256
    [ -f "$SRC/$2" ] || curl --fail --location --silent --show-error --retry 3 --output "$SRC/$2" "$1"
    echo "$3  $SRC/$2" | sha256sum --check --quiet
}
fetch "https://download.gnome.org/sources/glib/${GLIB_VERSION%.*}/glib-$GLIB_VERSION.tar.xz" \
      "glib-$GLIB_VERSION.tar.xz" "$GLIB_SHA256"
fetch "https://gitlab.freedesktop.org/slirp/libslirp/-/archive/v$SLIRP_VERSION/libslirp-v$SLIRP_VERSION.tar.gz" \
      "libslirp-v$SLIRP_VERSION.tar.gz" "$SLIRP_SHA256"
tar -xf "$SRC/glib-$GLIB_VERSION.tar.xz" -C "$WORK"
tar -xf "$SRC/libslirp-v$SLIRP_VERSION.tar.gz" -C "$WORK"

cat > "$WORK/cross.ini" <<CROSS
[binaries]
c = '$TOOLCHAIN/aarch64-linux-android$API-clang'
cpp = '$TOOLCHAIN/aarch64-linux-android$API-clang++'
ar = '$TOOLCHAIN/llvm-ar'
nm = '$TOOLCHAIN/llvm-nm'
ranlib = '$TOOLCHAIN/llvm-ranlib'
strip = '$TOOLCHAIN/llvm-strip'
pkg-config = 'pkg-config'

[built-in options]
# 16 KiB pages, which some arm64 devices run with from Android 15 on.
c_link_args = ['-Wl,-z,max-page-size=16384']
cpp_link_args = ['-Wl,-z,max-page-size=16384']

[properties]
# What GLib would run a program to find out, which the build machine can't.
needs_exe_wrapper = true
growing_stack = false
have_c99_vsnprintf = true
have_c99_snprintf = true
have_unix98_printf = true

[host_machine]
system = 'android'
cpu_family = 'aarch64'
cpu = 'aarch64'
endian = 'little'
CROSS

# Only what this build installs: never the build machine's own libraries.
export PKG_CONFIG_LIBDIR="$PREFIX/lib/pkgconfig"
export PKG_CONFIG_PATH=""

# Each build step runs quietly and shows its output only when it fails.
quietly() {
    "$@" > "$WORK/step.log" 2>&1 || { cat "$WORK/step.log" >&2; return 1; }
}

echo "==> GLib $GLIB_VERSION"
quietly meson setup "$WORK/glib" "$WORK/glib-$GLIB_VERSION" --cross-file "$WORK/cross.ini" \
    --prefix "$PREFIX" --libdir lib --buildtype release --default-library shared \
    --wrap-mode default \
    -Dtests=false -Dinstalled_tests=false -Dintrospection=disabled -Dnls=disabled \
    -Dlibmount=disabled -Dselinux=disabled -Dxattr=false -Dman-pages=disabled \
    -Ddocumentation=false -Dsysprof=disabled -Ddtrace=disabled -Dsystemtap=disabled \
    -Dglib_debug=disabled -Dlibelf=disabled \
    -Dpcre2:default_library=static -Dlibffi:default_library=static \
    -Dproxy-libintl:default_library=static
quietly meson compile -C "$WORK/glib"
quietly meson install -C "$WORK/glib"

echo "==> libslirp $SLIRP_VERSION"
quietly meson setup "$WORK/slirp" "$WORK/libslirp-v$SLIRP_VERSION" --cross-file "$WORK/cross.ini" \
    --prefix "$PREFIX" --libdir lib --buildtype release --default-library shared
quietly meson compile -C "$WORK/slirp"
quietly meson install -C "$WORK/slirp"

# An APK carries libraries named lib*.so and no links to them, so each library,
# and what each says it needs, must use the unversioned name.
unversion() {  # name
    cp -L "$PREFIX/lib/$1" "$OUT/lib/$1"
    patchelf --set-soname "$1" "$OUT/lib/$1"
}
unversion libglib-2.0.so
unversion libslirp.so
for lib in "$OUT"/lib/libslirp.so "$OUT"/lib/libglib-2.0.so; do
    for needed in $(patchelf --print-needed "$lib"); do
        case "$needed" in
            *.so.*) patchelf --replace-needed "$needed" "${needed%%.so.*}.so" "$lib" ;;
        esac
    done
    "$TOOLCHAIN/llvm-strip" --strip-unneeded "$lib"
done

for lib in libslirp.so libglib-2.0.so; do
    echo "$lib needs: $(patchelf --print-needed "$OUT/lib/$lib" | tr '\n' ' ')"
done
echo "glib $GLIB_VERSION, libslirp $SLIRP_VERSION in $OUT/lib"
