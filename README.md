# NSS emulator

A Rust implementation of the NitroplusSystem2.0 engine used by ChäoS;HEAd. Point the runner at an existing game installation. Game assets are read in place.

## Boot and script indexing

~~~sh
cargo run -- --game-dir .. boot
cargo run --release -- --game-dir .. verify-index
~~~

The runner reads the startup path from the CP932 script section in system.ini. It indexes declarations, formal arguments, dialogue labels, inline scripts, and nested skips in the original byte buffers. In the analyzed installation, boot loads three slots with one chapter and 96 functions. The stored entry offsets for main are 445 (body), 445 (begin), and 2878 (end).

The verification command checks the source identity and index digest of each of the 260 loose scripts as an independent root. The captured digests in [the reference manifest](fixtures/native_index.tsv) come from the original x86 indexer.

## Execute the boot script

~~~sh
cargo run -- --game-dir .. run
cargo run -- --game-dir .. run --steps 75 --trace
~~~

The bootstrap VM runs assignments, braced conditionals and loops, script function calls, and the four sound commands used by `InitBGM`. It retains CP932 names, separate common and scenario variables, and per-function arguments across calls. The trace prints each step at its source byte offset and shows the resolved asset for each sound.

In the analyzed installation, `CreateSound("CH00", BGM, "sound/bgm/CH00")` resolves to `sound/bgm/ch00.ogg`. Before the caller starts `CH01`, `@CH00` names the same object as `CH00`, its volume is zero, and its loop points are 2,981 and 43,832 ms. Boot registers all 33 sounds in `InitBGM`, then reports the pending `Request("@CH00", Lock)` at byte 19393 of `nss/function.nss`. The next milestone is to apply those locks and reach `LoadBox`. [Installed boot test](tests/installed.rs)

The headless sound handler tries the supplied path, then the same path with `.wav` and `.ogg`, through the game asset resolver. It stores the resolved file or archive member, an exact name and optional alias, an absolute volume, and optional loop points. It applies zero-duration volume changes. Audio decoding, playback, and timed volume changes are pending.

The reference trace contains 241 original x86 statement locations through the first lock call, and resolved arguments for 115 sound commands. It starts with empty variable tables and records keyword dispatch at `0x45C50E`. The capture supplied heap and event services, followed native frame handoffs, and bypassed read-text tracking and system-property reactions. Stand-ins at the sound constructor and scene calls recorded their arguments and returned success. The installed test compares the trace and separately checks the resulting Rust sound objects and their loose asset paths. [Boot dispatch capture](fixtures/boot_dispatch.tsv)

## Asset lookup

From this repository, with the game in its parent directory, inspect the asset returned for a guest path.

~~~sh
cargo run -- --game-dir .. asset 'cg/bg/bg039_01_2_松濤_優愛.png'
~~~

The resolver mounts NPA v1 files by signature, searches indexed names by hash and exact bytes, and falls back to loose files. Multiple archives are mounted in filename order. Whole reads decrypt and inflate as needed. Independent seekable streams expose decrypted stored bytes and support the native end-relative seek convention.

## Vulkan 1.1 sprite blending

~~~sh
cargo run --release -- verify-pixels
~~~

This command exercises the scalar Rust compositor and an offscreen Vulkan compute pipeline on the 9,072 captured normal, additive, and subtractive sprite pixels. Each record retains its scanline partner or odd-tail position. The runner seeds the GPU result words with the inverse of the expected pixels, waits for the dispatch, and compares the readback against the x86 results. Use the --cpu-only flag on machines without a Vulkan driver.

The backend requests Vulkan 1.1 and loads Vulkan when the GPU path runs. The checked-in SPIR-V keeps the shader compiler out of the normal build. To rebuild and validate the shader with the Vulkan SDK, run the following from the repository. [Vulkan application version](https://docs.vulkan.org/refpages/latest/refpages/source/VkApplicationInfo.html)

~~~sh
glslangValidator -V --target-env vulkan1.1 -o shaders/sprite_blend.spv shaders/sprite_blend.comp
spirv-val --target-env vulkan1.1 shaders/sprite_blend.spv
~~~

## Testing

~~~sh
cargo test
cargo test --test installed -- --ignored
~~~

The installed tests default to the parent directory. Set the environment variable `NSS_GAME_DIR` to select another installation of the analyzed translation. With that installation and a Vulkan 1.1 device available, `cargo test -- --include-ignored` runs the entire suite.
