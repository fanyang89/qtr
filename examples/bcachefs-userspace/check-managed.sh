#!/usr/bin/env bash
# Exercise the public CLI with a private pool, without libvirt or a block device.
set -euo pipefail
qtr=$(realpath "${1:-target/debug/qtr}")
export QTR_STORAGE_BIN=$(realpath "${2:-target/qtr-storage/qtr-storage}")
scratch="${TMPDIR:-$HOME/tmp}/opencode"
mkdir -p "$scratch"
work=$(mktemp -d "$scratch/qtr-managed.XXXXXXXX")
export QTR_STORAGE_DIR="$work/state" QTR_STORAGE_RUN_DIR="$work/run"
unset QTR_STORAGE_GROUP
storage() { "$qtr" storage "$@"; }
cleanup() {
    for name in lab pair imported; do
        if [[ -e $QTR_STORAGE_DIR/$name/pool.json ]]; then
            storage pool stop "$name" || return 1
        fi
    done
    rm -rf -- "$work"
}
trap cleanup EXIT
storage pool create lab "$work/pool" --size 1G
storage pool list | grep -F "$work/pool"
qemu-img create -f qcow2 "$work/source" 8M
qemu-io -f qcow2 -c 'write -P 0x55 0 512' "$work/source"
storage volume create lab/root --size 8M --from "$work/source"
storage volume create lab/root_alt --size 16M
storage snapshot create lab/root clean
storage snapshot create lab/root_alt clean
storage snapshot list lab/root | grep -Fx $'clean\t8388608'
storage snapshot list lab/root_alt | grep -Fx $'clean\t16777216'
storage pool stop lab
storage snapshot rollback lab/root clean
storage volume list lab | grep -Fx $'lab/root\t8388608\tfalse'
if storage snapshot rollback lab/root missing; then
    echo "unexpected rollback to a nonexistent snapshot" >&2
    exit 1
fi
storage pool stop lab
"$(dirname "$QTR_STORAGE_BIN")/bcachefs" fsck -K -n -f "$work/pool"

a="$work/a"
b="$work/b"
for args in "" "--replicas 0" "--replicas 3"; do
    if storage pool create pair "$a" "$b" --size 1G $args; then
        exit 1
    fi
    [[ ! -e $a && ! -e $b ]]
done
storage pool create pair "$a" "$b" --size 1G --replicas 2
storage pool list | grep -F "$a,$b"
storage volume create pair/root --size 8M --from "$work/source"
if "$QTR_STORAGE_BIN" --pool "$b" list 2>"$work/lock-error"; then
    exit 1
fi
grep -F 'pool in use' "$work/lock-error"
storage pool stop pair
"$(dirname "$QTR_STORAGE_BIN")/bcachefs" show-super "$a" >"$work/super"
for field in data_replicas metadata_replicas; do
    grep -E "^[[:space:]]*$field:[[:space:]]+2$" "$work/super"
done
storage pool register imported "$b" "$a"
storage volume list imported | grep -Fx $'imported/root\t8388608\tfalse'
storage pool stop imported
"$(dirname "$QTR_STORAGE_BIN")/bcachefs" fsck -K -n -f "$a" "$b"
