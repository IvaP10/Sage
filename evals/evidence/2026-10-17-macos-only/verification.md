# macOS-only workspace verification — 17 October 2026

Source digest: `d4d12d2dba9c5ee3f2b58bdad36ec78df88141d654a531387981f8b492721f53`. Local Rust compiler: 1.98.0 (Homebrew); this run does not establish the pinned Rust 1.89 CI result.

## Changes

- Removed the Windows app, Windows filesystem and process-job helper crates, target dependencies, named-pipe transport, platform branches, installer scripts, icon, CI jobs and release artifacts.
- Kept protocol value 2 and its retired enum name reserved; regenerated the pinned SwiftProtobuf 1.38.1 binding. An authentication regression checks that the retired client cannot use the root credential.
- Feature manifests advertise macOS. The repository check rejects reintroduced Windows implementation paths and target-specific Rust dependencies.
- Mac release assembly includes both sandboxed helper bundles for inference and document extraction, with fresh signatures after Universal 2 assembly.
- Removed the task-specific .NET SDK. Build output stays in the external Sage cache. The project occupied 34,536 KiB including Git history at measurement time; symlinked build caches were excluded.

## Checks

- `cargo check --workspace --all-targets --offline`: passed.
- `cargo test --workspace --locked --offline -- --test-threads=4`: 652 passed, 0 failed, 53 ignored; includes 399 passing Core tests.
- After document-parser lint cleanup, `cargo test -p sage-document-worker --locked --offline`: 5 passed.
- `cargo clippy --workspace --all-targets --locked --offline -- -D warnings`: passed.
- Mac Swift package build: passed with Command Line Tools SDK `MacOSX26.5.sdk` and `--build-system native`.
- `sh scripts/test-native-control.sh`: passed. The production native actor refused preparation without Accessibility permission; no UI effect was dispatched.
- Python script tests: 5 passed. Both workflow YAML files parsed, job dependencies resolved, and embedded shell scripts passed `bash -n` after substituting GitHub expressions.
- Rust formatting, repository architecture/credential checks and `git diff --check`: passed.

## Evidence limits

This is local source/build/contract evidence. It does not establish installed Mac UI behavior, live model/provider quality or latency, Intel hardware behavior, signing/notarization, or successful CI publication. Universal helper assembly was source- and syntax-checked; a distribution package was not produced in this pass. The Mac release checklist retains 22 unfinished gates. Earlier Windows evidence is historical; Windows development and qualification are outside the current scope.
