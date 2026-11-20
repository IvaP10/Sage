#!/bin/sh
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
cd "$root"

# Finder-launched Xcode may start with a minimal environment.
PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
export PATH
: "${TARGET_TEMP_DIR:?Run this build phase from Xcode}"
: "${PLATFORM_NAME:?Xcode must select an iOS SDK}"
: "${ARCHS:?Xcode must select a destination architecture}"
case "${CONFIGURATION:-Debug}" in
    Release) profile=release; artifact_dir=release ;;
    *) profile=dev; artifact_dir=debug ;;
esac

sdk=$(xcrun --sdk "$PLATFORM_NAME" --show-sdk-path)
export SDKROOT="$sdk"
cargo_binary=$(rustup which cargo)
rustc_binary=$(rustup which rustc)
build_dir="$TARGET_TEMP_DIR/rust"
mkdir -p "$build_dir"
set --
for arch in $ARCHS; do
    case "$PLATFORM_NAME:$arch" in
        iphoneos:arm64) triple=aarch64-apple-ios ;;
        iphonesimulator:arm64) triple=aarch64-apple-ios-sim ;;
        iphonesimulator:x86_64) triple=x86_64-apple-ios ;;
        *) echo "Unsupported Sage Companion destination $PLATFORM_NAME:$arch" >&2; exit 1 ;;
    esac
    RUSTC="$rustc_binary" "$cargo_binary" build --locked --profile "$profile" \
        -p sage-companion-mobile --target "$triple" --target-dir "$build_dir"
    set -- "$@" "$build_dir/$triple/$artifact_dir/libsage_companion_mobile.a"
done

output="$TARGET_TEMP_DIR/libsage_companion_mobile.a"
if [ "$#" -eq 1 ]; then
    cp "$1" "$output"
else
    xcrun lipo -create "$@" -output "$output"
fi
