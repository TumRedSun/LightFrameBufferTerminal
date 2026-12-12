# LightFrameBufferTerminal (lft)

A lightweight Linux **framebuffer terminal emulator** — no X11, no Wayland, no compositor.
It draws straight into `/dev/fb0`, reads keyboards directly via `evdev`, and renders text
with `fontdue`. Tiling, per-pane transparency, a background image, Nerd Font icons,
kitty-protocol images and scriptable popup windows are all built in.

## Features

- **Direct framebuffer output** — `ioctl(FBIOGET_*V/FSCREENINFO)` + `mmap`, pixels packed per format
- **VT parsing** via `vte` (the same parser family as Alacritty), truecolor SGR, alt screen, cursor control
- **PTY per pane** — `openpty` + `fork` + `execvp`, `TERM=xterm-kitty`, `COLORTERM=truecolor`
- **kitty graphics protocol** — APC `_G...` messages, `a=T`/`a=p`/`a=d`, PNG/JPEG, chunked transfer (`m=1`)
- **Master/stack tiling** with gaps, keyboard focus navigation, centered popup panes
- **Transparency** — per-pane alpha blended over the background image
- **Background image** — any PNG/JPEG, cover-scaled at startup
- **Nerd Fonts** — font fallback chain: second font in `fonts` acts as the icon font
- **Minimal, maximal config** — no animations, no decorations: binds, rules, opacity, background,
  shell, autostart. That's it.

## Building

```sh
cargo build --release
# binary: target/release/lft
```

Only `libc` at runtime — no dynamic GUI libraries.

## Running

```sh
usermod -aG video,input $USER   # once; re-login needed
sudo ./lft                      # or run as your user if you are in video+input groups
```

lft takes over the current VT. Switch away with `Ctrl+Alt+F3` etc. to another VT to get back
to a console. If no `/dev/fb0` exists (pure DRM-only kernels), the DRM/KMS backend is planned;
the code is isolated behind the screen abstraction for that.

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

autostart = ["some-daemon --flag"]

[[bind]]
key = "Ctrl+Alt+Return"
action = "spawn"                  # spawn | kill | focus_left | focus_right | focus_up
                                  # focus_down | popup | toggle_transparency | quit
command = ""                      # empty = default shell

[[bind]]
key = "Alt+Return"
action = "popup"
command = "my-menu-picker"        # reads stdin, shows choices, prints the pick

[[rule]]                          # window rules by command basename
match = "htop"
opacity = 200
floating = false
monitor = 0
```

Default binds (overridable): `Ctrl+Alt+Return` spawn shell, `Alt+Q` kill pane,
`Alt+H/J/K/L` focus, `Alt+Return` popup, `Ctrl+Alt+O` toggle transparency,
`Ctrl+Alt+Q` quit.

## Popup windows

A popup is a floating pane with its own PTY, centered on screen. The spawned program
presents its own UI (menus, prompts) via stdin/stdout — like `fzf`/`dmenu` scripts.
A typical picker:

```sh
#!/bin/sh
# menu: show options, echo the chosen one
printf '\033[?1049h'
printf 'Option A\nOption B\nOption C\n'
```

Wire it to a bind with `action = "popup"` and read the result from the script's caller
(pipe or file), or just let the script do its job inside the popup.

## Permissions checklist

| Path | Needed for | Group |
| --- | --- | --- |
| `/dev/fb0` | framebuffer output | `video` |
| `/dev/input/event*` | keyboard | `input` |

## Design notes

- Single-threaded `mio` (epoll) event loop: one token per PTY master + keyboard + a 25 ms tick.
- Dirty-flag rendering: panes redraw only when their grid changed; one full-screen blit per frame.
- Grid cells store grapheme clusters (`unicode-width` + `unicode-segmentation` semantics),
  fg/bg RGB, attributes and kitty image placements.
- No Tokio/async, no GBM/EGL, no Cairo — by design.

## License

GPL-3.0-only. See [LICENSE](LICENSE).
