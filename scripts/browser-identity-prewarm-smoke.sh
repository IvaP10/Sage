#!/bin/sh
set -eu
repository_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/sage-browser-prewarm.XXXXXX")
trap 'rm -rf "$scratch"' EXIT HUP INT TERM
swiftc -swift-version 6 -parse-as-library \
  "$repository_root/apps/macos/Sources/SageMac/MachOSlices.swift" \
  "$repository_root/apps/macos/Sources/SageMac/SignedBundleValidationCache.swift" \
  "$repository_root/apps/macos/Sources/SageMac/SignedApplicationIdentity.swift" \
  "$repository_root/apps/macos/Sources/SageMac/SageClientError.swift" \
  "$repository_root/scripts/browser-identity-prewarm-smoke.swift" \
  -o "$scratch/browser-identity-prewarm"
"$scratch/browser-identity-prewarm"
