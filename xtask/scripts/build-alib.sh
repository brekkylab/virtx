#!/bin/sh
# Build what every machine gets at `/alib`, the guest's half of a sandbox's GPU -- the Vulkan
# loader and Mesa's venus driver -- into PREFIX, which `cargo xtask build alib` names as
# `alib/` in virtx's cache, where a server about to boot, `install` and `archive` take it from.
#
#     xtask/scripts/build-alib.sh PREFIX
#
# The two libraries are loaded into the guest's own programs, so each has to be built against
# the C library of the program that loads it: once in Alpine for musl and once in
# manylinux_2_28 for glibc, glibc at 2.28 so an image as old as that loads it. Each is built in
# a container of that image for this host's architecture, docker's, as the guest kernel's is in
# build-libkrunfw.sh, under `build/alib/<libc>/` of this repository. On x86_64 glibc is built
# once more in manylinux_2_28's i686 image, for the 32-bit programs an x86_64 guest runs:
# Wine's and Proton's 32-bit side, which a 32-bit Windows game's Direct3D reaches Vulkan
# through, and 32-bit Linux games. What lands in PREFIX/musl, PREFIX/glibc or PREFIX/glibc32 is
# what `/alib/musl`, `/alib/glibc` or `/alib/glibc32` holds, by the names the agent's
# `alib_env` (virtx-uvm-guest/src/main.rs) gives the guest:
#
#     libvulkan.so.1        the loader, which a Vulkan program links or opens
#     libvulkan_virtio.so   venus, which carries Vulkan to the host's GPU over virtio-gpu
#     virtio_icd.json       the loader's manifest for venus, naming it by file name
#
# Each needs nothing of the guest but its C library: libdrm is built here as a static archive
# and linked in, libgcc and libstdc++ are linked in too, and none of their symbols is exported.
# Venus presents to X11 through the image's own X libraries, which it does not link either: each
# of their functions it calls is a trampoline (Implib.so) that loads that library from the image
# on the first call, so a program that never presents never needs one, and a headless image
# runs venus as it would without. It is built with no shader cache, which would want more.
# Mesa is patched with 3rdparty/_patches/mesa, in order.
# Mesa is MIT-licensed, libdrm MIT, the loader Apache-2.0, and Implib.so MIT. Their tarballs are
# fetched into the build directory and checked against the sha256 pinned below.
set -eu

PREFIX="${1:?usage: build-alib.sh PREFIX}"
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
BUILD="$ROOT/build/alib"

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

# Mesa's patches, where the containers see them.
rm -rf "$BUILD/patches"
mkdir -p "$BUILD/patches/mesa"
cp "$ROOT"/3rdparty/_patches/mesa/*.patch "$BUILD/patches/mesa/"

# Written out rather than passed to `docker run sh -c`, so that the quoting survives a Windows
# command line intact.
cat > "$BUILD/build.sh" <<'EOF'
set -eu

WORK=/build/$LIBC
# What the libraries are built into, and what of it goes to /alib. The stage, where the
# pkg-config files are, is in the container's own filesystem: a host directory Docker Desktop
# shares in can have inode numbers past 32 bits, and the i686 image's pkg-config, built
# without large-file support, cannot stat a directory there and leaves it off its search path
# without a word, so Mesa would link the image's X libraries in place of the trampolines.
STAGE=/tmp/stage
OUT=$WORK/out
rm -rf "$WORK/src" "$WORK/x11" "$STAGE" "$OUT"
mkdir -p "$WORK/sources" "$WORK/src" "$STAGE" "$OUT"

# The X libraries are installed for their headers, and for the symbols Implib.so reads off them.
if [ "$LIBC" = musl ]; then
    apk add --no-cache \
        build-base linux-headers cmake ninja pkgconf xz curl \
        meson py3-mako py3-packaging py3-yaml \
        libxcb-dev libx11-dev libxshmfence-dev >/dev/null
    python=python3
else
    # manylinux: a gcc-toolset is already first on PATH, and cmake with it; a Python new enough
    # for Mesa's generators is under /opt/python, and meson comes from PyPI.
    python=/opt/python/cp312-cp312/bin/python3
    "$python" -m venv "$WORK/venv"
    "$WORK/venv/bin/pip" install --quiet --retries 10 meson ninja mako packaging pyyaml
    PATH=$WORK/venv/bin:$PATH
    dnf install -y -q patch libxcb-devel libX11-devel libxshmfence-devel >/dev/null
fi

# Each tarball, where it is fetched from, and its sha256. Mesa's venus is the guest's half of
# the host's virglrenderer: any release speaks to it, and the newest stable one knows the most
# of what the host's driver can do.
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
mesa-26.2.6.tar.xz https://archive.mesa3d.org/mesa-26.2.6.tar.xz b9436b3e1a8be76fbd4823dc884f90596ab7c6ac5e1867a305e66ffccfb31a92
libdrm-2.4.134.tar.xz https://dri.freedesktop.org/libdrm/libdrm-2.4.134.tar.xz ac5e74d157830eb8bee44c6a6bf3ad49774ef0dd2a72bdad74a8f20308b52a95
Vulkan-Headers-vulkan-sdk-1.4.363.0.tar.gz https://github.com/KhronosGroup/Vulkan-Headers/archive/refs/tags/vulkan-sdk-1.4.363.0.tar.gz 4a078be12bef21cfebc09d878b77a63cff9d68f899254a0b00d0e37ef73e7f7e
Vulkan-Loader-vulkan-sdk-1.4.363.0.tar.gz https://github.com/KhronosGroup/Vulkan-Loader/archive/refs/tags/vulkan-sdk-1.4.363.0.tar.gz 941eff558fc74f248745fb7df367640cf89a8457f216dae498a74ae14b6ba6f7
Implib.so-a3e167cf978a5b8a38ec0f710d8c4331e8dcdd9a.tar.gz https://github.com/yugr/Implib.so/archive/a3e167cf978a5b8a38ec0f710d8c4331e8dcdd9a.tar.gz c4fdcae8a6a7db45eb636e5b862be3da914e666d66a803944aedbeeefe0c70aa
SOURCES

export PKG_CONFIG_PATH=$STAGE/lib/pkgconfig
JOBS=$(nproc)
# What every shared library here links with: the compiler's own runtime in, and nothing a
# static archive brought exported.
LINK="-static-libgcc -static-libstdc++ -Wl,--exclude-libs,ALL"

cd "$WORK/src/libdrm-2.4.134"
meson setup build --prefix="$STAGE" --libdir=lib --buildtype=release \
    -Ddefault_library=static -Db_staticpic=true \
    -Dauto_features=disabled -Dtests=false -Dudev=false >/dev/null
ninja -C build -j "$JOBS" install >/dev/null

cd "$WORK/src/Vulkan-Headers-vulkan-sdk-1.4.363.0"
cmake -S . -B build -G Ninja -DCMAKE_INSTALL_PREFIX="$STAGE" >/dev/null
cmake --install build >/dev/null

# The X libraries venus's X11 presentation calls, each as a trampoline that loads it from the
# image on the first call to any of its functions (see the top of this script), all in one
# static archive. Mesa and the loader find them by pkg-config, so each one's .pc is the
# system's with its libraries swapped for that archive; x11's, for Xlib's headers, with none,
# since nothing here calls Xlib itself.
X11=$WORK/x11
mkdir -p "$X11" "$STAGE/lib/pkgconfig"
X11_LIBS="xcb:libxcb.so.1 x11-xcb:libX11-xcb.so.1 xcb-dri3:libxcb-dri3.so.0
    xcb-present:libxcb-present.so.0 xcb-randr:libxcb-randr.so.0 xcb-shm:libxcb-shm.so.0
    xcb-sync:libxcb-sync.so.1 xcb-xfixes:libxcb-xfixes.so.0 xshmfence:libxshmfence.so.1"
IMPLIB=$WORK/src/Implib.so-a3e167cf978a5b8a38ec0f710d8c4331e8dcdd9a
# Implib.so's i386 table ends in the COMDAT section of the PC thunk it shares between libraries,
# so every trampoline after it lands in that group too. The groups of the several libraries
# here share a name, and the linker keeps the first and drops the others, trampolines and all,
# leaving their functions undefined. Back to .text after it, until Implib.so does so itself.
printf '\n  .text\n' >>"$IMPLIB/arch/i386/table.S.tpl"
for pair in $X11_LIBS; do
    name=${pair%%:*} soname=${pair#*:}
    libdir=$(PKG_CONFIG_PATH= pkg-config --variable=libdir "$name")
    "$python" "$IMPLIB/implib-gen.py" \
        -q --target "$(uname -m)-linux-gnu" --outdir "$X11" "$libdir/$soname"
done
# Beside the trampolines, two things they cannot be:
#
# * libxcb-present's one data symbol, which venus passes to ask for the extension. libxcb knows
#   an extension by this object, so venus's own copy asks the X server for Present once more
#   than the library's would, and nothing else differs.
# * A wrapper for each of the X11 WSI's entry points, the only calls that reach an X library,
#   which Mesa is linked to call in their place (--wrap, below): it loads every library as the
#   trampolines would, so that one the image lacks makes presentation refused, where a
#   trampoline would abort.
{
    cat <<'C'
#include <dlfcn.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdio.h>
#include <xcb/xcb.h>
#include <xcb/xcbext.h>
#define VK_USE_PLATFORM_XCB_KHR
#define VK_USE_PLATFORM_XLIB_KHR
#include <vulkan/vulkan.h>

xcb_extension_t xcb_present_id = { "Present", 0 };

static const char *const libs[] = {
C
    for pair in $X11_LIBS; do printf '    "%s",\n' "${pair#*:}"; done
    cat <<'C'
};
static bool loaded;
static pthread_once_t once = PTHREAD_ONCE_INIT;

static void load(void)
{
    for (size_t i = 0; i < sizeof(libs) / sizeof(libs[0]); i++) {
        if (!dlopen(libs[i], RTLD_LAZY | RTLD_GLOBAL)) {
            fprintf(stderr, "venus: presenting to X11 needs %s, which this system cannot load: %s\n",
                    libs[i], dlerror());
            return;
        }
    }
    loaded = true;
}

static bool x11_loaded(void)
{
    pthread_once(&once, load);
    return loaded;
}

#define WRAP __attribute__((visibility("hidden")))

WRAP VkResult __real_wsi_CreateXcbSurfaceKHR(VkInstance, const VkXcbSurfaceCreateInfoKHR *,
                                             const VkAllocationCallbacks *, VkSurfaceKHR *);
WRAP VkResult __wrap_wsi_CreateXcbSurfaceKHR(VkInstance instance,
                                             const VkXcbSurfaceCreateInfoKHR *info,
                                             const VkAllocationCallbacks *alloc,
                                             VkSurfaceKHR *surface)
{
    if (!x11_loaded())
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    return __real_wsi_CreateXcbSurfaceKHR(instance, info, alloc, surface);
}

WRAP VkResult __real_wsi_CreateXlibSurfaceKHR(VkInstance, const VkXlibSurfaceCreateInfoKHR *,
                                              const VkAllocationCallbacks *, VkSurfaceKHR *);
WRAP VkResult __wrap_wsi_CreateXlibSurfaceKHR(VkInstance instance,
                                              const VkXlibSurfaceCreateInfoKHR *info,
                                              const VkAllocationCallbacks *alloc,
                                              VkSurfaceKHR *surface)
{
    if (!x11_loaded())
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    return __real_wsi_CreateXlibSurfaceKHR(instance, info, alloc, surface);
}

WRAP VkBool32 __real_wsi_GetPhysicalDeviceXcbPresentationSupportKHR(VkPhysicalDevice, uint32_t,
                                                                    xcb_connection_t *,
                                                                    xcb_visualid_t);
WRAP VkBool32 __wrap_wsi_GetPhysicalDeviceXcbPresentationSupportKHR(VkPhysicalDevice device,
                                                                    uint32_t queue_family,
                                                                    xcb_connection_t *conn,
                                                                    xcb_visualid_t visual)
{
    return x11_loaded() &&
           __real_wsi_GetPhysicalDeviceXcbPresentationSupportKHR(device, queue_family, conn,
                                                                 visual);
}

WRAP VkBool32 __real_wsi_GetPhysicalDeviceXlibPresentationSupportKHR(VkPhysicalDevice, uint32_t,
                                                                     Display *, VisualID);
WRAP VkBool32 __wrap_wsi_GetPhysicalDeviceXlibPresentationSupportKHR(VkPhysicalDevice device,
                                                                     uint32_t queue_family,
                                                                     Display *dpy,
                                                                     VisualID visual)
{
    return x11_loaded() &&
           __real_wsi_GetPhysicalDeviceXlibPresentationSupportKHR(device, queue_family, dpy,
                                                                  visual);
}
C
} >"$X11/alib-x11.c"
for src in "$X11"/*.tramp.S "$X11"/*.init.c "$X11/alib-x11.c"; do
    cc -c -fPIC -O2 -I"$STAGE/include" $(PKG_CONFIG_PATH= pkg-config --cflags xcb x11) "$src" \
        -o "$src.o"
done
ar rcs "$STAGE/lib/libalib-x11.a" "$X11"/*.o
for name in xcb x11-xcb xcb-dri3 xcb-present xcb-randr xcb-shm xcb-sync xcb-xfixes xshmfence x11; do
    if [ "$name" = x11 ]; then libs="Libs:"; else libs="Libs: -L$STAGE/lib -lalib-x11"; fi
    sed -e "s|^Libs:.*|$libs|" -e '/^Libs\.private:/d' -e '/^Requires\.private:/d' \
        "$(PKG_CONFIG_PATH= pkg-config --variable=pcfiledir "$name")/$name.pc" \
        >"$STAGE/lib/pkgconfig/$name.pc"
done

# The loader comes before the image's own on LD_LIBRARY_PATH, so it exports every window
# system's entry point a distribution's loader does: a program linked against one, GTK 4 for
# Wayland's, fails to start on any it lacks, whichever window system it runs on. None of them
# links anything; the X ones want X's headers, Wayland's none. It looks for drivers, layers and
# settings under /etc, as a distribution's does: left to itself it would look under the stage's
# etc/ first, a path of this build's that is /tmp/stage in the guest.
cd "$WORK/src/Vulkan-Loader-vulkan-sdk-1.4.363.0"
cmake -S . -B build -G Ninja -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_INSTALL_PREFIX="$STAGE" -DCMAKE_INSTALL_LIBDIR=lib -DSYSCONFDIR=/etc \
    -DCMAKE_PREFIX_PATH="$STAGE" \
    -DCMAKE_SHARED_LINKER_FLAGS="$LINK" \
    -DBUILD_WSI_XCB_SUPPORT=ON -DBUILD_WSI_XLIB_SUPPORT=ON -DBUILD_WSI_XLIB_XRANDR_SUPPORT=OFF \
    -DBUILD_WSI_WAYLAND_SUPPORT=ON -DBUILD_WSI_DIRECTFB_SUPPORT=OFF \
    -DBUILD_TESTS=OFF >/dev/null
cmake --build build -j "$JOBS" >/dev/null
cmake --install build >/dev/null

# The X11 WSI's entry points go through the wrappers beside the trampolines. Mesa's dispatch
# tables reference each from another object, which is what --wrap redirects, and a link
# without the wrappers fails on their __real_ references, so venus cannot be built without them.
WRAPPED="wsi_CreateXcbSurfaceKHR wsi_CreateXlibSurfaceKHR
    wsi_GetPhysicalDeviceXcbPresentationSupportKHR wsi_GetPhysicalDeviceXlibPresentationSupportKHR"
MESA_LINK=$LINK
for sym in $WRAPPED; do MESA_LINK="$MESA_LINK -Wl,--wrap=$sym"; done

cd "$WORK/src/mesa-26.2.6"
for patch in /build/patches/mesa/*.patch; do
    patch -p1 -s <"$patch"
done
meson setup build --prefix="$STAGE" --libdir=lib --buildtype=release -Db_ndebug=true \
    -Dauto_features=disabled \
    -Dvulkan-drivers=virtio -Dgallium-drivers= -Dplatforms=x11 -Dxlib-lease=disabled \
    -Dvulkan-layers= \
    -Dopengl=false -Dgles1=disabled -Dgles2=disabled -Degl=disabled -Dglx=disabled \
    -Dgbm=disabled -Dllvm=disabled -Dzlib=disabled -Dshader-cache=disabled \
    -Dvideo-codecs= -Dtools= -Dbuild-tests=false \
    -Dvulkan-icd-dir="$STAGE/icd" \
    -Dc_link_args="$MESA_LINK" -Dcpp_link_args="$MESA_LINK" >/dev/null
ninja -C build -j "$JOBS" install >/dev/null

# The real files under the names the guest uses: a link would not survive every host the
# result is unpacked on.
cp -L "$STAGE/lib/libvulkan.so.1" "$OUT/libvulkan.so.1"
cp -L "$STAGE/lib/libvulkan_virtio.so" "$OUT/libvulkan_virtio.so"
strip --strip-unneeded "$OUT/libvulkan.so.1" "$OUT/libvulkan_virtio.so"
# A bare file name, which the loader opens as the system does: from `LD_LIBRARY_PATH`, where
# this directory is, like the loader itself.
sed 's|"library_path": *"[^"]*"|"library_path": "libvulkan_virtio.so"|' \
    "$STAGE"/icd/virtio_icd*.json >"$OUT/virtio_icd.json"

# Nothing past the C library: anything else is a library an image may not have.
for lib in "$OUT"/*.so*; do
    needed=$(readelf -d "$lib" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p' |
        grep -vE '^(libc\.so|libc\.musl-|libm\.so|libdl\.so|libpthread\.so|librt\.so|ld-linux)' || true)
    if [ -n "$needed" ]; then
        echo "$lib needs $needed, which an image may not have" >&2
        exit 1
    fi
done

# Every window system's entry points, which a program linked against them looks up in this
# loader before it starts, whichever window system it then runs on.
exported=$(readelf --dyn-syms -W "$OUT/libvulkan.so.1" | awk '$7 != "UND" { sub(/@.*/, "", $8); print $8 }')
for platform in Xcb Xlib Wayland; do
    for sym in "vkCreate${platform}SurfaceKHR" "vkGetPhysicalDevice${platform}PresentationSupportKHR"; do
        if ! printf '%s\n' "$exported" | grep -qx "$sym"; then
            echo "$OUT/libvulkan.so.1 does not export $sym" >&2
            exit 1
        fi
    done
done

rm -rf "/alib/$LIBC"
mkdir -p "/alib/$LIBC"
cp "$OUT"/* "/alib/$LIBC/"
du -sh "/alib/$LIBC"/*
EOF

# Docker Hub's images through mirror.gcr.io, which has no rate limit for an anonymous pull.
LIBCS="musl glibc"
if [ "$ARCH" = x86_64 ]; then LIBCS="$LIBCS glibc32"; fi
for libc in $LIBCS; do
    platform=
    case "$libc" in
        musl) image=mirror.gcr.io/library/alpine:3.22 ;;
        glibc) image=quay.io/pypa/manylinux_2_28_$ARCH:2026.11.07-1 ;;
        # Its entry point runs what it is given under linux32, so that `uname -m` says i686,
        # as the build expects.
        glibc32) image=quay.io/pypa/manylinux_2_28_i686:2026.11.07-1 platform=--platform=linux/386 ;;
    esac
    echo "alib: $libc in $image"
    # MSYS/Git Bash rewrites arguments that look like absolute paths; this stops it turning
    # the container-side ones into Windows paths.
    # shellcheck disable=SC2086
    MSYS_NO_PATHCONV=1 docker run --rm $platform \
        -e LIBC="$libc" \
        -v "$BUILD:/build" \
        -v "$PREFIX:/alib" \
        "$image" sh /build/build.sh
done
echo "alib built into $PREFIX"
