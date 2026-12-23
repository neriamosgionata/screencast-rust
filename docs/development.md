# Development & testing

## Tested environment

- Ubuntu 26.04.1 LTS, GNOME Wayland, xdg-desktop-portal ScreenCast v5, PipeWire 1.6.2
- Rust 1.97.1
- GStreamer 1.28.2 (VA plugin: `vapostproc`, `vah264enc`)
- AMD Radeon 780M iGPU + RX 7600 dGPU (VA-API)
- MediaTek MT7922 Wi-Fi 6E, NetworkManager 1.54.3, wpa_supplicant 2.11
- Fire TV Stick in Display Mirroring mode

## Build

System packages (Ubuntu names):

- `cargo`/Rust toolchain
- `pkg-config`
- `libgstreamer1.0-dev` and `libgstreamer-plugins-base1.0-dev` (build-time headers for `gstreamer-rs`; glib/gio/etc. come in as dependencies)
- Runtime tools: GStreamer 1.28 plugins providing the elements below, PipeWire + `pipewire-pulse`, `pactl`, `zenity`, NetworkManager + `wpa_supplicant` with P2P/WFD support.

Required GStreamer runtime elements for live casting: `pipewiresrc`, `videorate`, `vapostproc`, `vah264enc`, `h264parse`, `pulsesrc`, `audioresample`, `audioconvert`, `avenc_aac`, `mpegtsmux`, `rtpmp2tpay`, `udpsink`. Self-tests additionally use `videotestsrc` and `audiotestsrc`. `screenshare doctor` reports any missing element.

```bash
cargo build            # debug
cargo build --release  # release binary: target/release/screenshare
```

The release profile uses thin LTO, single codegen unit, stripped symbols and abort-on-panic. Binary size is ~3.5 MB.

## Tests and diagnostics

```bash
cargo test                          # 49 unit/integration tests
./target/release/screenshare doctor # deps, audio, NM P2P device, portal, P2P ifaces, UFW
./target/release/screenshare selftest --seconds 5   # synthetic pipeline -> localhost RTP -> validation
./target/release/screenshare capture-selftest       # real portal capture -> localhost RTP (opens share dialog, no TV)
./target/release/screenshare list --timeout 12      # discover Fire TV/WFD sinks
./target/release/screenshare -v                     # verbose debug logs to stderr
```

Test coverage (`cargo test`):

- `wfd::ie`: WFD source IE round-trip; peer sink/dual-role IE parsing with/without vendor OUI header; source/empty rejection.
- `wfd::params`: M3 parsing (RTP ports, video/audio codecs, IDR flag), 54-mode progressive table (CEA/VESA/HH), reserved-bit rejection, M4 descriptor bit placement per table, mode aliases/exact labels, bitrate defaults, capability raw round-trip.
- `wfd::rtsp`: request/response encode/decode, body/Content-Length handling, incremental partial frames, back-to-back messages, LF-only tolerance, header case-insensitivity, oversized frames rejected.
- `rtsp_server`: full fake-sink handshake — M1/M2, M3 capability event + oneshot selection, M4/M5, SETUP/PLAY, IDR request, TEARDOWN; M2-before-M1-response ordering; M4 error status; sink disconnect during handshake/streaming; transport port parsing variants; session id format.
- `picker`: recommended mode logic (exact screen match, non-exact fallback, no screen info), TV-filtered ordering, zenity args/labels with `(recommended)`, parsing marked/unmarked selections, sink picker parsing.
- `caps_cache`: key normalization and cached capability parsing/selection.
- `media`: pipeline description checks (WFD PIDs, alignment, key encoder properties, immediate `udpsink` delivery without `max-bitrate` pacing, `mtu=1400`, no header extensions, QoS DSCP, DMA-BUF portal capture with no inter-video elements, GPU `vapostproc` caps/no `videoscale`) and a loopback integration test that runs synthetic H.264/AAC to a local UDP socket and validates RTP PT 33, ≤7 TS packets/datagram, PIDs 0x1011/0x1100, monotonic PCR/video PTS/audio PTS and zero sequence gaps.
- `selftest` validator: offline synthetic pipeline test.

## Source layout

| Path | Contents |
|---|---|
| `src/main.rs` | CLI (`clap`), subcommands (`list`, `doctor`, `selftest`, `capture-selftest`), logging. |
| `src/session.rs` | Cast orchestration, picker resolution flow, portal/audio/P2P/RTSP/media supervision, stats, cleanup. |
| `src/portal.rs` | xdg-desktop-portal ScreenCast D-Bus session and stream size extraction. |
| `src/audio.rs` | `pactl` null-sink routing/restoration. |
| `src/nm.rs` | NetworkManager D-Bus Wi-Fi P2P discovery/connection/teardown. |
| `src/iface.rs` | `getifaddrs` P2P interface IPv4 lookup. |
| `src/wfd/` | WFD IE, mode/capability negotiation (`params.rs`), RTSP framing (`rtsp.rs`). |
| `src/rtsp_server.rs` | Async WFD RTSP session state machine and events. |
| `src/media.rs` | GStreamer pipeline builder, probes, stats, bus polling, keyframe forcing. |
| `src/picker.rs` | `zenity` popup builder/parser and recommended-mode ordering. |
| `src/caps_cache.rs` | Per-TV raw M3 capability JSON cache. |
| `src/selftest.rs` | Synthetic and real-capture localhost validation. |

See [Architecture](architecture.md) for module contracts and protocol details, and [Performance](performance.md) for optimization measurements.

## Debugging notes

- Logs go to stderr. Use `-v` or `RUST_LOG=screenshare=debug` (e.g. `RUST_LOG=screenshare=debug ./target/release/screenshare`); the tracing filter defaults to `screenshare=info,warn` (verbose: `screenshare=debug,warn`).
- Hidden diagnostic flag: `--test-pattern` casts synthetic video/audio instead of the portal capture (no portal dialog/audio routing).
- TV capability cache: `$XDG_CACHE_HOME/screenshare/tv_caps.json` or `~/.cache/screenshare/tv_caps.json`. Deleting it forces a live M3 capability pickup on the next cast.
- Test/benchmark helper scripts are not part of the repo; measurements in [Performance](performance.md) were taken by launching GStreamer pipelines with `gst-launch-1.0` and sampling process CPU ticks (`/proc/<pid>/task/*/stat`) and `gpu_busy_percent`.
- Hidden pitfalls handled by tests: NetworkManager D-Bus property is `WfdIEs` (not `WfdIes`); Fire TV M3 masks set reserved high bits that must not be interpreted as 4K/2560 modes; `udpsink sync=true max-bitrate=...` paces every byte at the cap and queues large keyframe bursts (do not use it for this low-latency live stream); `udpsink` needs `buffer-size=1048576` so the 1-second keyframe burst does not overflow the default 208 KiB Linux socket send buffer and get dropped as `UdpSndbufErrors`; the GNOME portal capture must negotiate `memory:DMABuf` because Mutter 50.1 SHM screencast stalls during fullscreen direct scanout; on multi-GPU systems the VA postproc/encoder must use the same render node as GNOME Shell (elements `varenderDnnnpostproc`/`varenderDnnnh264enc`; wrong GPU causes PipeWire "no more input formats" because DRM modifiers differ; override with `SCREENSHARE_VA_DEVICE`); Mutter's damage-driven screen cast needs `pipewiresrc keepalive-time` at half the target frame interval to avoid sparse-burst / `videorate` catch-up drops; an aged-out NetworkManager P2P peer object must be re-resolved by MAC before connecting after waiting on portal/popup dialogs.

## Git

Remote: `git@github.com:neriamosgionata/screencast-rust.git` (branch `main`). `.serena/` local tooling files are ignored in `.gitignore`.
