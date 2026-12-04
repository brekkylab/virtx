#!/bin/sh
# Build the X server `display` runs into PREFIX: X.Org's Xvfb with GLX, as one static binary
# that needs nothing of the image it runs in, with the keymap compiler and keymaps it needs.
# `cargo xtask build abin` runs it, and display's build.rs builds what it leaves into display.
#
#     xtask/scripts/build-xvfb.sh PREFIX
#
#     Xvfb      the X server, linked statically against musl. For a GLX client it has Mesa's
#               dril, the DRI driver Mesa makes for X servers: a fixed list of framebuffer
#               configs, and no rendering, which a client does with its own Mesa. dril is
#               linked in (3rdparty/_patches/xserver/0001), as a static binary cannot dlopen
#               it, and the GL entry points the server's GLX links are Mesa's glapi with no GL
#               behind them (xvfb-gl.c): the server calls GL only for an indirect context,
#               which dril never makes.
#     xkbcomp   the keymap compiler, static too, which the server runs for each keymap as
#               `./xkbcomp`: from the directory it is started in.
#     xkb/      xkeyboard-config's keymaps, the directory `-xkbdir` names.
#
# The server's fonts are its built-in ones, `fixed` and `cursor` (`-fp built-ins`): a program
# that asks for another core font gets none, and most draw their text themselves.
#
# Built in Alpine, for musl and this host's architecture, in docker, under `build/xvfb/` of
# this repository, as alib is (build-alib.sh). The sources are fetched there and checked
# against the sha256 pinned below; Alpine's packages give the compiler and the static archives
# it has of the rest. The X server is patched with 3rdparty/_patches/xserver, in order.
# X.Org's and Mesa's code is MIT-licensed, xkeyboard-config's under MIT-style terms, and libmd
# BSD-licensed.
set -eu

PREFIX="${1:?usage: build-xvfb.sh PREFIX}"
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
BUILD="$ROOT/build/xvfb"

# What the server is built from: this script, which pins every source, the GL it links and
# the patches, which `.virtx-tree` in PREFIX records. A build of this tree is kept;
# `XVFB_CHECK=1` builds nothing and fails unless PREFIX has one, and `XVFB_REBUILD=1` builds
# again regardless.
TREE=$(cat "$0" "$ROOT/xtask/scripts/xvfb-gl.c" "$ROOT/3rdparty/_patches/xserver"/*.patch | cksum | cut -d' ' -f1)
# `-f`, not `-x`: on Windows a file is executable by its name, and an ELF binary's is not.
if [ -f "$PREFIX/Xvfb" ] && [ "$(cat "$PREFIX/.virtx-tree" 2>/dev/null)" = "$TREE" ]; then
    CURRENT=1
fi
if [ -n "${XVFB_CHECK:-}" ]; then
    if [ -n "${CURRENT:-}" ]; then exit 0; else exit 1; fi
fi
if [ -z "${XVFB_REBUILD:-}" ] && [ -n "${CURRENT:-}" ]; then
    echo "Xvfb already built in $PREFIX (XVFB_REBUILD=1 to build it again)"
    exit 0
fi

case "$(uname -m)" in
    arm64 | aarch64) ARCH=aarch64 ;;
    x86_64) ARCH=x86_64 ;;
    *) echo "unsupported host arch: $(uname -m)" >&2; exit 1 ;;
esac

command -v docker >/dev/null 2>&1 || { echo "missing docker" >&2; exit 1; }
os=$(docker info --format '{{.OSType}}') || { echo "cannot reach docker; is its daemon running?" >&2; exit 1; }
if [ "$os" != "linux" ]; then
    echo "docker is in Windows container mode; switch it to Linux containers" >&2
    exit 1
fi

mkdir -p "$BUILD" "$PREFIX"
PREFIX="$(cd "$PREFIX" && pwd)"

# The X server's patches and the GL it links, where the container sees them.
rm -rf "$BUILD/patches"
mkdir -p "$BUILD/patches/xserver"
cp "$ROOT/3rdparty/_patches/xserver"/*.patch "$BUILD/patches/xserver/"
cp "$ROOT/xtask/scripts/xvfb-gl.c" "$BUILD/"

# Written out rather than passed to `docker run sh -c`, so that the quoting survives a Windows
# command line intact.
cat > "$BUILD/build.sh" <<'EOF'
set -eu

WORK=/build/work
# The static archives built here, with their headers and pkg-config files.
DEPS=$WORK/deps
OUT=$WORK/out
rm -rf "$WORK/src" "$DEPS" "$OUT" "$WORK/xkbdata"
mkdir -p "$WORK/sources" "$WORK/src" "$DEPS" "$OUT"

apk add --no-cache \
    build-base linux-headers meson ninja pkgconf xz curl patch file \
    bison flex python3 py3-mako py3-packaging py3-yaml perl \
    xorgproto xtrans util-macros font-util-dev \
    libx11-dev libx11-static libxcb-dev libxcb-static libxext-dev libxfixes-dev \
    libxxf86vm-dev libxrandr-dev libdrm-dev \
    pixman-dev pixman-static zlib-dev zlib-static xdpyinfo >/dev/null

# Each tarball, where it is fetched from, and its sha256. Mesa is the release alib is built
# from (build-alib.sh), though only its dril and glapi are taken here.
while read -r file url sum; do
    if [ ! -f "$WORK/sources/$file" ]; then
        echo "fetching $url"
        curl -fsSL --retry 3 -o "$WORK/sources/$file" "$url"
    fi
    if ! echo "$sum  $WORK/sources/$file" | sha256sum -c >/dev/null; then
        rm -f "$WORK/sources/$file"
        echo "$file is not the $sum pinned for it" >&2
        exit 1
    fi
    tar -xf "$WORK/sources/$file" -C "$WORK/src"
done <<'SOURCES'
xorg-server-21.1.24.tar.xz https://www.x.org/releases/individual/xserver/xorg-server-21.1.24.tar.xz 1a4eb36ca65cc3b1b936566d677a9786e13c11cd5806e951ac55f3f5ce3984af
mesa-26.2.6.tar.xz https://archive.mesa3d.org/mesa-26.2.6.tar.xz b9436b3e1a8be76fbd4823dc884f90596ab7c6ac5e1867a305e66ffccfb31a92
libXau-1.0.12.tar.xz https://www.x.org/releases/individual/lib/libXau-1.0.12.tar.xz 74d0e4dfa3d39ad8939e99bda37f5967aba528211076828464d2777d477fc0fb
libXdmcp-1.1.5.tar.xz https://www.x.org/releases/individual/lib/libXdmcp-1.1.5.tar.xz d8a5222828c3adab70adf69a5583f1d32eb5ece04304f7f8392b6a353aa2228c
libfontenc-1.1.10.tar.xz https://www.x.org/releases/individual/lib/libfontenc-1.1.10.tar.xz daa186a49e3cc2b6fc585ca09971351e6f010f618abc6a164eda82e42e4aa4d6
libXfont2-2.0.10.tar.xz https://www.x.org/releases/individual/lib/libXfont2-2.0.10.tar.xz cef1f4ad9cd69f439bb1ac484bdc8f9d7f8e70215b92d8ca86b96e31513e5f9c
libxkbfile-1.2.0.tar.xz https://www.x.org/releases/individual/lib/libxkbfile-1.2.0.tar.xz 7f71884e5faf56fb0e823f3848599cf9b5a9afce51c90982baeb64f635233ebf
libxshmfence-1.3.3.tar.xz https://www.x.org/releases/individual/lib/libxshmfence-1.3.3.tar.xz d4a4df096aba96fea02c029ee3a44e11a47eb7f7213c1a729be83e85ec3fde10
libmd-1.1.0.tar.xz https://libbsd.freedesktop.org/releases/libmd-1.1.0.tar.xz 1bd6aa42275313af3141c7cf2e5b964e8b1fd488025caf2f971f43b00776b332
xkbcomp-1.5.0.tar.xz https://www.x.org/releases/individual/app/xkbcomp-1.5.0.tar.xz 2ac31f26600776db6d9cd79b3fcd272263faebac7eb85fb2f33c7141b8486060
xkeyboard-config-2.48.tar.xz https://www.x.org/releases/individual/data/xkeyboard-config/xkeyboard-config-2.48.tar.xz b77041324f0109f77161ee43743fe04baa485866af8460d31e476ad3f7648fd5
SOURCES

export PKG_CONFIG_PATH=$DEPS/lib/pkgconfig:$DEPS/share/pkgconfig
JOBS=$(nproc)

# A step of the build, its output kept and shown only if it fails.
quiet() {
    if ! "$@" >"$WORK/step.log" 2>&1; then
        tail -40 "$WORK/step.log" >&2
        echo "failed: $*" >&2
        exit 1
    fi
}

# A library Alpine has no static archive of, from WORK/src/NAME, into DEPS: by meson where it
# has a meson.build, by its configure otherwise, with ARGS for either.
static_lib() {
    name=$1; shift
    cd "$WORK/src/$name"
    if [ -f meson.build ]; then
        quiet meson setup build --prefix="$DEPS" --libdir=lib --buildtype=release \
            --default-library=static "$@"
        quiet ninja -C build -j "$JOBS" install
    else
        quiet ./configure --prefix="$DEPS" --enable-static --disable-shared "$@"
        quiet make -j "$JOBS" install
    fi
}
static_lib libmd-1.1.0
# Which Mesa's X11 platform, which dril is made with, requires, and the server links when it
# finds it.
static_lib libxshmfence-1.3.3
static_lib libXau-1.0.12
static_lib libXdmcp-1.1.5
static_lib libfontenc-1.1.10
# Fonts from files other than the built-in ones need none of FreeType's formats.
static_lib libXfont2-2.0.10 --disable-freetype --disable-devel-docs
static_lib libxkbfile-1.2.0

# Mesa's dril and glapi, and what they call of Mesa's util, as objects and archives of its
# build: dril is made only with an OpenGL that has DRI, softpipe being the smallest driver
# that has it, but nothing else of that OpenGL is built.
cd "$WORK/src/mesa-26.2.6"
quiet meson setup build --buildtype=release -Db_ndebug=true -Dauto_features=disabled \
    -Dgallium-drivers=softpipe -Dvulkan-drivers= -Dplatforms=x11 -Dglx=dri -Dglvnd=disabled \
    -Degl=disabled -Dgbm=disabled -Dgles1=disabled -Dgles2=disabled -Dllvm=disabled \
    -Dshader-cache=disabled -Dxmlconfig=disabled -Dzstd=disabled -Dzlib=disabled \
    -Dexpat=disabled -Dvalgrind=disabled -Dlibunwind=disabled -Dlmsensors=disabled \
    -Dvideo-codecs= -Dtools= -Dbuild-tests=false -Dxlib-lease=disabled -Dvulkan-layers=
MESA=$PWD/build
DRIL=src/gallium/targets/dril/libdril_dri.so.p/dril_target.c.o
ARCHIVES=
for archive in src/mesa/glapi/glapi/libglapi_bridge.a src/mesa/glapi/shared-glapi/libglapi.a \
    src/util/libmesa_util.a src/util/libmesa_util_simd.a src/util/libmesa_util_clflush.a \
    src/util/libmesa_util_clflushopt.a src/util/blake3/libblake3.a src/c11/impl/libmesa_util_c11.a; do
    # The ones this architecture's build has.
    if ninja -C build -t query "$archive" >/dev/null 2>&1; then
        ARCHIVES="$ARCHIVES $MESA/$archive"
    fi
done
# shellcheck disable=SC2086
quiet ninja -C build -j "$JOBS" "$DRIL" $(echo "$ARCHIVES" | sed "s|$MESA/||g")

# The GL the server links, and the DRI interface's header, by the pkg-config names its build
# asks for: `gl`, and `dri`, whose own requires libdrm, which a server with neither DRI2 nor
# DRI3 never calls.
GL=$WORK/gl
rm -rf "$GL"
mkdir -p "$GL/pkgconfig"
cc -O2 -c /build/xvfb-gl.c -o "$GL/xvfb-gl.o"
ar rcs "$GL/libxvfbgl.a" "$MESA/$DRIL" "$GL/xvfb-gl.o"
cat > "$GL/pkgconfig/gl.pc" <<PC
Name: gl
Description: Mesa's glapi entry points, with no GL behind them, and its dril
Version: 26.2.6
Cflags: -I$WORK/src/mesa-26.2.6/include
Libs: -Wl,--start-group $GL/libxvfbgl.a $ARCHIVES -Wl,--end-group -lpthread
PC
cat > "$GL/pkgconfig/dri.pc" <<PC
dridriverdir=/usr/lib/dri

Name: dri
Description: the DRI interface's header, from Mesa
Version: 26.2.6
Cflags: -I$WORK/src/mesa-26.2.6/include
PC

# The server: Xvfb alone, every extension it can have but those that need a GPU or the
# system's services. Its keymaps' directory and its fonts are the system's by default, and
# display names its own. xkbcomp's directory is `.`, which the server takes as it is and runs
# `./xkbcomp` with, and it never changes its directory: display starts it in the screen's own
# directory, with xkbcomp there. A fixed directory would be one link that every display on the
# machine shared, and that a display run by a user other than root might not be able to write.
cd "$WORK/src/xorg-server-21.1.24"
for patch in /build/patches/xserver/*.patch; do
    patch -p1 -s <"$patch"
done
# libmd it finds by the compiler's search path, not pkg-config: LIBRARY_PATH, and its header's
# directory.
quiet env PKG_CONFIG_PATH="$GL/pkgconfig:$PKG_CONFIG_PATH" LIBRARY_PATH="$DEPS/lib" \
    meson setup build --buildtype=release --default-library=static -Dprefer_static=true \
    "-Dc_args=-DGLX_DRIVER_BUILTIN -I$DEPS/include" -Dc_link_args=-static \
    -Dxorg=false -Dxephyr=false -Dxnest=false -Dxwin=false -Dxvfb=true \
    -Dglx=true -Dglamor=false -Ddri1=false -Ddri2=false -Ddri3=false \
    -Dudev=false -Dudev_kms=false -Dsystemd_logind=false -Dsecure-rpc=false \
    -Dxdmcp=false -Dxdm-auth-1=false -Dsha1=libmd \
    -Dxkb_dir=/usr/share/X11/xkb -Dxkb_bin_dir=. -Dxkb_output_dir=/tmp \
    -Ddefault_font_path=built-ins -Ddocs=false -Ddevel-docs=false
quiet ninja -C build -j "$JOBS" hw/vfb/Xvfb
cp build/hw/vfb/Xvfb "$OUT/Xvfb"

cd "$WORK/src/xkbcomp-1.5.0"
quiet meson setup build --buildtype=release -Dprefer_static=true -Dc_link_args=-static
quiet ninja -C build -j "$JOBS" xkbcomp
cp build/xkbcomp "$OUT/xkbcomp"

cd "$WORK/src/xkeyboard-config-2.48"
quiet meson setup build --prefix="$WORK/xkbdata" -Dnls=false
quiet ninja -C build install
# The tree as the server reads it, links followed: one would not survive every host the
# result is unpacked on.
xkb=$(find "$WORK/xkbdata/share" -maxdepth 3 -type f -path '*/rules/evdev' | head -1)
cp -RL "$(dirname "$(dirname "$xkb")")" "$OUT/xkb"

strip "$OUT/Xvfb" "$OUT/xkbcomp"
# Nothing of the image: neither binary has a program interpreter, so no library is loaded.
for program in "$OUT/Xvfb" "$OUT/xkbcomp"; do
    if readelf -l "$program" | grep -q INTERP; then
        echo "$program is not static" >&2
        exit 1
    fi
done

# The server starts with its own keymaps, xkbcomp and fonts and nothing else, and has GLX.
# Started in OUT, whose xkbcomp it runs: without a keymap, it would not start.
rm -f /tmp/.X9-lock /tmp/.X11-unix/X9
cd "$OUT"
./Xvfb :9 -nolisten tcp -xkbdir "$OUT/xkb" -fp built-ins +extension GLX >"$WORK/smoke.log" 2>&1 &
server=$!
for i in $(seq 50); do [ -e /tmp/.X11-unix/X9 ] && break; sleep 0.2; done
if ! DISPLAY=:9 xdpyinfo -queryExtensions | grep -q GLX; then
    cat "$WORK/smoke.log" >&2
    echo "the server did not start with GLX" >&2
    exit 1
fi
kill "$server"

# What an earlier build left, and nothing else of PREFIX.
rm -rf /xvfb/Xvfb /xvfb/xkbcomp /xvfb/xkb
cp -R "$OUT"/* /xvfb/
du -sh /xvfb/Xvfb /xvfb/xkbcomp /xvfb/xkb
EOF

# A build that fails partway leaves no record that PREFIX is current.
rm -f "$PREFIX/.virtx-tree"
echo "xvfb: in mirror.gcr.io/library/alpine:3.22"
# MSYS/Git Bash rewrites arguments that look like absolute paths; this stops it turning the
# container-side ones into Windows paths.
MSYS_NO_PATHCONV=1 docker run --rm \
    -v "$BUILD:/build" \
    -v "$PREFIX:/xvfb" \
    mirror.gcr.io/library/alpine:3.22 sh /build/build.sh
echo "$TREE" > "$PREFIX/.virtx-tree"
echo "xvfb built into $PREFIX"
