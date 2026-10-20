# Scanned PDF OCR verification — 19 October 2026

## Implemented path

The Rust document worker now identifies PDF pages with no embedded text. On macOS, Core sends the original bounded bytes and those page numbers to the separate PDFKit/Vision helper over stdin. The helper returns the source digest, processed pages, recognized text, and normalized top-left page rectangles. The read path preserves the rectangle beside each OCR passage; folder-search matches preserve it as an optional `region` result. Text and geometry remain untrusted document data.

Both helper apps are staged and ad-hoc signed for the integration check, and the test reads each signature's `com.apple.security.app-sandbox=true` entitlement. The existing document-worker sandbox probe separately confirmed that its helper denies host-file reads/writes and network. This check does not run an OCR-specific denial probe.

## Commands and results

- `./scripts/test-pdf-ocr.sh`: passed on a generated raster PDF. The text `42817`, page identity, and normalized bounds were verified directly and through the OCR worker protocol.
- `./scripts/test-document-ocr-pipeline.sh`: passed four times through Core, the Rust document worker, and the signed PDF OCR worker. Measured Core extraction durations were 854, 454, 466, and 463 ms. Median: 464.5 ms; nearest-rank p95: 854 ms. Each run performed the standalone direct and worker OCR smoke first, warming Vision; these are warm-path timings, not cold-start or user-task latency.
- `cargo test --locked -p sage-core --lib`: 500 passed, 0 failed, 10 ignored.
- `cargo test --locked -p sage-document-worker`: 7 passed, 0 failed.
- `python3 scripts/test-document-worker-sandbox.py`: passed; the signed document helper denied host-file reads/writes, network, and subprocess creation while its unconfined control allowed file and network access.
- `./scripts/with-build-cache.sh swift build --package-path apps/macos --product sage-pdf-ocr-worker --configuration debug`: passed, with local Command Line Tools framework-search-path warnings.
- `cargo fmt --all -- --check` and `git diff --check`: passed after the Rust and script changes.
- `./scripts/with-build-cache.sh swift build --package-path apps/macos --sdk /Library/Developer/CommandLineTools/SDKs/MacOSX26.5.sdk --build-system native --configuration debug --product SageMac`: passed. A separate default-SDK invocation failed because its macOS 27 Command Line Tools do not include the `SwiftUIMacros` plugin required by SwiftUI `@State`; the configured SDK build is the passing app evidence. The Swift XCTest target is unavailable because this toolchain lacks XCTest.

## Size after verification

The active checkout measured 45 MB (`.git`: 32 MB; `assets`: 2 MB), with no regular file larger than 10 MB. The separate checkout-specific build cache measured 2.4 GB before cleanup; Rust and Swift generated build products were removed, and the cache now measures 257 MB. The packaged Sage app (125 MB), QA evidence (5.7 MB), and Swift dependency checkouts/repositories were preserved.

## Limits

The run used a generated single-page raster fixture. It does not measure true cold OCR startup, multi-page recognition accuracy, a release-signed installed app, or the OCR helper's own file/network denial matrix. Pages with any embedded text are not sent through OCR, so mixed pages with partial embedded text can still omit scanned regions. Figures, charts, structured equations, rich PDF positions for embedded text, viewer navigation, and source-region highlighting are not implemented.
