.PHONY: protocol format check test lint verify release-ready build build-dev build-macos run-macos package-macos clean

BUILD_CACHE = ./scripts/with-build-cache.sh

protocol:
	./scripts/generate-protocol.sh

format:
	$(BUILD_CACHE) cargo fmt --all

check:
	$(BUILD_CACHE) cargo check --workspace --all-targets --locked
	$(BUILD_CACHE) swift build --package-path apps/macos

test:
	$(BUILD_CACHE) cargo test --workspace --locked
	$(BUILD_CACHE) cargo test -p sage-core --all-targets --features qwen35-evaluation --locked
	sh scripts/test-native-control.sh
	$(BUILD_CACHE) swift test --package-path apps/macos
	node --test integrations/browser/background.test.mjs
	python3 -m unittest discover -s scripts -p 'test_*.py'

lint:
	$(BUILD_CACHE) cargo fmt --all -- --check
	$(BUILD_CACHE) cargo clippy --workspace --all-targets --locked -- -D warnings

verify: protocol lint test check
	./scripts/check-repository.sh
	python3 scripts/check-v2-release.py

release-ready:
	python3 scripts/check-v2-release.py --require-ready

build:
	$(BUILD_CACHE) cargo build --release --workspace --locked

build-dev:
	$(BUILD_CACHE) cargo build --workspace --locked

build-macos: build
	$(BUILD_CACHE) swift build --package-path apps/macos -c release

run-macos: build-dev
	$(BUILD_CACHE) swift run --package-path apps/macos SageMac

package-macos:
	./scripts/package-macos.sh

clean:
	$(BUILD_CACHE) cargo clean
	$(BUILD_CACHE) swift package --package-path apps/macos clean
	$(BUILD_CACHE) sh -c 'mkdir -p "$$CARGO_TARGET_DIR" "$$SAGE_SWIFT_SCRATCH_PATH"'
