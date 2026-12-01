# NSS script command status

**24 of the 81 native command spellings execute on Linux.** The other 57 report a pending handler and leave the VM at the calling byte. Direct checks through the release runner confirmed both counts. Mouse and keyboard Start traces each exercised 23 of the 24. The remaining command, `CreateName`, runs in a test script and creates the group used internally by a same-file scene call. [Rust dispatcher](src/script/call.rs) · [Native command catalog](../nss_analysis/04_builtin_commands.md) · [Chapter tests](tests/chapters.rs)

**The first missing command on a fresh Start is `ClearBacklog()` at byte 808.** The game displays the main menu, plays the mosaic and movie transition, fades to black, and enters `nss/boot_開始スクリプト.nss`. Its `SelectStoryMode` scene clears scenario variables with `ClearScore(LOCAL)` at byte 786. After the backlog clear, the script calls its own `InitTrigger()` function and later reads the `Time()` expression. [Installed Start comparison](tests/title.rs) · [Opening script](../nss/boot_開始スクリプト.nss#L30)

## Native commands that execute

| Commands | Working behavior and known limits |
| --- | --- |
| `CreateName`, `SetAlias`, `Delete` | Create groups, resolve ordinary paths within a chapter, reassign global aliases, and delete unlocked matches and their descendants. Tests cover wildcards, locks and equal names in different chapters. [Scene tests](src/scene/tests.rs) · [Chapter tests](tests/chapters.rs) |
| `CreateColor` | Fills and positions solid rectangles, including the title’s black overlay. The surface width and alpha follow the original color reader and allocator. Extended sprite placement expressions remain pending. [Color and placement tests](tests/vm.rs) |
| `LoadImage`, `CreateTexture`, `CreateMask` | Load JFIF JPEG and noninterlaced color PNG assets, reuse named images, and apply title masks. A texture can capture the live 800 × 600 `SCREEN`. The `VIDEO` source and gallery progress writes for event and background art remain pending. [Image sources](src/scene/texture.rs) · [Title comparisons](tests/title.rs) |
| `Fade`, `Move`, `Zoom` | Change opacity, 2D position and scale immediately or over guest time. Numeric relative values and the optional completion wait or timeout work. Variable-relative fade levels and full native easing comparisons remain open. [Fade implementation](src/scene/fade.rs) · [Timing tests](tests/vm.rs) |
| `DrawTransition` | Draws the image-masked title reveal and Start transition on the scalar and Vulkan renderers. Using `SCREEN` as the transition mask still requires a capture per target. [Frame comparisons](tests/render_frame.rs) · [Start comparisons](tests/title.rs) |
| `CreateChoice`, `SetNextFocus` | Create the four mouse-state groups, hit-test artwork by alpha, follow directional links and deliver the chosen case. Mouse click and keyboard confirmation both enter Start. [Input handling](src/scene/input.rs) · [Title tests](tests/title.rs) |
| `CreateProcess`, `Request` | Workers resolve a named function or cut and can initialize, start, stop, pause and resume. Requests also handle locks, visibility, three blend modes, movie playback and sound playback state. Texture smoothing and sound suspension requests are pending. Some other verbs, including process `Open`, currently have no effect. [Request dispatch](src/scene.rs) · [Worker tests](tests/vm.rs) |
| `Wait`, `WaitKey` | Wait for guest time or an input edge. Key waits support a timeout or an indefinite wait. Native skip and system-event interactions remain open. [Scheduler](src/script/vm/scheduler.rs) |
| `CreateSound`, `SetVolume`, `SetLoop`, `SetLoopPoint` | Resolve BGM, SE and VOICE assets, create SILENT objects, and track volume, loop flags and loop points. Audio decoding and output remain pending. The two loop setters currently affect sounds only. [Sound state](src/sound.rs) · [Boot comparisons](tests/installed.rs) |
| `LoadFont` | Registers the face, size, style, colors and ordered glyph handles. All 75 boot glyph entries are checked against the original. Glyph rasterization and dialogue layout remain pending. [Font registration](src/scene/font.rs) · [Boot comparisons](tests/installed.rs) |
| `CreateMovie` | Decodes loose MPEG program streams and AVI files as scene sprites, including looping and packed alpha. Video uses encoded timestamps. The original DirectShow run delivered an earlier picture at the midpoint of the Start fade. Movie audio remains pending. [Decoder](src/movie.rs) · [Recorded samples](fixtures/title_movie.tsv) |
| `ClearScore` | `LOCAL` clears the scenario (`$`) table, `GLOBAL` clears the common (`#`) table, and `ALL` clears both. The command accepts mixed case and resolves a scope from a variable or function argument. An omitted or unrecognized scope, including the quoted literal `"LOCAL"`, leaves both tables intact. [VM tests](tests/vm.rs) · [Installed Start comparison](tests/title.rs) |

## Pending native commands

| Area | Command spellings |
| --- | --- |
| Progress and saves | `ClearBacklog`, `Save`, `Load`, `DeleteSaveFile` |
| Dialogue, backlog and controls | `CreateWindow`, `CreateText`, `LoadText`, `SetFont`, `SetBaseTextInterval`, `CreateBacklog`, `SetBacklog`, `CreateScrollbar`, `SetScrollbar` |
| Image resources | `CreateAnimation`, `CreateClipTexture`, `CreateFrame`, `CreateStencil`, `LoadClipImage`, `LoadColor`, `LoadNPT`, `SetImage` |
| Drawing and effects | `CreateEffect`, `Draw`, `DrawEffect`, `Disable`, `SetBlur`, `SetChip`, `SetComposite`, `SetShade`, `SetTone`, `SetVertex` |
| Motion and room rendering | `BezierMove`, `Rotate`, `Shake`, `CreateCamera`, `CreateCube`, `MoveCamera`, `MoveCube`, `SetFov` |
| Standalone action waits | `WaitAction`, `WaitFade`, `WaitMove`, `WaitZoom`, `WaitRotate`, `WaitShake`, `WaitPlay`, `WaitText` |
| Media playback | `MoviePlay`, `SetFrequency`, `SetPan`, `SetStream` |
| System and file operations | `CursorPosition`, `DateTime`, `WriteFile`, `System`, `Reset`, `Exit` |

The native catalog records direct calls for 63 spellings across the 260 shipped scripts. Of those 63, **40 still need handlers**. The remaining pending names include `LoadNPT`, whose original handler just consumes an argument. [Native signatures and script examples](../nss_analysis/04_builtin_commands.md)

## Control flow and expressions

- **10 of 16 control keywords execute in at least one form.** The VM handles braced `if` / `else` and `while`, loop `break`, `return`, input-driven `select` / `case`, `begin:`, foreground `call_chapter` and same-file `call_scene`. File-qualified scene calls, external chapter calls from workers, and breaking out of a selection remain open. The six pending keywords are `call`, `call_cut`, `shift_scene`, `shift_cut`, lowercase `wait`, and `debugmessage`. Ordinary script function calls such as `CreateSE()` already execute. [VM](src/script/vm.rs) · [Native control flow](../nss_analysis/02_runtime_interpreter.md)
- **1 of 20 expression intrinsics executes.** `Random(n)` implements the guest random sequence for nonnegative bounds. The other 19 include the clocks `Time()` and `MilliTime()`, object and media queries, conversions, save and backlog queries, and `EnableDirect3DHAL()`. Assignments, arithmetic, comparisons, string concatenation and numeric `+=` work. Text `+=`, other compound assignments and increment/decrement remain open. [Evaluator](src/script/expression.rs) · [Full intrinsic list](../nss_analysis/03_expressions_and_variables.md#3-expression-functions)
- **Dialogue and system variables.** The indexer records `<PRE>` text labels and inline frames. Text reveal, inline execution during reveal, read tracking and backlog replay remain pending. The VM stores `$` scenario and `#` common variables. The original engine’s 46 reactive system-property hooks still need implementation. [Script index](src/script/index.rs) · [Variable tables and properties](../nss_analysis/03_expressions_and_variables.md)
