# Usage

## Requirements

- **Linux with GNOME Wayland** and `xdg-desktop-portal` ScreenCast support (tested on Ubuntu 26.04, portal v5).
- **PipeWire** with `pipewire-pulse` and the `pactl` command.
- **NetworkManager-managed Wi-Fi with P2P support** and `wpa_supplicant` built with `CONFIG_P2P` / Wi-Fi Display support. Tested with a MediaTek MT7922, NetworkManager 1.54.3 and wpa_supplicant 2.11.
- **GStreamer 1.28** with these elements: `pipewiresrc`, `videorate`, `h264parse`, `pulsesrc`, `audioresample`, `audioconvert`, `avenc_aac`, `mpegtsmux`, `rtpmp2tpay`, `udpsink`, plus VA-API postproc and H.264 encoder elements (`vapostproc`/`vah264enc`, and on multi-GPU systems the per-render-node `varenderDnnnpostproc`/`varenderDnnnh264enc` variants which the app selects automatically to match GNOME Shell's GPU). The offline self-tests additionally use `videotestsrc` and `audiotestsrc`.
- **VA-API H.264 hardware encoding** (`vah264enc`). Software encoding is not used.
- **Fire TV** in Display Mirroring mode: **Settings → Display & Sounds → Enable Display Mirroring** (or hold **Home → Mirroring**). Leave that waiting screen open while connecting.
- **`zenity`** for the TV and resolution popups. It is preinstalled on Ubuntu.
- **Firewall:** if UFW or another firewall is enabled, allow inbound TCP port **7236** on the `p2p-*` interface (see [Troubleshooting](troubleshooting.md#the-fire-tv-never-connects-rtsp-port-7236)).
- For building: `cargo`/Rust and the GStreamer development headers listed in [Development](development.md#build).

## Quick start

```bash
cargo build --release
./target/release/screenshare
```

1. Put the Fire TV on its **Display Mirroring** waiting screen.
2. Run the command on the PC.
3. Pick your TV if more than one is discovered.
4. Approve the GNOME screen-share dialog (choose the monitor you want to share).
5. Pick the stream resolution in the popup (the best supported mode is marked **(recommended)**).
6. Press **Ctrl+C** in the terminal to stop casting.

Cleanup is automatic: the media pipeline stops, the portal session closes, audio is restored to the previous sink and playback streams are moved back, and the temporary Wi-Fi Direct connection/profile is removed.

## Interactive popups

### TV picker

- Shown only when **more than one** Wi-Fi Display sink is discovered and `--sink` was not given.
- Lists the found Fire TVs (name and MAC address).
- Cancelling exits cleanly without touching audio or network state.
- `--sink <name or MAC substring>` skips this popup.

### Resolution picker

- Shown when `--mode` is omitted.
- **Only modes actually advertised by the connected TV** in its WFD M3 capability response are listed (using the valid WFD R1 tables: CEA indices 0–16, VESA 0–28, HH 0–11; interlaced CEA modes are excluded).
- The popup text shows the current resolution of the monitor being captured, e.g. `PC screen: 2560x1600`.
- The best matching TV-supported mode is placed first and labelled **(recommended)**:
  - If the TV supports a mode with exactly the screen's width and height, the highest-refresh-rate exact match is recommended.
  - Otherwise the highest-resolution TV-supported mode (then highest fps) is recommended. For a 2560×1600 screen with a Fire TV that does not advertise 2560×1600, this is typically `1920x1080p60 (16 Mbit/s) (recommended)`.
- Common modes come first after the recommended mode, then the remaining TV-supported modes by pixel rate.
- Cancelling exits cleanly before connecting to the TV's media session.

### How the popup knows the TV's capabilities

- Every real M3 exchange is saved per TV (keyed by its Wi-Fi Direct MAC address) in `~/.cache/screenshare/tv_caps.json` (or `$XDG_CACHE_HOME/screenshare/tv_caps.json`).
- The cache stores the raw `wfd_video_formats` and `wfd_audio_codecs` values plus the IDR-request flag; it is refreshed on every connection and re-validated against the live M3 response.
- **Known TV (cached capabilities):** after the GNOME capture dialog, the resolution popup appears immediately using that TV's cached capabilities and the chosen monitor's current resolution. The live M3 response still verifies the selected mode before M4.
- **First ever connection to a TV:** the handshake pauses after the live M3 response, the resolution popup appears with that TV's real modes, and the selection is applied before M4. If the TV times out while you are choosing, the capabilities were already cached, so the next run shows the popup before connecting and completes the handshake without pausing.
- **No GUI picker available:** if `zenity` cannot run, a single TV uses the best TV-supported mode and logs a warning; multiple TVs require `--sink`.

## Command-line reference

### Casting (default command)

```bash
screenshare [OPTIONS]
```

| Option | Description |
|---|---|
| `--sink <NAME_OR_MAC>` | Pick the sink by advertised name or MAC substring. Omit to auto-select when one sink is found or show the TV picker when several are found. |
| `--mode <MODE>` | Video mode: alias such as `1080p60`, `1080p30`, `720p60`, `720p30`, `480p60`, or an exact label such as `1920x1080p60` or `1680x1050p60`. Omit to choose from the TV-supported resolution popup. |
| `--bitrate <KBPS>` | Video bitrate in kbit/s (`500`–`50000`). Defaults depend on the mode (see below). |
| `--no-audio` | Stream video only (no audio routing, no AAC stream, M4 advertises `wfd_audio_codecs: none`). |
| `--av-offset-ms <MS>` | Shift audio timestamps in milliseconds; positive delays audio relative to video, negative advances it. Useful if lip-sync needs tuning. |
| `--discover-timeout <SECONDS>` | How long to wait for the Fire TV to appear in Wi-Fi Direct discovery (default `30`, range 1–120). |
| `-v`, `--verbose` | Enable verbose/debug logging. |

`--sink` and `--mode` skip their corresponding popup, so the tool can be scripted. Requested modes are still validated against the TV's M3 capability bitmaps.

### Subcommands

| Command | Description |
|---|---|
| `screenshare list [--timeout SECONDS]` | Discover Wi-Fi Display sinks in Display Mirroring mode and print them (default timeout 12 s, stops shortly after finding peers). |
| `screenshare doctor` | Check GStreamer elements, audio (`pactl`), NetworkManager P2P device, portal availability, active P2P interfaces and UFW state. |
| `screenshare selftest [--seconds N]` | Validate the synthetic H.264/AAC → MPEG-TS → RTP pipeline on localhost without a TV, portal or audio routing. |
| `screenshare capture-selftest [--seconds N]` | Validate the real portal screen capture + audio monitor path on localhost without a TV (opens the GNOME screen-share dialog). |

`--test-pattern` is a hidden diagnostic flag for casting a synthetic test pattern instead of the screen.

## Modes and bitrates

The app implements the **54 progressive modes** of the WFD R1 tables:

- CEA Table 34: indices 0–16 (13 progressive modes; interlaced entries are not supported).
- VESA Table 35: indices 0–28 (29 modes, including `1680x1024p60` at index 25 and `1920x1200p30` at index 28).
- HH Table 36: 12 modes.

A mode is selectable only if the TV's M3 bitmaps advertise its bit. The Fire TV's M3 masks contain reserved high bits (`CEA ffffffff`, `VESA cfffffff`, `HH ffffffff`); these are **not** treated as 4K/2560 modes. This Fire TV therefore advertises **53 progressive modes** with a maximum of **1920x1080p60**.

Default video bitrates:

| Mode | Default bitrate |
|---|---|
| `1920x1080p60` | 16000 kbit/s |
| `1920x1080p30` | 10000 kbit/s |
| `1280x720p60` | 7000 kbit/s |
| `1280x720p30` | 4000 kbit/s |
| `640x480p60` | 2000 kbit/s |
| Other supported modes | `width × height × fps × 0.13` bits/s, rounded to 500 kbit/s, clamped to 1500–20000 kbit/s |

Override with `--bitrate`. Modes whose bit is not advertised by the TV fail negotiation with the TV's supported list.

## What is captured and how audio is handled

- Capture uses the xdg-desktop-portal ScreenCast session with source type **monitor** and **embedded cursor**, single stream. The GNOME dialog lets you pick which monitor; the whole monitor is mirrored, not individual windows.
- While casting, a temporary null sink becomes the default output and currently playing streams are moved to it, so the TV receives the full system mix and the PC stays silent.
- On stop, the previous default sink is restored, streams still on the temporary sink are moved back, and the temporary sink module is unloaded.
- Audio is encoded as 2-channel AAC-LC, 48 kHz, 128 kbit/s. LPCM is not implemented.
- `--no-audio` disables audio routing and audio streaming entirely.

## Known limits and notes

- Only the **whole monitor** is captured; window-only capture is not implemented.
- Protected/DRM video may show black on the TV depending on the app/browser.
- Hardware H.264 encode is required; there is no silent software encoder fallback.
- If 5 GHz infrastructure Wi-Fi and 2.4 GHz Wi-Fi Direct sharing one radio causes stutter on your AP, connect the laptop to the 2.4 GHz AP band (or use Ethernet for internet) so the radio can coexist. The status line reports fps and bitrate every 2 seconds to make this visible.
- Wi-Fi Direct role negotiation uses NetworkManager's default GO intent (7); the Fire TV's Display Mirroring receiver is expected to become group owner.
- Live casting was verified against a Fire TV Stick; the capability-linked resolution picker/recommendation and the latest CPU/network optimizations are covered by unit tests, loopback probes and offline self-tests, while a fresh live soak on the final pipeline is still pending. See [Performance](performance.md) for the exact verification status.
