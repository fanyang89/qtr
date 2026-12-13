#!/usr/bin/env bash
# Build the userspace engine separately from qtr's stable Rust dependency graph.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
command -v protoc >/dev/null || { echo "Install protoc to build the storage gRPC API" >&2; exit 1; }
out=$(realpath -m "${1:-target/qtr-storage}")
mkdir -p "$out"
if [[ $# -ge 2 ]]; then
    archive=$(realpath "$2")
else
    archive="$out/bcachefs-tools-vendored-1.40.1.tar.zst"
    if [[ ! -f $archive ]]; then
        curl -fsSL https://evilpiepirate.org/bcachefs-tools/bcachefs-tools-vendored-1.40.1.tar.zst -o "$archive.partial"
        mv "$archive.partial" "$archive"
    fi
fi
echo "76ce816d95d806509adacc5d088dc0d03cf6ffcb8462eaaa70e97194c01ab914  $archive" | sha256sum -c -
work="$out/upstream-1.40.1"
cargo vendor --versioned-dirs --locked --respect-source-config --manifest-path "$here/Cargo.toml" \
    "$out/adapter-deps" >/dev/null
mkdir -p "$work"
cd "$work"
tar --zstd -xf "$archive" --strip-components=1
mkdir -p src/bin qtr-nbd
cp -r "$here/nbd/Cargo.toml" "$here/nbd/src" qtr-nbd/
mkdir -p control
cp -r "$here/control"/{Cargo.toml,build.rs,src,storage.proto} control/
cp -r "$out"/adapter-deps/* vendor/
cp -r "$here/volume" src/bin/
cp "$here/main.rs" src/bin/qtr-storage.rs
cp "$here/../examples/bcachefs-userspace/probe.rs" src/bin/qtr-probe.rs
printf '\n[dependencies.qtr-nbd]\npath = "qtr-nbd"\n[dependencies.qtr-control]\npath = "control"\n[dependencies.signal-hook]\nversion = "0.3"\n' >> Cargo.toml
export CARGO_TARGET_DIR="$out/target"
CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_PROFILE_RELEASE_OPT_LEVEL=1 \
    cargo build --offline --release --quiet --bin bcachefs --bin qtr-storage --bin qtr-probe
for bin in bcachefs qtr-storage qtr-probe; do
    install -m755 "$CARGO_TARGET_DIR/release/$bin" "$out/$bin"
done
