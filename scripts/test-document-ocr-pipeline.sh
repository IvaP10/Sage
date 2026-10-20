#!/bin/sh
set -eu

repository_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
if [ "$(uname -s)" != Darwin ]; then
  echo "The signed macOS document OCR pipeline check requires macOS." >&2
  exit 2
fi

if [ -n "${CARGO_TARGET_DIR:-}" ]; then
  sage_rust_target_dir=$CARGO_TARGET_DIR
else
  if [ -n "${SAGE_BUILD_CACHE_ROOT:-}" ]; then
    sage_build_cache_root=$SAGE_BUILD_CACHE_ROOT
  else
    sage_cache_base="$HOME/Library/Caches"
    sage_checkout_key=$(printf '%s' "$repository_root" | cksum)
    sage_checkout_key=${sage_checkout_key%% *}
    sage_build_cache_root="$sage_cache_base/Sage/build/$sage_checkout_key"
  fi
  sage_rust_target_dir="$sage_build_cache_root/rust"
fi

scratch=$(mktemp -d "${TMPDIR:-/tmp}/sage-document-ocr-pipeline.XXXXXX")
trap 'rm -rf "$scratch"' EXIT HUP INT TERM
fixture="$scratch/scanned.pdf"
ocr_worker_binary="$scratch/sage-pdf-ocr-worker"

./scripts/test-pdf-ocr.sh "$fixture" "$ocr_worker_binary"
./scripts/with-build-cache.sh cargo build --locked -p sage-document-worker

stage_sandboxed_worker() {
  sage_app=$1
  sage_binary=$2
  sage_plist=$3
  sage_executable=$4
  mkdir -p "$sage_app/Contents/MacOS"
  cp "$sage_binary" "$sage_app/Contents/MacOS/$sage_executable"
  cp "$sage_plist" "$sage_app/Contents/Info.plist"
  codesign --force --sign - \
    --entitlements "$repository_root/apps/macos/SageInferenceWorker.entitlements" \
    "$sage_app"
  codesign --verify --deep --strict "$sage_app"
  codesign --display --entitlements :- "$sage_app" > "$scratch/entitlements.plist" 2>/dev/null
  [ "$(/usr/libexec/PlistBuddy -c 'Print :com.apple.security.app-sandbox' "$scratch/entitlements.plist")" = true ]
}

document_worker_app="$scratch/SageDocumentWorker.app"
stage_sandboxed_worker \
  "$document_worker_app" \
  "$sage_rust_target_dir/debug/sage-document-worker" \
  "$repository_root/apps/macos/SageDocumentWorker-Info.plist" \
  sage-document-worker

ocr_worker_app="$scratch/SagePDFOCRWorker.app"
stage_sandboxed_worker \
  "$ocr_worker_app" \
  "$ocr_worker_binary" \
  "$repository_root/apps/macos/SagePDFOCRWorker-Info.plist" \
  sage-pdf-ocr-worker

export SAGE_DOCUMENT_WORKER_EXECUTABLE="$document_worker_app/Contents/MacOS/sage-document-worker"
export SAGE_PDF_OCR_WORKER_EXECUTABLE="$ocr_worker_app/Contents/MacOS/sage-pdf-ocr-worker"
export SAGE_PDF_OCR_PIPELINE_FIXTURE="$fixture"
./scripts/with-build-cache.sh cargo test --locked -p sage-core --lib \
  document_worker_process::ocr_pipeline_tests::scanned_pdf_runs_through_both_sandboxed_workers \
  -- --ignored --nocapture
