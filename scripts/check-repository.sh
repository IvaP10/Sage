#!/bin/sh
set -eu

repository_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$repository_root"

for obsolete in package.json package-lock.json electron.vite.config.ts electron-builder.yml tsconfig.json src/preload src/renderer browser-extension; do
  if [ -e "$obsolete" ]; then
    echo "obsolete Electron architecture remains: $obsolete" >&2
    exit 1
  fi
done

for obsolete in apps/windows crates/sage-windows-fs crates/sage-worker-job scripts/package-windows.ps1 scripts/Sage.iss assets/icon.ico; do
  if [ -e "$obsolete" ]; then
    echo "unsupported Windows implementation remains in the macOS workspace: $obsolete" >&2
    exit 1
  fi
done

if rg -n --glob '*.rs' --glob '*.toml' \
  '(target_os = "windows"|cfg\(windows\)|cfg!\(windows\)|os::windows|windows-sys|named_pipe|NamedPipe)' \
  Cargo.toml crates >/dev/null; then
  echo "Windows platform implementation remains in the macOS workspace" >&2
  exit 1
fi

if rg -n --glob '*.rs' --glob '*.swift' \
  '(SecItemCopyMatching|SecItemAdd|SecItemUpdate|SecItemDelete|SecKeychain|security_framework::passwords|NativeKeychainAccess|native_keychain_v1)' \
  crates apps >/dev/null; then
  echo "OS credential-store access remains; Sage uses ordinary local files" >&2
  exit 1
fi

if rg -n -i --glob '!Cargo.lock' --glob '!apps/macos/Package.resolved' --glob '!check-repository.sh' \
  '(electron-vite|nodeIntegration|contextBridge|BrowserWindow)' \
  Cargo.toml crates apps proto scripts >/dev/null; then
  echo "Electron-specific code remains in the native/Rust source tree" >&2
  exit 1
fi

if rg -n --hidden --glob '!.git/**' --glob '!target/**' --glob '!apps/macos/.build/**' \
  '(BEGIN (RSA|OPENSSH|EC) PRIVATE KEY|(^|[^A-Za-z0-9])sk-[A-Za-z0-9_-]{20,}|(^|[^A-Za-z0-9])github_pat_[A-Za-z0-9_]{20,})' . >/dev/null; then
  echo "possible credential material detected" >&2
  exit 1
fi

echo "Repository architecture and credential checks passed."
