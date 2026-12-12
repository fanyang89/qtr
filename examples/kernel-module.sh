#!/bin/sh
# Require dummy to be loadable, not built in or already loaded.
test ! -d /sys/module/dummy || exit 125
case "$(modinfo -F vermagic dummy)" in
    "$(uname -r) "*) ;;
    *) exit 125 ;;
esac
modprobe dummy || exit 125
test -d /sys/module/dummy || exit 42
modprobe -r dummy || exit 125
test ! -d /sys/module/dummy || exit 42
