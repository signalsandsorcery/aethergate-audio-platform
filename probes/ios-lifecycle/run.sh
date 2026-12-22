#!/bin/bash
# Usage: run.sh <booted iOS simulator UDID> <new output directory>
# Builds the probe into three apps and runs the lifecycle cases on the simulator's real audio unit:
#   LifecycleProbe       background audio mode: the scripted cases, then the background and another app's session
#   LifecycleProbePlain  no background mode: the app is suspended with a stream open
#   LifecycleProbeOther  the other app: takes the audio session for two seconds, plays nothing
set -eu
cd "$(dirname "$0")"
export DEVELOPER_DIR=${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}
device=${1:?Pass the booted iOS simulator UDID}
out=${2:?Pass a new output directory}
mkdir "$out"
xcrun simctl list devices available | grep -F "($device) (Booted)" >/dev/null
target=${CARGO_TARGET_DIR:-$PWD/target}
sdk=$(xcrun --sdk iphonesimulator --show-sdk-path)
nice -n 15 cargo +stable build --offline --release --target aarch64-apple-ios-sim
cc="xcrun --sdk iphonesimulator clang -target arm64-apple-ios18.2-simulator -isysroot $sdk -Wall -Werror"
audio='<key>UIBackgroundModes</key><array><string>audio</string></array>'
build() { # <folder name> <bundle id> <extra Info.plist keys>
    local app=$out/$1.app
    mkdir "$app"
    sed "s/BUNDLE/$2/; s|MODES|$3|" Info.plist > "$app/Info.plist"
    $cc -dynamiclib ../ios-output/hooks.c -framework AudioToolbox -install_name @rpath/hooks.dylib -o "$app/hooks.dylib"
    $cc -fobjc-arc main.m "$target/aarch64-apple-ios-sim/release/libios_lifecycle_probe.a" "$app/hooks.dylib" -rpath @executable_path \
        -framework UIKit -framework AVFAudio -framework AudioToolbox -o "$app/LifecycleProbe"
    xcrun simctl install "$device" "$app"
}
build LifecycleProbe org.aethergate.probe.lifecycle "$audio"
build LifecycleProbePlain org.aethergate.probe.lifecycle.plain ""
build LifecycleProbeOther org.aethergate.probe.lifecycle.other ""

# SIM_LOCK=<folder to make>: where several jobs share one simulator, one run at a time.
lock=${SIM_LOCK:-}
if [ -n "$lock" ]; then
    for ((i = 0; i < 120; i++)); do mkdir "$lock" 2>/dev/null && break; sleep 5; done
    [ -d "$lock" ]
fi
finish() {
    for b in org.aethergate.probe.lifecycle org.aethergate.probe.lifecycle.plain org.aethergate.probe.lifecycle.other; do
        xcrun simctl terminate "$device" "$b" >/dev/null 2>&1 || true
    done
    [ -z "$lock" ] || rmdir "$lock"
}
trap finish EXIT

run() { # <bundle id> <mode> <seconds allowed>
    local bundle=$1 mode=$2 docs stage last=
    docs=$(xcrun simctl get_app_container "$device" "$bundle" data)/Documents
    mkdir -p "$docs"
    rm -f "$docs/stage"
    SIMCTL_CHILD_PROBE_MODE=$mode xcrun simctl launch --terminate-running-process "$device" "$bundle" >/dev/null
    for ((i = 0; i < $3 * 5; i++)); do
        sleep 0.2
        stage=$(cat "$docs/stage" 2>/dev/null || true)
        [ "$stage" = "$last" ] && continue
        last=$stage
        case $stage in
        background) xcrun simctl launch "$device" com.apple.Preferences >/dev/null ;;
        foreground) xcrun simctl launch "$device" "$bundle" >/dev/null ;;
        other) SIMCTL_CHILD_PROBE_MODE=other xcrun simctl launch --terminate-running-process "$device" org.aethergate.probe.lifecycle.other >/dev/null ;;
        suspend)
            xcrun simctl launch "$device" com.apple.Preferences >/dev/null
            sleep "${SUSPEND_SECONDS:-4}"
            xcrun simctl launch "$device" "$bundle" >/dev/null
            ;;
        done) break ;;
        esac
    done
    mkdir -p "$out/data"
    cp "$docs"/*.raw "$docs/report-$mode.jsonl" "$out/data/" 2>/dev/null || true
    [ "$last" = done ] || echo "$mode: did not finish (last stage: ${last:-none})"
}
run org.aethergate.probe.lifecycle synthetic 90
# ONLY=synthetic: the scripted cases alone (a quick run for a mutant).
if [ "${ONLY:-}" != synthetic ]; then
    run org.aethergate.probe.lifecycle background 60
    cp "$(xcrun simctl get_app_container "$device" org.aethergate.probe.lifecycle.other data)/Documents/other.json" "$out/data/" 2>/dev/null || true
    run org.aethergate.probe.lifecycle.plain suspended 60
fi
PYTHONDONTWRITEBYTECODE=1 python3 verify.py "$out/data" ${ONLY:-}
