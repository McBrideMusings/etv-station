#!/usr/bin/env bash
# `auto` picks the Intel node whatever its number, and fails when there is none.
set -euo pipefail
script=$(cd "$(dirname "$0")/.." && pwd)/docker/vaapi-device.sh
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT

card() { mkdir -p "$t/sys/$1/device" "$t/dri"; echo "$2" >"$t/sys/$1/device/vendor"; touch "$t/dri/$1"; }
resolve() { VAAPI_SYSFS=$t/sys VAAPI_DRI=$t/dri ETV_VAAPI_DEVICE=$1 bash "$script"; }

card renderD128 0x10de
if resolve auto 2>/dev/null; then echo "FAIL: resolved with no Intel card" >&2; exit 1; fi
card renderD129 0x8086
[ "$(resolve auto)" = "$t/dri/renderD129" ] || { echo "FAIL: auto did not pick Intel" >&2; exit 1; }
[ "$(resolve /dev/dri/renderD7)" = /dev/dri/renderD7 ] || { echo "FAIL: a named node changed" >&2; exit 1; }
mkdir "$t/bin"
printf '#!/bin/sh\necho "driver=$LIBVA_DRIVER_NAME" >&2\n' >"$t/bin/ffmpeg"
chmod +x "$t/bin/ffmpeg"
seen=$(PATH=$t/bin:$PATH ETV_ACCEL=vaapi ETV_VAAPI_DRIVER=ihd LIBVA_DRIVER_NAME=wrong ETV_VAAPI_DEVICE=/dev/dri/renderD7 bash "$script" --check 2>&1 >/dev/null)
[ "$seen" = driver=iHD ] || { echo "FAIL: the check did not use the channels' driver ($seen)" >&2; exit 1; }
echo ok
