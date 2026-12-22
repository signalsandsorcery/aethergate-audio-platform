#!/bin/bash
# Usage: run.sh <booted iOS simulator UDID> <new output directory>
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
app=$out/OutputProbe.app
mkdir "$app"
cp Info.plist "$app/Info.plist"
cc="xcrun --sdk iphonesimulator clang -target arm64-apple-ios18.2-simulator -isysroot $sdk -Wall -Werror"
$cc -dynamiclib hooks.c -framework AudioToolbox -install_name @rpath/hooks.dylib -o "$app/hooks.dylib"
$cc -fobjc-arc main.m "$target/aarch64-apple-ios-sim/release/libios_output_probe.a" "$app/hooks.dylib" -rpath @executable_path \
    -framework UIKit -framework AVFAudio -framework AudioToolbox -o "$app/OutputProbe"
bundle=org.aethergate.probe.output
xcrun simctl install "$device" "$app"
xcrun simctl launch --console --terminate-running-process "$device" "$bundle" > "$out/console" 2>&1 &
launcher=$!
trap 'xcrun simctl terminate "$device" "$bundle" >/dev/null 2>&1 || true' EXIT
for ((i = 0; i < 180; i++)); do kill -0 $launcher 2>/dev/null || break; sleep 0.5; done
cp -R "$(xcrun simctl get_app_container "$device" "$bundle" data)/Documents" "$out/data"
PYTHONDONTWRITEBYTECODE=1 python3 verify.py "$out/data" || { grep -v '"run"' "$out/console" | tail -20; exit 1; }
