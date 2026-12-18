#!/bin/sh
# Build the guest kernel, as `libkrunfw`, into `build/krunfw/`.
#
# **Built here rather than installed**, on every host: libkrunfw ships no DLL for
# Windows, and a release or a bottle is whatever the packager built rather than the tag
# pinned below.
#
# **Patched** with `3rdparty/_patches/libkrunfw/`, applied to the clone of the tag. A
# kernel is the tag, the kernel commit below and those patches: any of them changing builds
# it again from a new tree.
#
# **Not below v5.6.2.** Before it, the x86_64 config had `CONFIG_MTRR` off, and
# `CONFIG_X86_PAT` is `def_bool y` with `depends on MTRR`, so PAT went with it. A guest
# without PAT has no way to spell write-combining -- every `ioremap_wc` a driver asks for
# is handed back UC-. Nothing reports an error; it is only slower. On the GPU path that
# is the difference between writing a model's weights into a resizable BAR at 180 MB/s
# and at 5, measured here on one 900 MiB model: 5.0s against 178. It went out in
# libkrunfw's `d28d263` and came back in `529fbc0`, first released in v5.6.2.
#
# aarch64 has neither register set: memory types there come from the page tables' MAIR,
# and write-combining works without any of this.
#
#     3rdparty/_scripts/build-libkrunfw.sh        # build unless build/krunfw has this kernel
#     LIBKRUNFW_REBUILD=1 3rdparty/_scripts/...   # build again over what is there
#     LIBKRUNFW_CHECK=1 3rdparty/_scripts/...     # build nothing; fail unless it has this kernel
#
# # Where the kernel is built
#
# It is a Linux kernel, so it takes a Linux toolchain -- `make`, `flex`, `bison`,
# `libelf`, and for Windows a MinGW-w64 cross-compiler to wrap `vmlinux` in a DLL. What
# provides that depends on the host:
#
# * **Linux** builds it directly, in a throwaway `ubuntu:24.04` container, so that the
#   toolchain is the same one Windows gets rather than whatever the distribution has.
# * **Windows** has no such toolchain at all and builds in the same container. libkrunfw
#   ships no DLL, so there is nothing to install instead.
# * **macOS** splits it: the output is a `.dylib` that has to be linked on macOS, while
#   the kernel inside it has to be built on Linux. The same container builds the kernel
#   as far as `kernel.c`, the C bundle libkrunfw wraps it in, and the host links that.
#   This is what libkrunfw's own `krunvm` path does, with the container in place of the
#   microVM; its native macOS build needs a case-sensitive volume and GNU tools besides.
#
# In the container the kernel tree lives in a named volume, not in the bind-mounted
# `build/`. Docker Desktop shares host directories over VirtioFS, and untarring a kernel
# there fails intermittently -- tar sees directories change inode under it ("Directory
# renamed before its status could be extracted") or fails to replace a symlink
# ("Operation not supported"). Only the results cross the bind mount: the library into
# `build/krunfw/`, and on macOS `kernel.c` back into the clone, for the host to link.
# The volume persists, so a rebuild is incremental; `docker volume rm` it to start over.
set -eu

# Pinned for the same reason the submodules are: the kernel config and the ABI version
# have to match what libkrun expects (KRUNFW_NAME, ABI 6).
LIBKRUNFW_TAG="${LIBKRUNFW_TAG:-v6.0.0}"
# The kernel's source, a commit of libkrun/linux. The tag's Makefile fetches the head of a
# branch (`libkrunfw-linux-7.3.x`), which moves, so the tag alone does not name a kernel;
# this is the head that branch had when the tag was cut, given to make in place of the
# branch's tarball. Upstream tags such a commit (`v5.6.4-6.12.115` for 6.12) only later, and
# until then a force-push to the branch can take this one from GitHub's archives.
LIBKRUNFW_KERNEL="${LIBKRUNFW_KERNEL:-68236f25ff94d308744506a41071f9e5bea49e88}"
KERNEL_REMOTE="https://github.com/libkrun/linux/archive/$LIBKRUNFW_KERNEL.tar.gz"
KERNEL_TARBALL="tarballs/linux-$LIBKRUNFW_KERNEL.tar.gz"
KERNEL_SOURCES="linux-$LIBKRUNFW_KERNEL"
IMAGE="${LIBKRUNFW_IMAGE:-ubuntu:24.04}"

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
BUILD="$ROOT/build/libkrunfw-build"
PREFIX="$ROOT/build/krunfw"
PATCHES="$ROOT/3rdparty/_patches/libkrunfw"

# What a kernel is built from: the tag, the kernel commit and the patches, which `.virtx-tree`
# records in the clone and the container's copy of it, and `.virtx-tree-$TARGET` beside each
# target's library.
TREE="$LIBKRUNFW_TAG $LIBKRUNFW_KERNEL $(cat "$PATCHES"/*.patch 2>/dev/null | cksum | cut -d' ' -f1)"

case "$(uname -s)" in
    Linux) HOST=linux ;;
    Darwin) HOST=macos ;;
    MINGW* | MSYS* | CYGWIN*) HOST=windows ;;
    *) echo "unsupported host: $(uname -s)" >&2 && exit 1 ;;
esac

# What to build for: this host, unless `LIBKRUNFW_TARGET` names another. That is how one
# Linux machine builds for the two hosts that cannot run the container themselves --
# GitHub's macOS runners have no Docker, and its Windows runners run Windows containers:
#
#     LIBKRUNFW_TARGET=windows  on Linux: libkrunfw.dll, cross-compiled with MinGW-w64
#     LIBKRUNFW_TARGET=macos    on Linux: build/krunfw/kernel.c only, for a Mac to link
#     LIBKRUNFW_KERNEL_C=<path> on macOS: link that kernel.c, with no container at all
#
# The guest kernel is the container's architecture, so a macOS kernel.c comes from an
# arm64 Linux machine.
TARGET="${LIBKRUNFW_TARGET:-$HOST}"

# The kernel tree's volume. Windows' has one of its own: its kernel is configured from
# another file (`config-libkrunfw-windows_x86_64`), and the Makefile copies a config in only
# when it unpacks a tree -- so a tree shared with the Linux build would keep the Linux one.
# macOS and Linux share, since on one architecture they build the same kernel.
case "$TARGET" in
    windows) VOLUME="${LIBKRUNFW_VOLUME:-virtx-uvm-libkrunfw-windows}" ;;
    *) VOLUME="${LIBKRUNFW_VOLUME:-virtx-uvm-libkrunfw}" ;;
esac

# What the library is called. The Linux name carries the ABI version (`libkrunfw.so.6`,
# renamed so below), so it is matched rather than named.
case "$TARGET" in
    linux) PATTERN="libkrunfw.so.*" ;;
    macos) if [ "$HOST" = macos ]; then PATTERN="libkrunfw.*.dylib"; else PATTERN="kernel.c"; fi ;;
    windows) PATTERN="libkrunfw.dll" ;;
    *) echo "unsupported LIBKRUNFW_TARGET: $TARGET (linux, macos or windows)" >&2 && exit 1 ;;
esac

# A target's library is kept while its own record names this tree: one Linux machine builds
# several targets into `build/krunfw`, each from a tree of its own time.
RECORD="$PREFIX/.virtx-tree-$TARGET"
# shellcheck disable=SC2086
if [ -n "$(find "$PREFIX" -maxdepth 1 -name "$PATTERN" 2>/dev/null)" ] \
    && [ "$(cat "$RECORD" 2>/dev/null)" = "$TREE" ]; then
    CURRENT=1
fi
if [ -n "${LIBKRUNFW_CHECK:-}" ]; then
    if [ -n "${CURRENT:-}" ]; then exit 0; else exit 1; fi
fi
if [ -z "${LIBKRUNFW_REBUILD:-}" ] && [ -n "${CURRENT:-}" ]; then
    echo "libkrunfw already built in $PREFIX (LIBKRUNFW_REBUILD=1 to build it again)"
    exit 0
fi

mkdir -p "$BUILD" "$PREFIX"
rm -f "$RECORD"
# A library of another ABI would stay beside the new one under a name of its own.
find "$PREFIX" -maxdepth 1 -name "$PATTERN" -exec rm -f {} +

# A tree from another tag, kernel commit or patches is cloned again rather than moved: the
# Makefile unpacks the kernel and copies the config in once, so an old tree would keep the old
# kernel.
if [ "$(cat "$BUILD/libkrunfw/.virtx-tree" 2>/dev/null)" != "$TREE" ]; then
    rm -rf "$BUILD/libkrunfw"
    # LF on every host: Git for Windows checks out CRLF by default, which no patch applies to.
    git clone -c core.autocrlf=false --depth 1 --branch "$LIBKRUNFW_TAG" \
        https://github.com/libkrun/libkrunfw.git "$BUILD/libkrunfw"
    for patch in "$PATCHES"/*.patch; do
        [ -e "$patch" ] || continue
        git -C "$BUILD/libkrunfw" apply "$patch"
    done
    echo "$TREE" > "$BUILD/libkrunfw/.virtx-tree"
fi

build_in_container() {
    command -v docker >/dev/null 2>&1 || { echo "missing docker" >&2; exit 1; }
    os=$(docker info --format '{{.OSType}}') || { echo "cannot reach docker; is its daemon running?" >&2; exit 1; }
    if [ "$os" != "linux" ]; then
        echo "docker is in Windows container mode; switch it to Linux containers" >&2
        exit 1
    fi

    # Written out rather than passed to `docker run sh -c`, so that the quoting survives
    # a Windows command line intact.
    cat > "$BUILD/build.sh" <<'EOF'
set -eux
export DEBIAN_FRONTEND=noninteractive
apt-get update
apt-get install -y --no-install-recommends \
    build-essential flex bison bc libelf-dev libssl-dev \
    python3 python3-pyelftools git curl ca-certificates xz-utils \
    patch rsync cpio zstd kmod ${EXTRA_PACKAGES:-}

# The clone is copied into the volume once per tree, for the same reason the host one is
# cloned again: an old tree would keep the old kernel. Anything a build left in the host
# clone -- a kernel tree from before the volume, a `kernel.c` -- stays behind.
SRC=/work/libkrunfw
if [ "$(cat "$SRC/.virtx-tree" 2>/dev/null)" != "$(cat /build/libkrunfw/.virtx-tree)" ]; then
    rm -rf "$SRC"
    mkdir -p "$SRC"
    tar -C /build/libkrunfw --exclude='./linux-*' --exclude='./kernel.c' \
        --exclude='./libkrunfw*' -cf - . | tar -C "$SRC" -xf -
fi

cd "$SRC"
# The tree is shared by the targets one tag, kernel commit and patches build, so a library
# another target linked here would be copied out with this one's.
rm -f libkrunfw*
# The kernel's source is fetched here, since make's own rule tries once and saves an error's
# body as the tarball, which the volume keeps and the next build fails on. `--retry-all-errors`
# retries a download cut short too. Without `-f` it leaves a 404 alone, and `gzip -t` fails on
# the body that came with it.
if ! gzip -t "$KERNEL_TARBALL" 2>/dev/null; then
    mkdir -p tarballs
    curl -SL --no-progress-meter --retry 8 --retry-all-errors --connect-timeout 30 \
        --speed-limit 1024 --speed-time 60 -w 'HTTP %{http_code}\n' \
        -o "$KERNEL_TARBALL" "$KERNEL_REMOTE"
    gzip -t "$KERNEL_TARBALL"
fi
# bin2cbundle.py needs pyelftools; the kernel build needs the rest.
make KERNEL_REMOTE="$KERNEL_REMOTE" KERNEL_TARBALL="$KERNEL_TARBALL" \
    KERNEL_SOURCES="$KERNEL_SOURCES" ${MAKE_ARGS:-} -j"$(nproc)"
cp -v libkrunfw* /out/ 2>/dev/null || true
if [ -n "${COPY_BACK:-}" ]; then
    cp -v $COPY_BACK /build/libkrunfw/
fi
EOF

    # MSYS/Git Bash rewrites arguments that look like absolute paths; the leading `//`
    # is what stops it turning the container-side ones into Windows paths.
    MSYS_NO_PATHCONV=1 docker run --rm \
        -e EXTRA_PACKAGES="${EXTRA_PACKAGES:-}" \
        -e KERNEL_REMOTE="$KERNEL_REMOTE" \
        -e KERNEL_TARBALL="$KERNEL_TARBALL" \
        -e KERNEL_SOURCES="$KERNEL_SOURCES" \
        -e MAKE_ARGS="${MAKE_ARGS:-}" \
        -e COPY_BACK="${COPY_BACK:-}" \
        -v "$BUILD:/build" \
        -v "$PREFIX:/out" \
        -v "$VOLUME:/work" \
        "$IMAGE" sh /build/build.sh
}

case "$TARGET" in
    windows)
        EXTRA_PACKAGES="mingw-w64" MAKE_ARGS="OS=Windows" build_in_container
        ;;
    linux)
        build_in_container
        # Kept under its soname, not the name make gives it. libkrun opens
        # `libkrunfw.so.6` by that name -- found beside the binary through its
        # `$ORIGIN` runpath -- and no `make install` runs here to add the link from
        # it to `libkrunfw.so.6.0.0`. Renamed rather than linked, so that
        # everything downstream copies one file under the one name that works.
        for lib in "$PREFIX"/libkrunfw.so.*.*.*; do
            [ -e "$lib" ] || continue
            mv -f "$lib" "$PREFIX/libkrunfw.so.$(basename "$lib" | cut -d. -f3)"
        done
        ;;
    macos)
        if [ -n "${LIBKRUNFW_KERNEL_C:-}" ]; then
            cp -v "$LIBKRUNFW_KERNEL_C" "$BUILD/libkrunfw/kernel.c"
        else
            MAKE_ARGS="kernel.c" COPY_BACK="kernel.c" build_in_container
        fi
        if [ "$HOST" = macos ]; then
            (cd "$BUILD/libkrunfw" && make)
            cp -v "$BUILD/libkrunfw"/libkrunfw.*.dylib "$PREFIX/"
        else
            cp -v "$BUILD/libkrunfw/kernel.c" "$PREFIX/kernel.c"
        fi
        ;;
esac

echo "$TREE" > "$RECORD"
echo "built libkrunfw ($LIBKRUNFW_TAG, kernel $LIBKRUNFW_KERNEL) into $PREFIX"
