#!/usr/bin/env bash
set -euo pipefail

out=$(realpath "${1:-${CARGO_TARGET_DIR:-target}/qtr-spdk}")
run=$(mktemp -d "$out/test.XXXXXXXX")
cleanup() {
    if [[ -n ${pid:-} ]]; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" || true
    fi
    rm -rf "$run"
}
trap cleanup EXIT

cpu=$(python3 -c 'import os; print(min(os.sched_getaffinity(0)))')
"$out/vhost" --no-pci --no-huge -s 1024 -m "[$cpu]" --num-trace-entries 0 \
    -S "$run" -r "$run/rpc.sock" &
pid=$!
rpc=("$out/scripts/rpc.py" -s "$run/rpc.sock" -t 10)
"${rpc[@]}" -r 25 bdev_malloc_create 32 512 -b TestDisk
"${rpc[@]}" vhost_create_blk_controller data.sock TestDisk
test -S "$run/data.sock"
"${rpc[@]}" vhost_get_controllers
"${rpc[@]}" vhost_delete_controller data.sock
"${rpc[@]}" bdev_malloc_delete TestDisk
kill "$pid"
wait "$pid"
unset pid
