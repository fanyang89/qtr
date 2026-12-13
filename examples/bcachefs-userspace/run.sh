#!/usr/bin/env bash
# Disposable userspace probe. No mounts, privileges, or real devices.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
scratch="${TMPDIR:-$HOME/tmp}/opencode"
mkdir -p "$scratch"
work=$(mktemp -d "$scratch/qtr-bcachefs.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
bin="$work/bin"
bash "$here/../../storage/build.sh" "$bin" "$@"
for action in write crash; do
    mkdir "$work/$action"
    cd "$work/$action"
    truncate -s 1G probe.img
    timeout 60 "$bin/bcachefs" format --quiet --block_size=4k probe.img
    status=0
    timeout 60 "$bin/qtr-probe" "$action" || status=$?
    if [[ $action == crash ]]; then
        [[ $status == 77 ]]
    else
        [[ $status == 0 ]]
    fi
    timeout 60 "$bin/qtr-probe" read
    timeout 60 "$bin/bcachefs" fsck -K -n -f probe.img
    echo "$action: reopen and userspace fsck passed"
done

mkdir "$work/nbd"
cd "$work/nbd"
if [[ -n ${QTR_NBD_GUEST_KERNEL:-} ]]; then
    rustc --edition 2024 --target x86_64-unknown-linux-musl -O "$here/guest.rs" -o init
    echo init | cpio --quiet -o -H newc > initramfs.cpio
fi
timeout 120 python3 "$here/check-nbd.py" "$bin/qtr-storage"
timeout 60 "$bin/bcachefs" fsck -K -n -f probe.img
echo "NBD: QEMU write, flush, reconnect, reopen and userspace fsck passed"
