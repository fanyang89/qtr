#!/usr/bin/env bash
set -euo pipefail

root=$(realpath -m "$1")
case "$2" in
    release) out=$root; debug_flag=--disable-debug ;;
    debug) out=$root/debug; debug_flag=--enable-debug ;;
    *) echo "Unknown SPDK build mode: $2" >&2; exit 1 ;;
esac
mkdir -p "$root/cache" "$out"
if [[ $2 == debug ]]; then
    # Keep the paths recorded in DWARF available for source-level debugging.
    work="$out/source"
    rm -rf "$work"
    mkdir "$work"
else
    work=$(mktemp -d "$out/build.XXXXXXXX")
    trap 'rm -rf "$work"' EXIT
fi

fetch() {
    local url=$1 digest=$2 archive=$3
    if [[ ! -f $archive ]]; then
        curl -fsSL --retry 3 "$url" -o "$work/download"
        echo "$digest  $work/download" | sha256sum -c -
        mv "$work/download" "$archive"
    else
        echo "$digest  $archive" | sha256sum -c -
    fi
}

extract() {
    local repo=$1 rev=$2 digest=$3 dest=$4
    local archive="$root/cache/${repo##*/}-${digest:0:12}.tar.gz"
    fetch "https://codeload.github.com/$repo/tar.gz/$rev" "$digest" "$archive"
    mkdir -p "$dest"
    tar -xzf "$archive" --strip-components=1 -C "$dest"
}

# SPDK v26.09 and the gitlinks from that release.
spdk_rev=0bbb7fe4dccfb31e8d446da8822360704949d1e9
extract spdk/spdk "$spdk_rev" \
    d05288ebe5228c9044c4b2b70fc5c394e4aa9cf0599707cc2050e2d8ea581681 "$work"
extract spdk/dpdk 37a1a9b926b4678141931f2f22e7a877b5b565c2 \
    6b4ba309717c8ebcfb0c56922ce24ffb12227632decdd2c2f05a0279a6bf5b96 "$work/dpdk"
extract intel/isa-l 7c3479e0a9dac17f448603ec1ad64c7c625f530c \
    591b0d3e6a679286493fd01eaae7d6de922cbdcf6c02d4ebe6f1a8ef53600f6f "$work/isa-l"

# genrpc.py imports tabulate even when generating only C headers.
if ! python3 -c 'import tabulate' 2>/dev/null; then
    wheel=tabulate-0.9.0-py3-none-any.whl
    fetch "https://files.pythonhosted.org/packages/40/44/4a5f08c96eb108af5cb50b41f76142f0afa346dfa99d5296fe7202a11854/$wheel" \
        024ca478df22e9340661486f85298cff5f6dcdba14f3813e8830015b9ed1948f "$root/cache/$wheel"
    export PYTHONPATH="$root/cache/$wheel${PYTHONPATH:+:$PYTHONPATH}"
fi

cd "$work"
# Keep upstream version probes from discovering qtr's parent checkout.
export GIT_CEILING_DIRECTORIES="$out"
./configure "$debug_flag" --with-vhost --without-nvme-cuse --without-fsdev \
    --without-virtio --without-isal-crypto --disable-tests \
    --disable-unit-tests --disable-examples --disable-apps
args=(-j"$JOBS" SPDK_GIT_COMMIT="${spdk_rev:0:12}")
make "${args[@]}"
make -C app/vhost "${args[@]}"
install -m755 build/bin/vhost "$out/vhost"
install -Dm755 scripts/rpc.py "$out/scripts/rpc.py"
mkdir -p "$out/python"
cp -R python/spdk "$out/python/"
