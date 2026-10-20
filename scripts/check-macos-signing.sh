#!/bin/sh
set -eu

configuration=${SAGE_MACOS_CONFIGURATION:-release}
identity=${SAGE_MACOS_SIGN_IDENTITY:--}
case "$configuration" in
  release|debug) ;;
  *) echo "unsupported SAGE_MACOS_CONFIGURATION: $configuration" >&2; exit 1 ;;
esac
case "$identity" in
  *[![:space:]]*) ;;
  *) echo "SAGE_MACOS_SIGN_IDENTITY must not contain only whitespace" >&2; exit 1 ;;
esac
if [ "$identity" = "-" ]; then
  if [ "$configuration" = release ]; then
    echo "Release packaging requires SAGE_MACOS_SIGN_IDENTITY set to a persistent signing certificate. Ad hoc rebuilds change macOS permission identity. Use SAGE_MACOS_CONFIGURATION=debug for local development packages." >&2
    exit 1
  fi
  if [ -n "${SAGE_NOTARY_PROFILE:-}" ]; then
    echo "Notarization requires a Developer ID signing identity" >&2
    exit 1
  fi
  echo "Development package uses ad hoc signing: rebuilding changes its macOS permission identity. Keep one build for native checks; use the same certificate identity across updates to preserve permissions." >&2
fi
