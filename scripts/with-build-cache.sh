#!/bin/sh
set -eu

repository_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)

if [ -z "${SAGE_BUILD_CACHE_ROOT:-}" ]; then
  case "$(uname -s)" in
    Darwin) sage_cache_base="$HOME/Library/Caches" ;;
    *) sage_cache_base=${XDG_CACHE_HOME:-$HOME/.cache} ;;
  esac
  # Separate checkouts so their artifacts and Swift dependency state cannot mix.
  sage_checkout_key=$(printf '%s' "$repository_root" | cksum)
  sage_checkout_key=${sage_checkout_key%% *}
  SAGE_BUILD_CACHE_ROOT="$sage_cache_base/Sage/build/$sage_checkout_key"
fi

: "${CARGO_TARGET_DIR:=$SAGE_BUILD_CACHE_ROOT/rust}"
: "${SAGE_SWIFT_SCRATCH_PATH:=$SAGE_BUILD_CACHE_ROOT/swift}"
export SAGE_BUILD_CACHE_ROOT CARGO_TARGET_DIR SAGE_SWIFT_SCRATCH_PATH
export SAGE_BUILD_CACHE_WRAPPER="$repository_root/scripts/with-build-cache.sh"
mkdir -p "$CARGO_TARGET_DIR" "$SAGE_SWIFT_SCRATCH_PATH" "$SAGE_BUILD_CACHE_ROOT/packages"

if [ "$#" -eq 0 ]; then
  echo "usage: $0 cargo|swift|command [arguments...]" >&2
  exit 2
fi

if [ "$1" = "swift" ] && [ "$#" -ge 2 ]; then
  sage_swift_command=$2
  case "$sage_swift_command" in
    build|test|run|package)
      shift 2
      if [ "$sage_swift_command" = "run" ]; then
        : "${SAGE_CORE_EXECUTABLE:=$CARGO_TARGET_DIR/debug/sage-core}"
        export SAGE_CORE_EXECUTABLE
      fi
      exec swift "$sage_swift_command" --scratch-path "$SAGE_SWIFT_SCRATCH_PATH" "$@"
      ;;
  esac
fi

exec "$@"
