#!/bin/sh
# Check compatibility with the kernel-smtx memcg reaper interface.
cd /sys/kernel/mm/memcg_reaper || exit 125
test -f reap && test -f verbose || exit 125
test -f scan_interval || exit 42
cat scan_interval || exit 125
