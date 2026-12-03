# NSS emulator

A Rust implementation of the NitroplusSystem2.0 engine used by ChäoS;HEAd. Point the runner at an existing game installation. Game assets are read in place.

Linux builds require Rust, pkg-config, libclang, and development files for SDL3, FreeType (`freetype2`), libjpeg-turbo 3, and FFmpeg (`libavformat`, `libavcodec`, `libavutil` and `libswscale`). The movie decoder was tested with FFmpeg 9.1. To play directly from a source checkout, pass `--game-dir` (or set `NSS_GAME_DIR`). Vulkan 1.1 uses the installed system driver, and all four SPIR-V shaders are already embedded in the binary.

~~~sh
cargo run --release --locked -- --game-dir .. play
~~~

Once installed, `nss-emulator` defaults to interactive `play` on Linux when invoked with no subcommand, accepts an optional positional directory (`nss-emulator play /path/to/game`), and resolves the game directory in order: `--game-dir` (or positional `play <DIR>`) → `NSS_GAME_DIR` → the current working directory if it contains `system/system.ini` (loose or inside an `.npa` archive) → the executable's directory if it contains `system/system.ini`. Saves and common progress are stored under `$XDG_DATA_HOME/nss_emulator/<game-dir-hash>/saves` (or `--save-dir <DIR>`).

The game script loads the four startup logos and opens the translated main menu with live streaming Vorbis audio output over SDL3. A key or click advances a logo's input wait. Hover or click a title button, or navigate with the arrow keys and confirm with Return. Selecting Exit plays `dx/mvout.ngs`, waits for it to finish, runs `nss/sys_close.nss`, and exits cleanly. Selecting Start captures the title, plays the static-noise movie through the mosaic, fades to black, runs `nss/boot_開始スクリプト.nss` (`ClearScore(LOCAL)` and `ClearBacklog()`), enters `nss/boot_第一章.nss` → `ch00_001_インターミッション０１`, writes the portable slot `9999` snapshot, and plays the entire prologue end-to-end with FreeType CP932 + Cyrillic dialogue rendering (`system/ArialTahomaUnicod MS.ttf`), inline `{...}` events, voiced dialogue, animated prompt icons, and fullscreen `MoviePlay` cutscenes (`dx/mvINTER01.ngs`, `dx/mvOP.ngs` with decoded AVI PCM / MPEG-PS MP2 audio) through all of Chapter 1's opening scene (`nss/ch01_002_西條拓巳.nss` — all 18 Russian `CreateText` monologues, `CubeRoom3` 3D textured room cube rendered on Vulkan 1.1 + CPU, inline room rotations, and all 12 `<PRE box00>` dialogue blocks) into `nss/ch01_003_チャット■.nss`. Character stands (`CreateClipTexture`, parent-child `Move`, voice `SoundAmplitude` lip-sync), 3-axis perspective `Rotate`, bilinear `Smoothing`, `Shake`/`BezierMove`, `SetTone`/`SetShade`/`SetBlur`, and all three shipped `CreateEffect` effects (`Lens`, `Split`, `Wave`) are supported on both CPU and Vulkan. All in-game overlay and Extra menus execute end-to-end (`sys_menu`, `sys_save`, `sys_load`, `sys_config`, `sys_backlog`, `sys_backselect`, `sys_reset`, `sys_close`, `extra_menu`, `extra_gallery`, `extra_sound`, `extra_tips`), including interactive scrollbars, backlog voice replay, and on-disk saves with `NPSI` thumbnails and metadata. While playing dialogue, hold `Ctrl` to skip, press `A` to toggle auto-advance, press `H` or `Space` to hide/show `Hideable` text layers, press `F` or `Alt+Enter` to toggle fullscreen, scroll the mouse wheel up or press `PageUp`/`Up` to open the backlog, right-click to cancel skip / close backlog / open the system menu, and press `Escape` or close the window to open the close confirmation overlay. In menus, drag scrollbars, scroll with the mouse wheel or `PageUp`/`PageDown`/`Home`/`End`, or cycle controls with `Tab` and arrow keys. Add `--trace` after `play` to see the guest calls, or `--save-dir <PATH>` to override the default XDG save directory. [Script command status](SCRIPT_COMMANDS.md)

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
cargo run -- --game-dir .. run --steps 349 --trace
~~~

The headless runner executes the same script and scene commands as the windowed player. It advances time to the next guest deadline and reports the source location when the foreground script waits for a selection. The VM runs assignments, braced conditionals and loops, functions, process actions and menu choices. It retains CP932 names, separate common and scenario variables, and per-function arguments across calls. The trace prints each step at its source byte offset and shows the resolved asset for each sound.

In the analyzed installation, `CreateSound("CH00", BGM, "sound/bgm/CH00")` resolves to `sound/bgm/ch00.ogg`. Before the caller starts `CH01`, `@CH00` names the same object as `CH00`, its volume is zero, and its loop points are 2,981 and 43,832 ms. Boot locks all 33 sounds by alias, returns to `SystemInit`, sets `$BOX_Init`, and enters `LoadBox`.

`LoadBox` creates two solid black rectangles at priority 20000. `box11` occupies 800 × 50 pixels at (0, 0), and `box12` occupies 800 × 130 at (0, 470). Each receives an alias matching its name. Both start at opacity 255. The first `Fade` sets `box11` to zero before returning. The second does the same for `box12`. Its zero duration lets the caller advance immediately even with `wait=true`. The next two requests lock the rectangles in order. [Installed boot test](tests/installed.rs)

`LoadFont` registers `フォント１Ａ` with face `ArialTahomaUnicod MS`, size 20, weight 500, white fill and a black outline in the `LEFTDOWN` direction. The resource holds 75 glyph entries in script order. The following `Lock` preserves their handles. Dialogue glyph rasterization and 8-way directional outlines run through `freetype-rs` (`src/font.rs`) and `src/scene/text/`. [Font implementation](src/scene/font.rs) · [FreeType engine](src/font.rs) · [Dialogue engine](src/scene/text/mod.rs) · [Installed boot test](tests/installed.rs)

In a fresh run, `#play_speed_plus += 0` creates a numeric zero. The following branch sets the backup to 3. A second reference run starts with `#play_speed_plus = 1` and `#SYSTEM_play_speed = 7` seeded in memory. That branch copies 7 into the backup before boot resets the active speed to 3. The numeric operator consumes one operand. With `$n = 5`, `$n += 2*3` stores 7 and the full expression yields 21. Writing `$n += (2*3)` stores 11. [Expression tests](tests/vm.rs) · [Installed boot test](tests/installed.rs)

Both runs create and fade the black 1280 × 720 title rectangle, then take the uncleared-game path through `TitleCongratulations`. `TitleLogo` loads the Nitroplus, 5GK, CW and warning textures from the game mount. All four register at (0, 0) with priority 100, opacity 255 and an 800 × 600 surface. The CW PNG uses per-pixel alpha. The installed test compares every decoded pixel with the original x86 engine. The next call fades `タイトル*` at byte 11905 of `nss/boot.nss`. The full run continues through the timed logos and title scene to `TitleSelect` at byte 56158. The bounded command above shows the 349 completed VM steps in a fresh run, including script returns. [Boot dispatch capture](fixtures/boot_dispatch.tsv) · [Installed comparisons](tests/installed.rs)

The sound system resolves the supplied path, then `.wav` and `.ogg`, through the VFS and streams Ogg Vorbis (pure-Rust `symphonia` 0.5) and PCM WAVE directly from loose files or NPA archives alongside `SILENT` objects. `SoftwareAudio` mixes BGM, SE, and VOICE at 44.1 kHz stereo using the native DirectSound gain/pan curves, frequency resampling, sample-accurate `SetLoopPoint` wrapping, native 4-sample PCM `SoundAmplitude`, and deterministic headless advancement for `RemainTime`, `DurationTime`, `PassageTime`, `SetStream`, and `WaitPlay`. Interactive `play` streams that mixer to SDL3 audio (`SdlAudio`, falling back to silent `SoftwareAudio` if no audio device opens). Sounds, rectangles, fonts and textures share names, aliases and locks; `Request(target, Lock)` protects an object from later same-name creation while volume, pan, frequency, seek, loop, and alias updates still apply. [Audio mixer](src/sound/mixer.rs) · [SDL3 audio](src/sound/sdl.rs)

The fresh reference trace covers 312 original x86 statement locations through the first wildcard fade and records the bound arguments for 166 completed scene calls. The seeded trace covers 313 locations. Its play-speed branch visits bytes 1343 and 1390 in place of byte 1472. The capture recorded keyword dispatch at `0x45C50E`, supplied heap, clock and event services, followed native frame handoffs, and bypassed read-text tracking and system-property reactions. It used stand-ins for the audio constructor, volume and loop-point calls. The original scene code attached the sounds, assigned aliases and dispatched locks. For the rectangles it ran the original surface fill, sprite registration and fade callback at `0x43F650`. The installed comparison checks rectangle opacity, locks and surface pixel digests. [Boot dispatch capture](fixtures/boot_dispatch.tsv) · [Scene comparisons](tests/installed.rs)

For the font capture, FreeType supplied glyph metrics and grayscale outlines from the installed `system/ArialTahomaUnicod MS.ttf` to the x86 GDI calls. The original handler bound all eight operands, created a cache entry per character at `0x432BC0`, and registered the handle list at `0x435D60`. Native handle values depend on the clock and RNG. The installed test compares the ordered CP932 character codes those handles reference and checks that the same handles survive the lock. [Font comparison](tests/installed.rs)

For the JPEG reference, the original image loader read the installed file bytes through a whole-file callback, decoded them with its built-in IJG decoder and registered each sprite. The surface has tightly packed top-down BGRA rows with opaque alpha bytes. The compositor treats these surfaces as opaque sources. Linux uses libjpeg-turbo's integer decoding. An odd-width synthetic fixture also checks row packing and channel order. [Image decoder](src/image.rs) · [Texture scene state](src/scene/texture.rs)

For noninterlaced PNG color images, the original loader applies the file gamma, preserves palette transparency and rounds odd widths up to the next even pixel. The extra pixel is transparent black. The fixtures cover odd-width RGB, palette alpha, and the installed title logo, copyright, button art and mask. Uncompressed Windows BMPs (24-bit BGR, 8-bit palettized, and 32-bit BGRA, matching native `0x404F20` — used by `cg/sys/config/url.bmp` and `qr.bmp`) and native `NPSI` thumbnails (`thum.npf`) are also decoded directly in `src/image.rs`. [Image decoders](src/image.rs) · [PNG decoder and comparisons](src/image/png.rs)

## Title reference

The reference comes from the installed x86 game running in a private Wine prefix on an 800 × 600 client surface. A read-only observer recorded the original script locations and scene nodes. The fresh menu contains Start, Load, Config and Exit. A pointer over Start at (110, 88) activates its hover artwork. With the pointer outside the buttons, Down, Down, Up, Up moves focus through Load, Config, Load and Start. Both a click and Return reach `case タイトル開始` at byte 56174 and its first `CreateSE` at byte 56204. At the midpoint of the 5,000 ms mosaic transition, the installed comparison checks all 800 × 600 BGRA pixels against the x86 transition output. The native idle frame has SHA-256 `f1faf1592e13660d4703633fe42ca39a891ab5d19ee5514bd38055f33209dd0d` over its 480,000 top-down RGB pixels. [Installed title comparison](tests/title.rs)

At Start, the exact source name `SCREEN` captures the current 800 × 600 canvas before the destination texture is registered. Each capture owns its pixels, so the next script statement can change the underlying scene without changing the captured image. The x86 observer read the texture at bytes 56728 and 57201, on either side of later scene updates. With the flash offscreen, both reads had SHA-256 `3e9de392def1070ccad67f2fc30eab74968662161d01dd48c731a7e32f6d0280` over the top-down BGRA bytes. In a second run, the flash mask was at (153, 5) when the guest captured it. The texture retained that frame as the mask moved to (−714, −545). [Start comparisons](tests/title.rs) · [Same-tick capture and replacement](tests/vm.rs)

At byte 56728, `CreateMovie` opens the looping `dx/mv砂嵐.ngs` as an ordinary scene sprite. Its 40 MPEG-1 pictures are 800 × 608. The compositor clips them to the 800 × 600 canvas. The Linux player selects pictures by their encoded presentation timestamps. At the midpoint of the mosaic fade, the original DirectShow graph showed picture 9 and the Linux clock selected picture 14, counting from zero. The installed comparison exercises both timings with the original x86 compositor. With picture 9, the Linux result differed from the live x86 canvas by at most two levels per color channel across all 480,000 pixels. Alpha matched throughout. [Installed title comparisons](tests/title.rs)

The native capture records 24 observations through the first movie loop. Matching each picture to its FFmpeg decode gave a maximum color difference of three levels and identical alpha across the full 800 × 608 surface. The compact fixture preserves the observation times, delivered picture timestamps and five BGRA samples per observation. [DirectShow capture](fixtures/title_movie.tsv) · [Movie decoder](src/movie.rs)

The script finishes the fade, writes `$TitleSelect = 1`, clears the title objects, waits three seconds and calls the opening chapter at byte 2599. Both chapter and scene calls keep their source locations in the trace. [Chapter transfers](src/script/vm/chapter.rs)

On a fresh Start, the original game held 90 scenario variables and 37 common variables at `ClearScore(LOCAL)` in `SelectStoryMode`. At the following `ClearBacklog()` call, the scenario table was empty and the common table was byte-for-byte identical. Execution continues through `ClearBacklog()`, `nss/boot_第一章.nss`, `SelectStoryMode01`, the entire `ch00_001_インターミッション０１` prologue (portable checkpoint `Save(9999)`, gallery progress `#bg001_01_1_崩壊渋谷_a`, pivot-zoomed `背景０`, additive rain movie `雨１`, `box00`/`box10` clipped windows, all voiced `<PRE box10>` dialogue blocks and inline `{...}` frames, and foreground movies `dx/mvINTER01.ngs` and `dx/mvOP.ngs`), and all of `nss/ch01_002_西條拓巳.nss` (all 18 Russian `CreateText` monologues, `CubeRoom3` → `CreateCube`, inline room rotations, and all 12 `<PRE box00>` dialogue blocks) into `nss/ch01_003_チャット■.nss`. Installed tests verify consuming `Load(9999, true)` replay, mid-dialogue and mid-cube snapshot round-tripping, CPU/Vulkan 3D room cube rendering, `nss/function_stand.nss` clipped character stands and `Lip1` voice lip-sync, skip-mode playthrough, interruptible `MoviePlay`, live PCM/MP2 movie audio mixing, and main menu Exit through `dx/mvout.ngs` and `nss/sys_close.nss`. [Opening chapter, prologue & Chapter 1 comparisons](tests/title.rs) · [Phase 4 suite](tests/phase4.rs) · [Dialogue suite](tests/dialogue.rs)

## Asset lookup

From this repository, with the game in its parent directory, inspect the asset returned for a guest path.

~~~sh
cargo run -- --game-dir .. asset 'cg/bg/bg039_01_2_松濤_優愛.png'
~~~

The resolver mounts NPA v1 files by signature, searches indexed names by hash and exact bytes, and falls back to loose files. Multiple archives are mounted in filename order. Whole reads decrypt and inflate as needed. Independent seekable streams expose decrypted stored bytes and support the native end-relative seek convention.

## Vulkan 1.1 rendering

~~~sh
cargo run --release -- verify-pixels
~~~

This command exercises the scalar Rust compositor and an offscreen Vulkan compute pipeline on the 9,072 captured normal, additive, and subtractive sprite pixels. Each record retains its scanline partner or odd-tail position. The runner seeds the GPU result words with the inverse of the expected pixels, waits for the dispatch, and compares the readback against the x86 results. Use the --cpu-only flag on machines without a Vulkan driver.

The library also exposes an 800 × 600 frame compositor. Pass an ordered slice of `render::Layer` to `Vulkan::compose` and present the returned top-down BGRA bytes. Layers carry a solid fill, a borrowed BGRA surface (full or `SubRect`), 3-axis perspective `Rotate` / `Wave` / `Split` `ScanSpan` rows, a 6-face 3D room `CubeSpec`, or a `Lens` warp map, along with destination rectangle, screen-space clip, alpha mode, opacity, bilinear smoothing flag, and blend mode. Title flashes use per-channel parent masks. The mosaic transition indexes a 256-entry lookup table with the map’s green channel. An unscaled opaque additive or subtractive mask can carry a result between pixel pairs. The original x86 blitter can also inherit a register value on entry. The emulator initializes that value to zero for reproducible rendering. 3D room cubes (`CreateCube`) render into an offscreen 800 × 600 `VkImage` through a Vulkan 1.1 graphics pass (`shaders/cube.vert`, `shaders/cube.frag`, hardware `VK_FILTER_LINEAR`) before feeding `scene.comp`, with automatic CPU convex-quad rasterization for `SCREEN` captures and compute-only adapters. `render::compose_cpu` writes the same frame into a caller-provided buffer. [Frame comparisons](tests/render_frame.rs)

The backend requests Vulkan 1.1 and loads Vulkan when the GPU path runs. The checked-in SPIR-V keeps the shader compiler out of the normal build. Rebuild and validate all four shaders after changing shader sources or their shared integer blend functions. [Vulkan application version](https://docs.vulkan.org/refpages/latest/refpages/source/VkApplicationInfo.html)

~~~sh
glslangValidator -V --target-env vulkan1.1 -o shaders/sprite_blend.spv shaders/sprite_blend.comp
spirv-val --target-env vulkan1.1 shaders/sprite_blend.spv
glslangValidator -V --target-env vulkan1.1 -o shaders/scene.spv shaders/scene.comp
spirv-val --target-env vulkan1.1 shaders/scene.spv
glslangValidator -V --target-env vulkan1.1 -o shaders/cube.vert.spv shaders/cube.vert
spirv-val --target-env vulkan1.1 shaders/cube.vert.spv
glslangValidator -V --target-env vulkan1.1 -o shaders/cube.frag.spv shaders/cube.frag
spirv-val --target-env vulkan1.1 shaders/cube.frag.spv
~~~

## Linux window and input

Linux builds use SDL3 development files discoverable through `pkg-config`. The window API accepts tightly packed, top-down 800 × 600 BGRA frames, titles the window from `[ウィンドウ] title` in `system/System.ini`, selects a Vulkan 1.1 adapter with graphics and presentation support on the actual window surface, and presents through SDL’s swapchain. Windowed resizing always preserves the 4:3 game aspect ratio with smooth linear scaling and black margins; fullscreen mode applies `#SYSTEM_video_aspect_fixed` (`0` stretches across the display with linear filtering, `1` and `3` keep 4:3 letterboxing with linear filtering, and `2` keeps 4:3 letterboxing with nearest-neighbor scaling). During unlocked gameplay, the mouse cursor auto-hides after 5 seconds of pointer inactivity unless pinned by `$SYSTEM_show_cursor`, and immediately reappears on pointer motion, clicks, wheel, keyboard focus warps, or entering menus/overlays.

`GameWindow::poll_input` returns monotonic elapsed time, pointer movement, primary press and release (`PointerPressed`/`PointerReleased`, clearing active drags on focus loss), vertical mouse wheel ticks (`InputEvent::MouseWheel`), right-click menu/cancel events (`InputEvent::RightClick`), window close / `Escape` close-confirmation events (`InputEvent::CloseRequested`), fullscreen toggle shortcuts (`F` and `Alt+Enter`, `InputEvent::ToggleFullscreen`, with physical scancode fallback on non-Latin layouts), external window-manager fullscreen transitions (`InputEvent::FullscreenChanged`), `H` / `Space` text-erase toggles, `Ctrl` skip-hold edges, `A` auto-mode toggles, arrow/`PageUp`/`PageDown`/`Home`/`End`/`Tab` navigation keys, keyboard presses and quit requests. Mouse coordinates address the original game pixels. Positions in the margins have no game coordinate. Arrow keys follow the script’s focus links (or step a focused scrollbar) and move the pointer to the destination hit sprite. Return and keypad Enter produce a confirm press. The `run` and verification commands operate headlessly. [Window interface](src/window.rs)

## Linux packaging and installation

All four Vulkan 1.1 SPIR-V shaders and built-in verification fixtures are compiled directly into the single `nss-emulator` executable, so installation only needs the system runtime libraries (`sdl3`, `ffmpeg`, `libjpeg-turbo`, `freetype2`, and a Vulkan 1.1 loader + GPU driver).

### Arch Linux (`PKGBUILD`)

Build and install the native package from [packaging/arch/PKGBUILD](packaging/arch/PKGBUILD):

~~~sh
cd packaging/arch
makepkg -si
~~~

To test-package without writing build artifacts into the repository, point `BUILDDIR` and `PKGDEST` at a temporary directory:

~~~sh
cd packaging/arch
BUILDDIR=/tmp/nss-build PKGDEST=/tmp/nss-pkg makepkg -f --clean
~~~

If you copy `PKGBUILD` outside the checkout, set `NSS_EMULATOR_SRCDIR=/path/to/nss_emulator`. The package installs `/usr/bin/nss-emulator`, `/usr/share/applications/nss-emulator.desktop`, and documentation under `/usr/share/doc/nss-emulator/`.

### Other Linux distributions (`packaging/install.sh`)

[packaging/install.sh](packaging/install.sh) verifies build prerequisites (`cargo`, a C compiler, `pkg-config`, `libclang`, `sdl3`, `libavformat`, `libavcodec`, `libavutil`, `libswscale`, `libturbojpeg`, `freetype2`), builds with `cargo build --release --locked`, and installs the binary, desktop entry, and docs:

~~~sh
# Check build prerequisites only
./packaging/install.sh --check-deps

# Rootless user install into ~/.local
./packaging/install.sh --prefix "$HOME/.local"

# System-wide install into /usr/local
./packaging/install.sh --build-only
sudo ./packaging/install.sh --skip-build --prefix /usr/local

# Staged packaging install with DESTDIR
DESTDIR=/tmp/nss-stage ./packaging/install.sh --prefix /usr

# Uninstall cleanly
./packaging/install.sh --prefix "$HOME/.local" --uninstall
~~~

### Desktop launcher & `NSS_GAME_DIR`

The installed `.desktop` entry launches `nss-emulator play %f` (rewritten to `<prefix>/bin/nss-emulator` for custom prefixes such as `$HOME/.local`). Point it at your existing game directory in any of three ways:

- Set `NSS_GAME_DIR=/path/to/game` in your session environment (for example `~/.config/environment.d/nss-emulator.conf`), then launch **NSS Emulator** from your application menu or run `nss-emulator`.
- Pass the directory explicitly from a terminal or custom launcher (`nss-emulator --game-dir "/path/to/ChäoS; HEAd" play` or `nss-emulator play "/path/to/ChäoS; HEAd"`).
- Run `nss-emulator` directly from inside your game installation directory (or place/symlink the binary alongside `system/system.ini`).

## Testing

~~~sh
cargo test
cargo test --test installed --test title -- --ignored
~~~

The installed tests default to the parent directory. Set the environment variable `NSS_GAME_DIR` to select another installation of the analyzed translation. With that installation and a Vulkan 1.1 device available, `cargo test -- --include-ignored` runs the entire suite.
