#!/bin/sh
set -eu

repository_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$repository_root"

if [ "${SAGE_BUILD_CACHE_WRAPPER:-}" != "$repository_root/scripts/with-build-cache.sh" ]; then
  exec "$repository_root/scripts/with-build-cache.sh" "$repository_root/scripts/package-macos.sh" "$@"
fi

if [ "$(uname -s)" != "Darwin" ]; then
  echo "macOS packaging must run on macOS" >&2
  exit 1
fi

architecture=${SAGE_MACOS_ARCH:-$(uname -m)}
case "$architecture" in
  arm64|aarch64) architecture=arm64 ;;
  x86_64|amd64) architecture=x86_64 ;;
  *) echo "unsupported macOS architecture: $architecture" >&2; exit 1 ;;
esac

configuration=${SAGE_MACOS_CONFIGURATION:-release}
case "$configuration" in
  debug) rust_profile=dev; rust_profile_directory=debug; package_name="Sage Development" ;;
  release) rust_profile=release; rust_profile_directory=release; package_name=Sage ;;
  *) echo "unsupported SAGE_MACOS_CONFIGURATION: $configuration" >&2; exit 1 ;;
esac
package_format=${SAGE_MACOS_PACKAGE_FORMAT:-dmg}
case "$package_format" in
  app|dmg) ;;
  *) echo "unsupported SAGE_MACOS_PACKAGE_FORMAT: $package_format" >&2; exit 1 ;;
esac
if [ "$package_format" = app ] && [ -n "${SAGE_NOTARY_PROFILE:-}" ]; then
  echo "Notarization requires DMG packaging" >&2
  exit 1
fi

swift_build_system=${SAGE_MACOS_SWIFT_BUILD_SYSTEM:-default}
case "$swift_build_system" in
  default|native) ;;
  *) echo "unsupported SAGE_MACOS_SWIFT_BUILD_SYSTEM: $swift_build_system" >&2; exit 1 ;;
esac

# Refuse an unstable release identity before building or replacing any app.
sh "$repository_root/scripts/check-macos-signing.sh"
signing_identity=${SAGE_MACOS_SIGN_IDENTITY:--}

# Keep local validation responsive unless a build owner explicitly opts in to
# more compiler work. Apply the same bound to Rust and Swift.
build_jobs=${SAGE_MACOS_BUILD_JOBS:-1}
case "$build_jobs" in
  ''|*[!0-9]*|???*) echo "SAGE_MACOS_BUILD_JOBS must be an integer from 1 to 64" >&2; exit 1 ;;
esac
if [ "$build_jobs" -lt 1 ] || [ "$build_jobs" -gt 64 ]; then
  echo "SAGE_MACOS_BUILD_JOBS must be an integer from 1 to 64" >&2
  exit 1
fi

swift_package_build() {
  set -- --jobs "$build_jobs" "$@"
  if [ -n "${SAGE_MACOS_SWIFT_MODULE_CACHE:-}" ]; then
    set -- -Xswiftc -module-cache-path -Xswiftc "$SAGE_MACOS_SWIFT_MODULE_CACHE" "$@"
  fi
  if [ -n "${SAGE_MACOS_SDK:-}" ]; then
    if [ "$swift_build_system" = "native" ]; then
      "$SAGE_BUILD_CACHE_WRAPPER" swift build --package-path apps/macos --sdk "$SAGE_MACOS_SDK" --build-system native "$@"
    else
      "$SAGE_BUILD_CACHE_WRAPPER" swift build --package-path apps/macos --sdk "$SAGE_MACOS_SDK" "$@"
    fi
  elif [ "$swift_build_system" = "native" ]; then
    "$SAGE_BUILD_CACHE_WRAPPER" swift build --package-path apps/macos --build-system native "$@"
  else
    "$SAGE_BUILD_CACHE_WRAPPER" swift build --package-path apps/macos "$@"
  fi
}

default_output_root="$repository_root/dist/macos/$architecture"
if [ "$configuration" = debug ]; then default_output_root="$default_output_root/development"; fi
output_root=${SAGE_MACOS_OUTPUT_ROOT:-$default_output_root}
mkdir -p "$output_root"
application=${SAGE_MACOS_APP_DIR:-$output_root/$package_name.app}
contents="$application/Contents"
disk_image=${SAGE_MACOS_DMG_PATH:-$output_root/Sage-1.0.1-macos-$architecture-preview.dmg}

SAGE_BUILD_ID=$(python3 "$repository_root/scripts/build-provenance.py" --source-id)
export SAGE_BUILD_ID
cargo build --profile "$rust_profile" --jobs "$build_jobs" --locked \
  -p sage-core -p sage-browser-worker -p sage-inference-worker -p sage-document-worker \
  --features sage-core/qwen35-worker-generate,sage-inference-worker/qwen35-model-generate
swift_package_build -c "$configuration" --product SageMac
swift_package_build -c "$configuration" --product sage-pdf-ocr-worker
swift_binary_root=$(swift_package_build -c "$configuration" --show-bin-path)
rust_binary_root="$CARGO_TARGET_DIR/${CARGO_BUILD_TARGET:+$CARGO_BUILD_TARGET/}$rust_profile_directory"

rm -rf "$application"
mkdir -p "$contents/MacOS" "$contents/Helpers" "$contents/Resources"
inference_worker_app="$contents/Helpers/SageInferenceWorker.app"
inference_worker_contents="$inference_worker_app/Contents"
mkdir -p "$inference_worker_contents/MacOS"
document_worker_app="$contents/Helpers/SageDocumentWorker.app"
document_worker_contents="$document_worker_app/Contents"
mkdir -p "$document_worker_contents/MacOS"
pdf_ocr_worker_app="$contents/Helpers/SagePDFOCRWorker.app"
pdf_ocr_worker_contents="$pdf_ocr_worker_app/Contents"
mkdir -p "$pdf_ocr_worker_contents/MacOS"

cp "$swift_binary_root/SageMac" "$contents/MacOS/Sage"
cp "$rust_binary_root/sage-core" "$contents/Helpers/sage-core"
cp "$rust_binary_root/sage-browser-worker" "$contents/Helpers/sage-browser-worker"
cp "$rust_binary_root/sage-inference-worker" "$inference_worker_contents/MacOS/sage-inference-worker"
cp apps/macos/SageInferenceWorker-Info.plist "$inference_worker_contents/Info.plist"
cp "$rust_binary_root/sage-document-worker" "$document_worker_contents/MacOS/sage-document-worker"
cp apps/macos/SageDocumentWorker-Info.plist "$document_worker_contents/Info.plist"
cp "$swift_binary_root/sage-pdf-ocr-worker" "$pdf_ocr_worker_contents/MacOS/sage-pdf-ocr-worker"
cp apps/macos/SagePDFOCRWorker-Info.plist "$pdf_ocr_worker_contents/Info.plist"
cp apps/macos/Info.plist "$contents/Info.plist"
/usr/libexec/PlistBuddy -c "Add :SageCoreBuildIdentifier string $SAGE_BUILD_ID" "$contents/Info.plist"
if [ "$configuration" = debug ]; then
  /usr/libexec/PlistBuddy -c "Set :CFBundleIdentifier com.ivanpadeliya.sage.development" "$contents/Info.plist"
  /usr/libexec/PlistBuddy -c "Set :CFBundleDisplayName Sage Development" "$contents/Info.plist"
  /usr/libexec/PlistBuddy -c "Set :CFBundleName Sage Development" "$contents/Info.plist"
fi
cp assets/icon.icns "$contents/Resources/sage.icns"
cp assets/icon-source-bg.png "$contents/Resources/sage-logo.png"
mkdir -p "$contents/Resources/BrowserCompanion"
cp integrations/browser/manifest.json integrations/browser/background.js integrations/browser/download-watch.js \
  integrations/browser/options.html integrations/browser/options.js "$contents/Resources/BrowserCompanion/"
cp scripts/install-browser-host.py "$contents/Resources/install-browser-host.py"

sign_binary() {
  binary=$1
  if [ "$signing_identity" = "-" ]; then
    codesign --force --sign - "$binary"
  else
    codesign --force --timestamp --options runtime --sign "$signing_identity" "$binary"
  fi
}

sign_inference_worker() {
  if [ "$signing_identity" = "-" ]; then
    codesign --force --sign - --entitlements apps/macos/SageInferenceWorker.entitlements "$inference_worker_app"
  else
    codesign \
      --force \
      --timestamp \
      --options runtime \
      --entitlements apps/macos/SageInferenceWorker.entitlements \
      --sign "$signing_identity" \
      "$inference_worker_app"
  fi
}

sign_document_worker() {
  if [ "$signing_identity" = "-" ]; then
    codesign --force --sign - --entitlements apps/macos/SageInferenceWorker.entitlements "$document_worker_app"
  else
    codesign \
      --force \
      --timestamp \
      --options runtime \
      --entitlements apps/macos/SageInferenceWorker.entitlements \
      --sign "$signing_identity" \
      "$document_worker_app"
  fi
}

sign_pdf_ocr_worker() {
  if [ "$signing_identity" = "-" ]; then
    codesign --force --sign - --entitlements apps/macos/SageInferenceWorker.entitlements "$pdf_ocr_worker_app"
  else
    codesign \
      --force \
      --timestamp \
      --options runtime \
      --entitlements apps/macos/SageInferenceWorker.entitlements \
      --sign "$signing_identity" \
      "$pdf_ocr_worker_app"
  fi
}

sign_inference_worker
sign_document_worker
sign_pdf_ocr_worker

for helper in sage-core sage-browser-worker; do
  sign_binary "$contents/Helpers/$helper"
done
if [ "$signing_identity" = "-" ]; then
  codesign --force --sign - --entitlements apps/macos/Sage.entitlements "$application"
else
  codesign \
    --force \
    --timestamp \
    --options runtime \
    --entitlements apps/macos/Sage.entitlements \
    --sign "$signing_identity" \
    "$application"
fi

python3 "$repository_root/scripts/build-provenance.py" --package "$application" \
  --expected-source-id "$SAGE_BUILD_ID" > "$output_root/build-provenance.json"
codesign --verify --deep --strict --verbose=2 "$application"

if [ "$package_format" = app ]; then
  echo "$application"
  exit 0
fi

mkdir -p "$(dirname "$disk_image")"
rm -f "$disk_image"
hdiutil create \
  -volname "Sage" \
  -srcfolder "$application" \
  -ov \
  -format UDZO \
  "$disk_image"
sync
verified=0
for attempt in 1 2 3 4 5; do
  if hdiutil verify "$disk_image"; then
    verified=1
    break
  fi
  sleep 2
done
if [ "$verified" -ne 1 ]; then
  echo "hdiutil could not verify $disk_image after five attempts" >&2
  exit 1
fi

if [ -n "${SAGE_NOTARY_PROFILE:-}" ]; then
  if [ "$signing_identity" = "-" ]; then
    echo "SAGE_NOTARY_PROFILE requires a Developer ID signing identity" >&2
    exit 1
  fi
  xcrun notarytool submit "$disk_image" --keychain-profile "$SAGE_NOTARY_PROFILE" --wait
  xcrun stapler staple "$disk_image"
  xcrun stapler validate "$disk_image"
fi

echo "$disk_image"
