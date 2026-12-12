# LightFrameBufferTerminal (lft)

A lightweight Linux **framebuffer terminal emulator** — no X11, no Wayland, no compositor.
It talks to the display directly (DRM/KMS dumb buffers for every connected monitor, or
`/dev/fb0` as fallback), reads keyboards via `evdev`, and renders text with `fontdue`.
Multi-monitor workspaces (i3/sway style), master/stack tiling, per-pane transparency,
a background image, Nerd Font icons, kitty-protocol images and scriptable popup
windows are all built in.

## Features

- **Multi-monitor = multi-workspace** — every connected display (DRM/KMS connector) is
  an independent workspace: switch focus between monitors, send panes across monitors,
  assign programs to a monitor with window rules, plus 9 virtual workspaces per monitor.
- **GPU-first rendering** — frames are composited with OpenGL ES 2 (EGL, runtime-loaded;
  GLX fallback): wallpaper, cell-background quads and a glyph atlas are drawn on the GPU
  in three batched draw calls, then read back into the scanout buffer. If no GL backend
  is available, an identical rayon-parallel CPU rasteriser (one worker per row band,
  all cores) produces the same output — verified pixel-for-pixel by a unit test.
- **Multi-threaded core** — one reader thread per PTY pushes raw output into a
  per-pane queue; the main thread parses it with a per-frame byte budget (a flooding
  child can never starve rendering), and the CPU rasteriser spreads over all cores
  with rayon.
- **Direct display output** — DRM/KMS dumb buffers + `drmModeSetCrtc` per connector
  (preferred), `ioctl(FBIOGET_*SCREENINFO)` + `mmap` on `/dev/fb0` (fallback). Pixels
  packed per detected format.
- **VT parsing** via `vte`, truecolor SGR, alternate screen (1049/1047/47 with proper
  buffer save/restore), insert/delete lines, cursor control.
- **kitty graphics protocol** — APC `_G...` messages, `a=T`/`a=p`/`a=d`, PNG/JPEG,
  chunked transfer (`m=1`).
- **Master/stack tiling** with gaps, keyboard focus navigation, centered popup panes,
  visible borders (separate colors for focused/unfocused panes, `[border]` in config).
- **Screenshots** — `Ctrl+Print` dumps every monitor's composited frame to `screenshot_dir`;
  `Print` opens the interactive region selector (frozen whitened frame, space = point 1,
  arrows = cursor, enter = grab) and puts the cropped PNG straight into the clipboard.
- **Screencast server** — TCP stream of JPEG frames per monitor + raw PCM audio from
  pipewire (`pw-record`), ready for a TUI discord client / ffmpeg / vlc.
- **Portal (minimal xdg-desktop-portal)** — any program asks the unix socket for a
  screenshot or a screencast; lft pops up a chooser (monitors or visible windows) and
  only the picked source is handed over. Audio always rides along with streams.
- **System clipboard** — text, files and images, exposed to every program on the machine
  via `lft clip` (unix socket) and OSC 52 from apps inside the terminal; `Ctrl+V` pastes
  text, quoted file paths, and images (rendered inline via the kitty protocol + path).
- **Transparency** — per-pane alpha blended over the background image.
- **Background image** — any PNG/JPEG, cover-scaled per monitor at startup.
- **Nerd Fonts** — font fallback chain: second font in `fonts` acts as the icon font.
- **Fast grid** — cells hold `Arc<str>` grapheme clusters and the grid is a row ring
  buffer: scrolling is O(changed rows) with zero heap traffic.
- **Minimal, maximal config** — no animations, no decorations: binds, rules, opacity,
  background, shell, autostart, borders, workspaces, renderer choice.

## Building

```sh
cargo build --release
# binary: target/release/lft
```

No dynamic GUI libraries are linked at build time: the GPU loader (`libEGL`/`libGL`),
DRM and everything else are either pure Rust or `dlopen`-ed at runtime, so the same
source cross-compiles cleanly to glibc/musl on x86_64, i686 (x86), armhf and arm64
(the nightly CI builds all eight targets).

## Running

```sh
usermod -aG video,input $USER   # once; re-login needed
./target/release/lft            # run from a real VT (Ctrl+Alt+F2 etc.)
```

lft takes over the current VT. Switch to another VT with `Ctrl+Alt+F3` to get back to a
console. If a DRM master cannot be acquired (e.g. another compositor owns the outputs),
lft falls back to `/dev/fb0` automatically.

## Workspaces and monitors

Each detected monitor is an independent workspace container (like a sway output):

| Keys | Action |
| --- | --- |
| `Alt+comma` / `Alt+dot` | focus previous / next monitor |
| `Alt+Shift+comma` / `Alt+Shift+dot` | send the focused pane to prev/next monitor |
| `Alt+1..9` | focus workspace N on the current monitor |
| `Alt+Shift+1..9` | send the focused pane to workspace N |

Rules can pin programs to a monitor (`[[rule]] monitor = 1`) — a spawned `btop` lands
on the second monitor even if you launched it from monitor 0. Panes never leave their
monitor when workspaces switch, and switching to an empty workspace never steals focus
to another monitor.

## Configuration

`~/.config/lft/lft.toml` (or `/etc/lft/lft.toml`, or `--config path`):

```toml
shell = "/bin/bash"
fonts = [
  "/usr/share/fonts/truetype/jetbrains/JetBrainsMono-Regular.ttf",
  "/usr/share/fonts/truetype/jetbrains/JetBrainsMonoNerdFont-Regular.ttf", # icons fallback
]
font_size = 14.0
background_image = "/home/user/wallpapers/mountains.jpg"
background_color = 0x14161a       # used if no image
opacity = 230                     # 0..255, 255 = opaque
gap = 4                           # cells between panes
master_count = 1
popup_size = 0.6                  # fraction of screen
border_width = 1                  # 0 disables the pane borders
border_color = 0x39435c
border_focused_color = 0x7aa2f7
# or equivalently (the [border] table wins when both are set):
# [border]
# width  = 2
# color  = 0x39435c     # unfocused panes
# active = 0x7aa2f7     # the focused pane
screenshot_dir = "~/Pictures"     # where Print/Ctrl+Print save PNGs
workspaces = 9                    # per monitor
gpu = "auto"                      # auto | on | off
max_fps = 60

autostart = ["some-daemon --flag"]

[[bind]]
key = "Ctrl+Alt+Return"
action = "spawn"                  # spawn | kill | focus_left | focus_right | focus_up
                                  # focus_down | popup | toggle_transparency | quit
                                  # focus_monitor | send_to_monitor | focus_workspace
                                  # send_to_workspace | screenshot | screenshot_region
                                  # paste | toggle_stream
command = ""                      # empty = default shell

[[rule]]                          # window rules by command basename
match = "btop"
monitor = 1                       # pin to the second monitor
opacity = 200
```

Default binds (overridable): `Ctrl+Alt+Return` spawn shell, `Alt+Q` kill pane,
`Alt+H/J/K/L` focus, `Alt+Return` popup, `Ctrl+Alt+O` toggle transparency,
`Print` interactive region shot, `Ctrl+Print` full-monitor screenshots,
`Ctrl+V` paste clipboard, `Ctrl+Alt+S` toggle the stream server,
monitor/workspace keys as in the table above, `Ctrl+Alt+Q` quit.

## Interactive screenshots (region select)

`Print` freezes the screen: the frame slightly whitens and stays frozen while the
system keeps running behind it. Then:

| Key | Action |
| --- | --- |
| `Space` | set point 1 ("точка 1") at the cursor |
| `arrows` | move the crosshair cursor (8 px; with `Shift` — 1 px) |
| `Enter` | grab the rect between point 1 and the cursor -> clipboard |
| `Esc` | cancel |

The grabbed region is stored as a PNG in the lft clipboard **and** saved to
`screenshot_dir/lft-shot-<unixtime>.png`. `Ctrl+Print` keeps the old behaviour
(full-monitor screenshots to disk, no dialog).

## Clipboard (system-wide, paste files/images into the terminal)

One clipboard holds text, file references or a PNG image. It is exposed to every
program on the machine over a unix socket (`$XDG_RUNTIME_DIR/lft-clipboard.sock`;
children of lft inherit `LFT_CLIP_SOCKET`), with a ready-made CLI client:

```sh
lft clip copy "text to share"    # set text
lft clip copyfile report.pdf     # set a file reference
lft clip copyimage shot.png      # set raw PNG bytes
lft clip paste                   # print contents (text / paths / raw PNG)
```

Apps running inside the terminal can set it the standard way with OSC 52
(`\x1b]52;c;<base64>\x07` — works from vim, tmux, etc.).

`Ctrl+V` pastes into the focused pane:

- **text** — written to the PTY as-is;
- **files** — shell-quoted absolute paths, ready for the command line;
- **image** — saved to `screenshot_dir/lft-pasted-<unixtime>.png`, rendered inline
  in the terminal via the kitty graphics protocol, and its path written to the PTY.

## Portal (minimal xdg-desktop-portal, demo-oriented)

Any program can request a screenshot or a screencast of the screen from the
portal socket (`$XDG_RUNTIME_DIR/lft-portal.sock`, override with `LFT_PORTAL_SOCKET`
or `[portal] socket`). lft pops up an in-compositor chooser listing **monitors and
visible windows**; you pick with `up`/`down` + `enter` (`esc` = refuse), and only
the picked source is handed to the requester:

```toml
[portal]
enabled = true       # serve the socket (default)
socket = ""          # override path
audio = true         # streams always carry audio
fps = 30             # JPEG frame rate cap
```

Requests (LF-terminated lines) and ready-made CLI clients:

```sh
lft portal screenshot out.png   # -> ok <w> <h> <len>\n + raw RGB8 (after you pick)
lft portal stream 5 frames/     # -> ok\n + LFTSTREAM2 binary (see src/portal.rs)
lft portal stream               # 5 s of JPEG frames + audio.pcm into ./
```

Stream wire format: header `"LFTSTREAM2"`, kind (`M` monitor / `W` window),
width, height, audio flag, 48000/2/16; then `'V'` JPEG and `'A'` PCM s16le
packets. The PCM comes from the same `[stream] audio_cmd` pipewire recorder —
**audio is always transmitted** with the video of whatever source you picked.

A future TUI discord client just connects to the portal socket and streams the
picked source; `lft clip` gives it the microphone-independent audio pipeline and
clipboard interop for free.

## Screenshots

`Ctrl+Print` (or any bind with `action = "screenshot"`) dumps the composited buffer of
every monitor into `screenshot_dir` as `lft-<unixtime>-m<N>.png` — exactly what is
on screen, wallpaper, transparency and borders included. `Print` runs the interactive
region selector described above.

## Screencast server (screen + audio streaming)

With `[stream] port = <n>` lft runs a small TCP server that streams **every monitor
as JPEG frames** plus **raw PCM audio** (s16le, 48 kHz, stereo) to any number of
clients — this is the building block for a future TUI discord client (screen share),
ffmpeg, vlc, or a simple remote viewer:

```toml
[stream]
port = 29500          # 0 = off (default); toggle at runtime with Ctrl+Alt+S
listen = "127.0.0.1"
fps = 30
jpeg_quality = 80
audio = true
# where the PCM comes from; the default records the mic:
audio_cmd = "pw-record --format=s16le --rate=48000 --channels=2 -"
# desktop audio (what you hear) instead of the mic — target a sink monitor:
# audio_cmd = "pw-record --target <sink-name>.monitor --format=s16le --rate=48000 --channels=2 -"
autostart = false     # true = start at launch
```

Wire format (all little-endian): header `"LFTSTREAM1"` magic, flags byte (bit0 =
audio), monitor count, fps, per-monitor width/height, audio params (48000/2/16).
Then packets: type byte (`'V'` JPEG video / `'A'` PCM audio), monitor index, u16
sequence, u32 length, payload. A minimal Python client is ~40 lines; frames decode
with any JPEG decoder, audio plays as raw `s16le 48000 Hz stereo`.

## Popup windows

A popup is a floating pane with its own PTY, centered on the focused monitor. The
spawned program presents its own UI (menus, prompts) via stdin/stdout — like
`fzf`/`dmenu` scripts. Wire it to a bind with `action = "popup"`.

## Testing without hardware

lft ships a headless mode that renders through the exact same pipeline (PTY threads,
vte grid, frame builder, GPU or CPU rasteriser) into PNG files — used by the CI-ish
checks and for development on machines without a framebuffer:

```sh
# 2 virtual 1920x1080 monitors, btop pinned to monitor 2 by a rule, snapshots
LFT_TEST_W=1920 LFT_TEST_H=1080 ./target/release/lft \
  --config test.toml --shot out --monitors 2 --test-ms 12000 --perf \
  --spawn "/bin/bash script.sh" \
  --spawn "btop" \
  --snap-after "4000:step1" \
  --key-after "5000:Alt+2" \
  --key-after "6500:Alt+1" \
  --key-after "8000:Alt+Shift+dot"
```

`--perf` prints per-frame composition statistics (avg/p95/max ms, fps, active
renderer, thread count). `cargo test` covers the parser (altscreen, kitty APC),
the DRM row-copy path and GPU-vs-CPU pixel parity.

Measured on a 2-core sandbox at 1920×1080 with a child continuously flooding
hundreds of lines per second (worst-case grid churn): the CPU raster averages
**4.6 ms/frame (~217 fps)**; the GPU path under llvmpipe (software GL, no real GPU
in the sandbox) averages ~40 ms/frame. On real hardware the GPU path draws the whole
frame in three batched draw calls and is expected to be far below the CPU path.

## Permissions checklist

| Path | Needed for | Group |
| --- | --- | --- |
| `/dev/dri/card*` | DRM/KMS multi-monitor output | `video` |
| `/dev/fb0` | framebuffer fallback output | `video` |
| `/dev/input/event*` | keyboard | `input` |

## Design notes

- **Threads**: one reader thread per PTY (I/O only, tiny critical sections), the main
  thread runs the `mio` (epoll) loop — keyboard + eventfd wakeups + a frame-pacing
  timer — and rasterisation is either GPU (single draw-stream) or rayon-parallel CPU
  (row bands, one worker per core).
- **Frame pipeline**: panes are snapshotted under a per-pane mutex into an intermediate
  `Frame` (wallpaper, solid quads, glyph quads with a persistent glyph atlas, kitty
  image quads); the same `Frame` feeds the GPU renderer and the CPU rasteriser, which
  guarantees identical output and makes the GPU path testable headlessly.
- **Robustness**: the glyph atlas dedups slots per (char, font) and grows on demand;
  pane output is parsed under a per-frame byte budget so a runaway child cannot stall
  the UI; all display backends degrade gracefully (DRM → fbdev → exit with a message).
- Grid cells store grapheme clusters (`unicode-width` semantics), fg/bg RGB,
  attributes and kitty image placements. No Tokio/async, no GBM/EGL build deps,
  no Cairo — by design.

## License

GPL-3.0-only. See [LICENSE](LICENSE).
