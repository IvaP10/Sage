#!/bin/sh
set -eu
repository_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/sage-pdf-ocr.XXXXXX")
trap 'rm -rf "$scratch"' EXIT HUP INT TERM
fixture_path=${1:-}
worker_output=${2:-}

swiftc -swift-version 6 -parse-as-library -D SAGE_OCR_STANDALONE \
  "$repository_root/apps/macos/Sources/SageDocumentOCR/PDFOCRRecognizer.swift" \
  "$repository_root/apps/macos/Sources/SageDocumentOCR/PDFPageSearch.swift" \
  "$repository_root/apps/macos/Sources/SageDocumentOCR/PDFLiteralFinder.swift" \
  "$repository_root/apps/macos/Sources/SageDocumentOCR/PDFTableLayout.swift" \
  "$repository_root/apps/macos/Sources/SageDocumentOCR/PDFBorderlessTableLayout.swift" \
  "$repository_root/apps/macos/Sources/SageDocumentOCR/PDFTableRecognizer.swift" \
  "$repository_root/apps/macos/Sources/SagePDFOCRWorker/SagePDFOCRWorker.swift" \
  "$repository_root/apps/macos/Sources/SagePDFOCRWorker/ImagePDFWorker.swift" \
  "$repository_root/apps/macos/Sources/SagePDFOCRWorker/ImageTextWorker.swift" \
  "$repository_root/apps/macos/Sources/SagePDFOCRWorker/PDFMergeVerifier.swift" \
  -framework PDFKit -framework Vision \
  -o "$scratch/sage-pdf-ocr-worker"
swiftc -swift-version 6 -parse-as-library -D SAGE_OCR_STANDALONE \
  "$repository_root/apps/macos/Sources/SageDocumentOCR/PDFOCRRecognizer.swift" \
  "$repository_root/apps/macos/Sources/SageDocumentOCR/PDFPageSearch.swift" \
  "$repository_root/scripts/pdf-ocr-smoke.swift" \
  -framework PDFKit -framework Vision \
  -o "$scratch/pdf-ocr-smoke"
if [ -n "$fixture_path" ]; then
  if [ -e "$fixture_path" ]; then
    echo "Refusing to overwrite the requested OCR fixture: $fixture_path" >&2
    exit 2
  fi
  mkdir -p "$(dirname -- "$fixture_path")"
  "$scratch/pdf-ocr-smoke" "$scratch/sage-pdf-ocr-worker" "$fixture_path"
else
  "$scratch/pdf-ocr-smoke" "$scratch/sage-pdf-ocr-worker"
fi

if [ -n "$worker_output" ]; then
  if [ -e "$worker_output" ]; then
    echo "Refusing to overwrite the requested OCR worker output: $worker_output" >&2
    exit 2
  fi
  mkdir -p "$(dirname -- "$worker_output")"
  cp "$scratch/sage-pdf-ocr-worker" "$worker_output"
  chmod 755 "$worker_output"
fi
