#!/usr/bin/env bash
# Print the render node for ETV_VAAPI_DEVICE; `auto` is the Intel GPU's.
# Render node numbers swap between host boots, so a number cannot name a card.
# With --check, also prove ffmpeg can open the node.
set -euo pipefail

sysfs=${VAAPI_SYSFS:-/sys/class/drm}
dri=${VAAPI_DRI:-/dev/dri}
device=${ETV_VAAPI_DEVICE:-}

if [ "$device" = auto ]; then
    device=
    for node in "$dri"/renderD*; do
        vendor=$sysfs/${node##*/}/device/vendor
        if [ -e "$node" ] && [ -r "$vendor" ] && [ "$(cat "$vendor")" = 0x8086 ]; then
            device=$node
            break
        fi
    done
    if [ -z "$device" ]; then
        echo "ETV_VAAPI_DEVICE=auto: no Intel render node in $dri (map all of /dev/dri)" >&2
        exit 1
    fi
fi

if [ "${1:-}" = --check ] && [ "${ETV_ACCEL:-}" = vaapi ]; then
    # Channels run ffmpeg with LIBVA_DRIVER_NAME set from ETV_VAAPI_DRIVER, so the check does too.
    case ${ETV_VAAPI_DRIVER:-} in
        ihd | iHD | Ihd) export LIBVA_DRIVER_NAME=iHD ;;
        i965 | I965) export LIBVA_DRIVER_NAME=i965 ;;
        radeonsi | RadeonSI) export LIBVA_DRIVER_NAME=radeonsi ;;
    esac
    ffmpeg -hide_banner -loglevel error -init_hw_device "vaapi=va:$device" \
        -f lavfi -i nullsrc=s=64x64 -frames:v 1 -f null - >&2 \
        || { echo "VAAPI cannot open $device" >&2; exit 1; }
fi

printf '%s\n' "$device"
