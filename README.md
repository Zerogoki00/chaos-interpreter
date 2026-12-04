# Chaos Interpreter

A native **Rust** and **Vulkan 1.1** interpreter for the NitroplusSystem2.0 engine used by *ChäoS;HEAd*.


> **Compatibility & Platforms**
> - **Game version:** Currently tested only with the **Russian-translated** version of *ChäoS;HEAd*. Other versions or translations may work as well, but haven't been tested yet.
> - **Platforms:** Currently works on **Linux**. **Windows** and **Android** support are planned.
> - No game assets are included — point the interpreter at your own existing game installation. Game files are read in place and never modified.

---

## Features

- Full NSS script interpreter covering all engine commands, expressions, choices, Delusion Triggers, Karte questions, and endings (Routes A, AA, and B).
- **Vulkan 1.1** 2D/3D compositor (3D room cubes, 3-axis perspective rotation, transitions, `Lens`/`Split`/`Wave` effects, tone/shade/blur filters) with a CPU reference fallback. All SPIR-V shaders are embedded in the binary.
- Streaming Ogg Vorbis & WAV audio mixer (`SDL3` audio output), FFmpeg movie playback with audio, and FreeType CP932/Cyrillic text rendering matching native GDI metrics.
- In-game menus (`Save`/`Load`, `Config`, `Backlog` with voice replay, `Back-select`, `Extra` Gallery/Sound/TIPS) and portable JSON saves stored under XDG data directories.

---

## Building

### Requirements (Linux)

- Rust toolchain (`cargo`), C compiler, `pkg-config`, `libclang`
- System libraries & dev headers: `sdl3`, `ffmpeg` (tested with FFmpeg 9.1), `libjpeg-turbo`, `freetype2`
- Runtime Vulkan 1.1 loader + GPU driver (`vulkan-icd-loader` + e.g. `vulkan-intel`, `vulkan-radeon`, `nvidia-utils`, or `vulkan-swrast`)

### Arch Linux (`PKGBUILD`)

Build and install from [packaging/arch/PKGBUILD](packaging/arch/PKGBUILD):

```sh
cd packaging/arch
makepkg -si
```

To build without writing artifacts into the repo:

```sh
cd packaging/arch
BUILDDIR=/tmp/chaos-build PKGDEST=/tmp/chaos-pkg makepkg -f --clean
```

If you copy `PKGBUILD` elsewhere, set `CHAOS_INTERPRETER_SRCDIR=/path/to/repo`.

### Other Linux Distros

Use [packaging/build.sh](packaging/build.sh) to check dependencies and build the standalone release executable:

```sh
# Check build prerequisites
./packaging/build.sh --check-deps

# Build target/release/chaos-interpreter
./packaging/build.sh

# Build and copy the binary to a specific directory (e.g. your game folder)
./packaging/build.sh --out "/path/to/ChäoS; HEAd"
```

---

## Running

Point `chaos-interpreter` at your game directory in any of these ways:

```sh
# Pass the game directory directly
chaos-interpreter --game-dir "/path/to/ChäoS; HEAd" play
chaos-interpreter play "/path/to/ChäoS; HEAd"

# Or set NSS_GAME_DIR once (also used by the desktop launcher)
export NSS_GAME_DIR="/path/to/ChäoS; HEAd"
chaos-interpreter

# Or run from inside the game directory (or place/symlink the binary next to system/system.ini)
cd "/path/to/ChäoS; HEAd"
chaos-interpreter
```

Saves and common progress (`common.json`) are stored in `$XDG_DATA_HOME/chaos-interpreter/<game-hash>/saves` (or `~/.local/share/chaos-interpreter/...`). Pass `--save-dir <DIR>` to override.

---

## Controls

| Input | Action |
| :--- | :--- |
| Left click / `Enter` | Advance text / confirm choice |
| Right click | Open menu / close backlog / cancel skip / go back |
| `Ctrl` (hold) | Fast skip |
| `A` | Toggle auto-advance |
| `H` / `Space` | Hide / show text box |
| Mouse wheel up / `PageUp` | Open backlog (or scroll up in menus) |
| Mouse wheel down / `PageDown` | Scroll down (past bottom closes backlog) |
| Arrow keys / `Tab` / `Home` / `End` | Navigate menus, choices, and scrollbars |
| `F` / `Alt+Enter` | Toggle fullscreen |
| `Esc` / Window close | Exit confirmation |

---

## Development & Testing

```sh
# Unit & self-contained integration tests
cargo test --locked

# Full test suite against an installed game (defaults to `..`, override with NSS_GAME_DIR)
cargo test --locked --release -- --include-ignored

# Verify CPU and Vulkan 1.1 sprite blending against reference captures
chaos-interpreter verify-pixels

# Verify script indexing against reference digests
chaos-interpreter --game-dir "/path/to/ChäoS; HEAd" verify-index
```

See [AGENTS.md](AGENTS.md) for architecture notes.

## AI usage

Most of code here was written by Gemini 4 Neon and GPT 6.2 Astra.

