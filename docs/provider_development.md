# First-party inference development

Sage can use an explicitly configured model connection or a signed local model package. The local package runs in the bundled App Sandbox inference worker with a Sage-owned tokenizer, decoder, and structured-output grammar. The worker receives read-only file descriptors and retains an immutable copy of the verified GGUF bytes. Apple Silicon uses Sage's Metal kernels for packed Q4_K and Q6_K text projections. The CPU implementation provides a numerical reference for the same weights.

The model boundary in `crates/sage-core/src/model.rs` remains an untrusted-planning contract. The first-party structured-output schema and parser are Sage-owned code; generated identities and provenance are assigned locally. A generation returns either an answer or a bounded proposal. It cannot mint grants, weaken verification, install policy, or treat recalled content as authority. Every proposed operation still passes current target resolution, policy, permission, expiring capability, execution, fresh verification, and durable result handling.

Implement the local stack in reviewable layers: exact tokenizer and prompt format; scalar CPU reference operators; architecture-specific recurrent and attention state; persistent in-process generation; then optimized CPU and Metal kernels. Compare each optimized path numerically against the CPU reference. Keep model-package signature checks, numerical checks, task-quality evaluation, memory/latency qualification, and device evidence as separate admission gates.

Text, vision, speech, and interface discovery must retain explicit privacy and data boundaries. Apple speech and native OS interfaces may provide platform primitives; Sage owns phrase matching, control policy, evidence handling, planning, and execution. Settings never imply permission to release task content to another process or service.

## Local Qwen3.5 packages

The GGUF profiles accept the quantized 2B text decoder, with an optional matching BF16 vision projector. The loader checks the geometry, exact tensor set, tokenizer, context limits, and text width of the projector output. Sage uses its own prompt framing. [Qwen3.5 2B model configuration](https://huggingface.co/Qwen/Qwen3.5-2B/raw/main/config.json)

Metal evaluates prompt projections in bounded batches. Recurrent attention and the key/value cache still advance in token order within each layer. The worker retains only the exact system-message prefix for a matching next turn. It clears user and generated tokens after every turn and discards the prefix after a failed or cancelled generation.

An offline text package contains `model.gguf` and `sage-qwen35-package.json` in one directory. For the vision profile, include `mmproj.gguf` and pass `--projector-sha256` with its expected digest. The signer takes the expected SHA-256 for each artifact from the publisher and reads the Ed25519 seed from standard input. The build embeds the signer public key through `SAGE_QWEN35_PACKAGE_TRUSTED_KEYS`. Keep private keys outside model packages and application builds.

```sh
sage-qwen35-package --inspect-gguf /absolute/path/to/model.gguf
sage-qwen35-package --gguf-sha256 "$model_sha256" --artifact-dir /absolute/path/to/package \
  --key-id "$signing_key_id" --signing-seed-stdin < /secure/path/to/raw-ed25519-seed
```

In a build with a trusted signer, open **Settings → Models → Load local model** and choose the package folder. Sage verifies and loads it before saving the selection. Later loads check the exact saved manifest digest, including after a restart or a cancelled model turn. **Remove** clears Sage's selection and saved package reference.

With a verified vision package selected, a direct request about the current diagram uses the opted-in local screen reader. Sage reads the focused window through macOS, recognizes its labels with Apple Vision, and submits the same bounded RGB frame to the sandboxed worker. Core checks the payload digest and validates each connector’s endpoints against the OCR labels. Task history stores the answer. The RGB frame stays in transient memory.
