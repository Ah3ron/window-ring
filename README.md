# Window Ring

A Noctalia plugin that draws a dithered shimmer dot-field ring around the focused window on Hyprland, with particles flying between windows when focus changes.

## Requirements

- Hyprland (tested on 0.57)
- Noctalia with plugin API 59 or newer
- Rust toolchain (to build the companion binary)

## Build

```sh
make
```

This builds `target/release/window-ring` and copies it to `./window-ring`.

## Install

Link or copy this directory into Noctalia's local plugins directory, then enable **Window Ring** in the plugin settings:

```sh
ln -s "$PWD" ~/.local/share/noctalia/plugins/window-ring
```

Make sure the `window-ring` binary exists next to `plugin.toml` (run `make` after updating sources).

## How it works

- `service.luau` tracks the focused window geometry through Hyprland events and a fast geometry poll while the window is moving. It publishes the layer bounds and writes a small state file for the companion.
- `layer.luau` hosts one `pixelStream` view per output. The stream canvas is the whole output, so its size never changes and the ring never lags or stretches during window movement (including scrolling layouts).
- The Rust companion (`src/main.rs`) renders the animated dot ring and flight particles into shared-memory buffers and serves them to Noctalia over a Unix socket.

## Settings

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `cell` | int (2–8) | `3` | Grid cell size in layout pixels |
| `corner` | int (0–40) | `10` | Window corner radius in layout pixels |
| `speed` | double (0–3) | `1.0` | Shimmer animation speed multiplier (0 freezes it) |
| `fps` | int (15–144) | `60` | Maximum frame rate sent to the shell |
| `particles` | int (0–2000) | `620` | Number of dots flying between windows |
| `ink_mode` | select | `primary` | Theme color role for dots (`primary`, `on_surface`, `secondary`, `tertiary`, `custom`) |
| `ink_color` | color | `#F5E0DC` | Custom dot color when `ink_mode` is `custom` |
| `hide_fullscreen` | bool | `true` | Hide the ring while the focused window is fullscreen |
| `refresh_ms` | int (50–1000) | `200` | Idle geometry check interval |

## License

MIT
