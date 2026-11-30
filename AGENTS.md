# NSS emulator contributor guide

These instructions apply throughout this repository. Read the README and inspect the affected modules before editing. Write comments and code-authored strings in English. Preserve original guest names, paths, and script literals. The native engine analysis lives in `../nss_analysis/` alongside this checkout in the game installation. [Project README](README.md)

## Current architecture

The Cargo package contains a library and a headless CLI. For a game run, `src/main.rs` mounts the game directory, passes the mount to `ScriptContext::boot`, and uses it again for `Vm::with_vfs`. The runner drives `Vm::step` until the step limit, script end, or an unsupported operation. The `boot` command uses the same loader and stops after indexing. The CLI also exposes `asset`, `verify-index`, and `verify-pixels` for inspecting individual subsystems.

| Component | Responsibility and compatibility details |
| --- | --- |
| Asset resolution | `src/vfs.rs` resolves guest paths against mounted archives first, then loose files. `src/npa.rs` indexes NPA v1 records and compares the full member name after a hash match. Whole reads decrypt and inflate as needed. Streams have independent cursors and expose decrypted stored bytes. |
| Script loading and indexing | `src/script/mod.rs` reads the entry path from the script section of `system.ini` and allocates file slots in depth-first include order. `source.rs` and `index.rs` scan the original CP932 bytes for declarations, dialogue labels, inline frames, and skip ranges. Preserve line endings and file-relative byte offsets. A `FrameId` identifies a file slot and a frame within it. |
| Script execution | `src/script/vm.rs` owns the call stack, program counters, loop state, and retained function arguments. Each step reports its frame, byte offset, and action. `expression.rs` implements NSS operator grouping and the separate `#` common and `$` scenario variable tables. `call.rs` consumes each argument in its declared string or ordinary mode and dispatches native commands ahead of script functions. String arguments end at the closing delimiter on a CP932 character boundary. A completed native call advances the caller once. The script-only `Vm::new` constructor exposes decoded host calls at their original PC for inspection. |
| Root scene | `src/scene.rs` owns sounds and color rectangles in the same namespace. It applies alias changes and replacement locks across both object types. `Request` applies `Lock` and `UnLock` to every matching object. A bare `@` selects all objects with empty aliases. Wildcard and hierarchy selectors park the caller, including the alias used to clear previous owners in `SetAlias`. Same-name creation preserves a locked object, including when the new object has a different type. |
| Color rectangles | `src/scene/color.rs` represents a uniform fill with its ARGB pixel value and native surface dimensions. The visible width rounds up to a multiple of four pixels before placement. A rectangle stores priority, position, and sprite opacity separately from its surface alpha. The VM retains the seven bound operands for the trace. Only the name uses the string argument reader. |
| Sprite opacity | `src/scene/fade.rs` applies instant `Fade` to matching root rectangles, including locked ones. Absolute levels clamp to 0–1000 and scale to a byte. A numeric `@` offset starts from each sprite's current byte. A literal `true` waits only for a nonzero duration. Timed interpolation, explicit numeric waits and relative variable offsets are pending. |
| Headless sound | `src/sound.rs` owns sound categories, bound VFS assets, instant volume, and loop points in milliseconds. File-backed objects try the supplied path, then `.wav`, then `.ogg` through the same mount. `Vm::sounds` exposes the scene's sounds in creation order. |
| Rendering | `src/render/mod.rs` implements scalar sprite blending. `src/render/vulkan.rs` owns the offscreen Vulkan 1.1 compute pipeline and readback. Preserve integer channel arithmetic, pixel pairing, and the odd-pixel tail. Keep `shaders/sprite_blend.comp` and its checked-in SPIR-V in sync using the Vulkan 1.1 build and validation commands in the README. |

On the analyzed installation, `InitBGM` locks 33 sounds. `LoadBox` then creates and aliases `box11` and `box12`, fades both to zero and locks each one. The VM stops at `LoadFont` at byte 1361 of `nss/function.nss`. The installed test checks native statement locations and arguments, all 33 sound locks, each change to rectangle opacity and lock state, and the SHA-256 of each surface's pixels. The Vulkan renderer runs independently through the pixel verifier. [Boot dispatch capture](fixtures/boot_dispatch.tsv) · [Installed boot test](tests/installed.rs)

## Verification

- Run `cargo test --locked` for self-contained checks. `src/pixels.rs` compares sprite results with captured x86 pixels, and `src/script/verify.rs` compares installed scripts with the native index manifest in `fixtures/`.
- With the analyzed installation available, run `cargo test --locked --test installed -- --ignored` for archive, script index, and boot trace comparisons. The tests default to the parent directory and accept `NSS_GAME_DIR` as an override. With a Vulkan 1.1 compute device as well, `cargo test --locked -- --include-ignored` runs the full suite.

## Keeping this guide current

Update this file in the same commit that changes module ownership, the boot or rendering path, a compatibility constraint, or a verification command. When the VM advances, replace the documented stopping point with the new verified behavior and link the trace or test that demonstrates it. Update the README alongside this guide when a change affects how users build or run the emulator.
