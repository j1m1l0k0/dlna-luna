# DLNA-Luna

A UPnP/DLNA media server, SSDP discovery engine, control point and desktop application written in Rust.

DLNA-Luna indexes your local media library and shares it with DLNA clients (TVs, consoles, players),
discovers other devices on the local network, and can control DLNA renderers remotely - all from a
native desktop GUI with a system tray icon on Windows.

## Features

### Media server
- UPnP/DLNA MediaServer: device description, `ContentDirectory`, `ConnectionManager` and a
  browsable folder tree of the indexed library.
- Ranged HTTP streaming with configurable buffering and per-session limits.
- Stable device UUID, friendly name, model and manufacturer advertised over SSDP.

### Discovery
- SSDP advertising (`NOTIFY` alive/byebye) and active `M-SEARCH` discovery on the LAN.
- Automatic interface selection, or a fixed interface/address in the settings.
- Device registry with online/offline tracking, deduplicated by UDN.

### Control point
- Discovers MediaRenderers and sends media to them (`SetAVTransportURI` + `Play`).
- Play / Pause / Stop, seek, volume and mute, gated by the capabilities the device reports
  (including `GetCurrentTransportActions`).
- Compatibility handling for real-world renderers: retries on transient UPnP faults, Play
  fallback without the optional `Speed` argument, emulated pause (Stop + position resume) on
  devices without Pause, and tolerance for faults when the device is already in the requested state.

### Media library
- SQLite-backed index with incremental scans and a filesystem watcher.
- Metadata probing (native parser, or FFprobe when available).
- Multiple media directories, each with its own enabled/recursive flags.

### Streaming and transcoding
- Optional FFmpeg transcoding (H.264/AAC MP4 with fragmented-MP4 streaming flags).
- FFmpeg/FFprobe are downloaded automatically into `bin/` when missing (see below).

### Desktop application
- egui/eframe GUI: Dashboard, Network, Devices, Media Library, Folders, Streaming,
  Logs & Diagnostics and Settings.
- Draft configuration with validation, apply/revert, and live theme switching.
- In-app log viewer with filters and diagnostics export.
- **System tray on Windows**: right-click for a menu with the main actions (server start/stop,
  discovery refresh, playback controls, volume/mute, reindex, diagnostics, log export, every GUI
  page and Quit). Left-click toggles the window. Closing the window keeps the app running in the
  tray; use *Quit DLNA-Luna* to exit.

## Requirements

- Rust 1.85 or newer (stable).
- Windows 10/11 or Linux.
- FFmpeg/FFprobe are optional: when missing they can be downloaded automatically, or you can
  install your own and point the settings at them.

## Build

```sh
cargo build --release
```

The executable is written to `target/release/dlna-luna` (`dlna-luna.exe` on Windows).

## Releases

Pushing a version tag (`v*`) makes GitHub Actions build the Windows and Linux executables and
publish them as a GitHub Release with generated notes:

```sh
git tag v0.1.0
git push origin v0.1.0
```

## Run

```sh
./target/release/dlna-luna
```

```
USAGE:
    dlna-luna [OPTIONS]

OPTIONS:
    --config <PATH>    Use this configuration file (or directory)
    -h, --help         Show this help
    -V, --version      Show the version

ENVIRONMENT:
    RDLNA_CONFIG       Configuration file path (overridden by --config)
```

## First steps

1. Start DLNA-Luna. A default `config.toml` is created on first run.
2. Open **Folders** and add the directories that contain your media (recursive by default).
   The library is indexed in the background; **Media Library** shows the indexed items.
3. The media server starts automatically (`server.enabled = true`). Its address is shown on the
   Dashboard and in the sidebar, and it can be toggled at any time.
4. Open **Devices** to see DLNA devices discovered on the LAN.
5. Open **Streaming**, select a renderer, and send it an item from your library. Transport,
   seek, volume and mute controls are enabled according to what the device supports.
6. On Windows, the app also lives in the system tray - see above.

## Interface

| Page | Purpose |
| --- | --- |
| Dashboard | Server status, library counters, quick actions |
| Network | Interfaces, bind address, multicast diagnostics |
| Devices | Discovered UPnP devices, renderer selection |
| Media Library | Indexed items, per-item details, reindex |
| Folders | Add/remove media directories, recursion and watching |
| Streaming | Renderer control, transport, seek, volume, transcoding |
| Logs & Diagnostics | Live log view with filters, export, network checks |
| Settings | Full configuration editor with validation |

## Files and configuration locations

Configuration, database, logs and downloaded tools live together:

- **Windows**: `%APPDATA%\DLNA-Luna\` (`config.toml`, `library.sqlite3`, `logs\`, `bin\`)
- **Linux**: `~/.local/share/DLNA-Luna/`
- **Portable mode**: if a `config.toml` exists next to the executable, it is used instead
  (the data directory becomes that folder).
- `--config <path>` (or `RDLNA_CONFIG`) overrides both.

## Configuration

`config.toml` is created with defaults and can be edited in the GUI or by hand. Every section
and field is optional and falls back to its default. Main sections and defaults:

```toml
[server]
enabled = true                # start the HTTP/SSDP services with the app
friendly_name = "DLNA-Luna Media Server"
http_port = 8200
max_connections = 20

[network]
auto_interface = true
bind_address = "0.0.0.0"
ipv6_enabled = true
ssdp_enabled = true
ssdp_port = 1900
multicast_address = "239.255.255.250"
multicast_ttl = 2
advertise_interval_seconds = 900

[discovery]
enabled = true
interval_seconds = 30
timeout_seconds = 5
offline_after_seconds = 120
max_devices = 256

[library]
auto_scan = true
recursive = true
stability_delay_ms = 1500
max_file_size_mb = 0          # 0 = unlimited
# [[library.directories]]
# path = "D:\\Media"
# enabled = true
# recursive = true

[streaming]
buffer_size_kb = 1024
range_requests = true
transcoding_enabled = false
ffmpeg_path = "ffmpeg"
ffprobe_path = "ffprobe"
auto_download_ffmpeg = true
probe_timeout_seconds = 12
max_sessions = 20
transcode_video_bitrate_kbps = 4000
transcode_audio_bitrate_kbps = 192

[logging]
level = "info"
file_enabled = true
ui_lines = 2000

[ui]
dark_mode = true
start_page = "Dashboard"
```

## FFmpeg / FFprobe

When `ffmpeg`/`ffprobe` are not found, DLNA-Luna downloads official static builds into
`<data_dir>/bin` and adds that folder to `PATH` for the session:

- Windows: [gyan.dev](https://www.gyan.dev/ffmpeg/builds/)
- Linux: [johnvansickle.com](https://johnvansickle.com/ffmpeg/) (amd64 / arm64 / armhf)

Downloads are HTTPS-only, size-capped, streamed to disk with a logged SHA-256, and only the
`ffmpeg`/`ffprobe` members are extracted atomically. Set `auto_download_ffmpeg = false` to manage
the tools yourself.

## HTTP endpoints

While the server is running (default `http://<lan-ip>:8200/`):

- `/` - presentation page
- `/rootDesc.xml` - UPnP device description
- `/scpd/ContentDirectory.xml`, `/scpd/ConnectionManager.xml` - service descriptions
- `/ctl/ContentDirectory`, `/ctl/ConnectionManager` - SOAP control
- `/media/{id}` - media streaming (range requests supported)
- `/health` - JSON health check

## Testing

```sh
cargo test
```

The suite covers unit tests plus integration tests for streaming, the content directory,
SSDP discovery, networking and the control point (including a simulated renderer with
real-world quirks). 144 tests in total.

## Project structure

```
src/
  app.rs          startup, CLI, service runtime, command handling
  core/           configuration, shared state, events, errors
  network/        interface enumeration, multicast, diagnostics
  discovery/      SSDP, device descriptions, device scanner and registry
  dlna/           UPnP descriptions, SOAP, ContentDirectory, ConnectionManager
  server/         Axum HTTP server, media streaming, range requests
  library/        scanner, SQLite database, metadata, file watcher
  streaming/      sessions, renderer controller, transcoder, FFmpeg installer
  gui/            egui desktop application (pages, widgets, tray icon)
  utils/          logging, validation, time and icon helpers
tests/            integration suites (streaming, content directory, discovery,
                  network, control point)
```

## License

MIT.
