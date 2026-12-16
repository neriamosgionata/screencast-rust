# screenshare

A small, resource-focused Miracast (Wi-Fi Display) sender for Linux, built for
casting this PC's screen and audio to a Fire TV's built-in **Display Mirroring**
receiver. No app is needed on the TV.

The PC-side control plane is Rust; GStreamer (via `gstreamer-rs`) is used only
for the media graph (PipeWire capture, VA-API H.264, AAC, MPEG-TS, RTP).

## How it works

```
Fire TV (Display Mirroring)  <-- Wi-Fi Direct (P2P)  -->  NetworkManager / wpa_supplicant
                                                            ^
Rust control plane:
  discovery -> peer selection -> xdg portal capture -> audio routing ->
  P2P connect -> RTSP (WFD M1-M16) server -> media supervision -> cleanup
                                                            |
Media pipeline (GStreamer, driven from Rust):
  pipewiresrc -> videorate -> vapostproc (GPU scale + letterbox + CSC, add-borders=true)
  -> vah264enc (VA-API, CBR, 1s GOP, constrained baseline, no B-frames) --\
  pulsesrc (cast sink monitor) -> aresample -> aconv -> avenc_aac --+-> mpegtsmux
  (PIDs 0x1011 video / 0x1100 audio, alignment=7) -> rtpmp2tpay (PT 33, mtu=1400,
  auto-header-extension=false) -> udpsink (sync=true, max-bitrate paced at
  1.15x stream budget, qos-dscp=34 AF41)
```

* One clock pipeline, MPEG-TS PTS/PCR for A/V sync; no RTP retransmission,
  no latency-hiding 500 ms budget.
* Audio is routed automatically: a temporary null sink becomes the default
  sink and running playback streams are moved to it, so the TV receives the
  system mix and the laptop is silent while casting. Everything is restored on
  stop.
* Hardware H.264 only (`vah264enc`). There is intentionally no silent software
  encoder fallback.

## Requirements

* Linux with GNOME Wayland + `xdg-desktop-portal` ScreenCast (tested on Ubuntu
  26.04 with portal v5), PipeWire + `pipewire-pulse`, `pactl`.
* NetworkManager-managed Wi-Fi with P2P support and `wpa_supplicant` compiled
  with `CONFIG_P2P`/Wi-Fi Display (the test PC: MediaTek MT7922, wpa_supplicant
  2.11, NM 1.54).
* GStreamer 1.28 with `pipewiresrc`, `vapostproc`, `vah264enc`, `h264parse`,
  `pulsesrc`, `avenc_aac`, `mpegtsmux`, `rtpmp2tpay`, `udpsink`.
  Build-time headers: `libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev`
  (plus `pkg-config`).
* Fire TV in **Settings > Display & Sounds > Enable Display Mirroring**
  (or hold Home > Mirroring) and left on that screen while connecting.
* UFW or another firewall: allow inbound TCP 7236 on the `p2p-*` interface if
  enabled. On this PC UFW is disabled (`/etc/ufw/ufw.conf` `ENABLED=no`).

## Build

```bash
cargo build --release
```

## Usage

```bash
# Cast interactively: a GTK popup asks for the Fire TV when several are found
# and lets you choose the stream resolution (1080p60 default in the list)
./target/release/screenshare

# Skip the popups by choosing explicitly (sink name or MAC substring, mode, bitrate)
./target/release/screenshare --sink "Fire TV" --mode 1080p60 --bitrate 16000
./target/release/screenshare --sink "Fire TV" --mode 1080p30
./target/release/screenshare --mode 720p60
./target/release/screenshare --no-audio
./target/release/screenshare --av-offset-ms 64      # adjust A/V sync if needed

# Diagnostics (no TV needed)
./target/release/screenshare doctor                 # dependency / P2P / portal checks
./target/release/screenshare selftest --seconds 3   # synthetic H.264/AAC -> RTP -> TS validation
./target/release/screenshare capture-selftest       # real portal capture, no TV (opens share dialog)
./target/release/screenshare list                   # discover sinks (TV in mirroring mode)

# Extra logs
./target/release/screenshare -v
```

Interactive selection:

* When **more than one** Wi-Fi Display sink is discovered and `--sink` is not
  given, a native GTK popup (via `zenity`) lists the found TVs and waits for
  your choice. Cancelling exits cleanly without touching network/audio state.
* **Resolution choices are linked to the actual TV capability.** When
  `--mode` is omitted, the resolution popup lists **only progressive modes that
  the Fire TV itself advertised** in its WFD M3 capability response, using the
  valid WFD R1 tables (CEA indices 0–16, VESA 0–28, HH 0–11; interlaced CEA
  modes excluded), ordered with the common modes first and the rest by pixel
  rate. Modes the TV does not support never appear in the popup.
* **Current PC screen resolution is recommended at the top.** The popup text
  shows the captured monitor's actual resolution (from the portal stream
  properties, e.g. `PC screen: 2560x1600`). The best matching TV-supported mode
  is placed first and labelled `(recommended)` — e.g. for a 2560×1600 panel and
  this Fire TV: `1920x1080p60 (16 Mbit/s) (recommended)`.
  * If the TV supports a mode with exactly the screen's width and height, the
    highest-refresh-rate exact match is recommended.
  * Otherwise the highest-resolution TV-supported mode (then highest fps) is
    recommended.
* How the popup gets the real capabilities:
  * Every live M3 exchange is saved per TV (keyed by its Wi-Fi Direct MAC) in
    `~/.cache/screenshare/tv_caps.json` (or `$XDG_CACHE_HOME/screenshare/`).
  * On the next cast to a known TV, the resolution popup is shown right after
    the GNOME capture dialog using that TV's cached capabilities and the chosen
    monitor's current resolution; the live M3 response still re-validates the
    selection and refreshes the cache.
  * On the first cast to an unknown TV, the handshake pauses after the live M3
    response, the popup appears with that TV's real modes, and the selection is
    applied before M4. If the TV times out while you choose, the capabilities
    have already been cached, so the next run shows the popup before connecting
    and completes the handshake immediately.
* The TV picker appears only when several Wi-Fi Display sinks are discovered
  and `--sink` was not given. TV and resolution pickers are separate popups,
  because the resolution list depends on the TV's M3 capabilities.
* `--mode` accepts aliases (`1080p60`, `1080p30`, `720p60`, `720p30`, `480p60`)
  or exact labels like `1920x1080p60` / `1680x1050p60`. `--mode` and `--sink`
  skip the corresponding popup entirely, so the tool can still be scripted.
  If the resolution popup cannot be shown (no `zenity`/GUI), the best
  TV-supported mode is used with a warning.

The app covers all 54 progressive modes in the WFD R1 tables: CEA Table 34
(indices 0–16; 13 progressive), VESA Table 35 (indices 0–28; 29 modes) and HH
Table 36 (12 modes). A mode is selectable only if the TV's M3 bitmap advertises
its bit; `--mode` requests are validated against the same bitmaps. Interlaced
CEA modes (720x480i60, 720x576i50, 1080i50/60) are not supported because the
capture/encode pipeline is progressive-only.

Note: the Fire TV's M3 masks contain reserved high bits (`CEA ffffffff`,
`VESA cfffffff`). Treating those as 4K/2560 modes is wrong for WFD R1 and led
to a live failure where 2560x1440p60 was accepted at M4 but the TV never sent
SETUP. The tables now follow the R1 spec strictly; this Fire TV therefore
advertises 53 progressive modes and its maximum resolution/refresh is
1920x1080p60.
Bitrate defaults for the five common modes: 1080p60=16000, 1080p30=10000,
720p60=7000, 720p30=4000, 480p60=2000 kbit/s; other modes use a
bits-per-pixel heuristic capped at 20000 kbit/s (override with `--bitrate`).

Stop with `Ctrl+C` (SIGINT) or SIGTERM; cleanup stops the media pipeline,
closes the portal session, restores the audio sink, and deactivates/deletes the
temporary NetworkManager P2P profile.

## Live verification on the target PC + Fire TV

* Real cast verified live: NetworkManager P2P activation to the Fire TV,
  GNOME portal capture, audio routed to the temporary sink, full WFD RTSP
  M1–M7 handshake and M16 keep-alives (sink answered 200 OK), 720p60 at
  ~7.4 Mbit/s and 1080p60 at ~16.6 Mbit/s, both at ~60.0 video fps / 46.8 AAC
  fps with no stalling. The 1080p60 session ran >4 minutes continuously.
* Measured while casting 720p60: ~48.8% of one core, RSS ~148 MB (20 threads).
* Ctrl+C/SIGINT cleanup was verified live: pipeline stopped, portal session
  closed, default audio sink restored, temporary cast sink unloaded, P2P
  connection deactivated and no temp profile/sink/interface left behind.
* Capture path note: the GNOME portal node is natively the monitor's full
  resolution (2560×1600 BGRx up to 165 Hz on this laptop). `intervideosink`/
  `intervideosrc` decouples `pipewiresrc` from the WFD output caps, then
  `videorate` + `vapostproc add-borders=true` scales/letterboxes/colour-converts
  on the GPU directly into VA memory consumed by `vah264enc`, preserving the
  16:10 aspect ratio inside 16:9 without stretching and avoiding a CPU
  `videoscale` pass. Optimisation measured with the same synthetic 2560×1600
  BGRx@60 capture-to-1080p60 chain across repeated runs: CPU dropped from
  **~73–79% to ~38–41% of one core** (~45–50% lower CPU) while the iGPU (VA-API
  encoder) busy rose only from ~14–15% to ~17–20%, i.e. the scaling work moves
  to the otherwise idle iGPU.
* Black-flicker fix: `intervideosrc` defaults to injecting black frames after a
  1 second buffer timeout, which caused occasional whole-screen black flashes
  when capture briefly stalled. The pipeline now sets
  `timeout=18446744073709551615` (disabled), and a regression unit test asserts
  that value is present in the portal pipeline description.

## Network optimisation

WFD packetisation was already at the protocol minimum and remains so:
* every RTP datagram carries the maximum 7 MPEG-TS packets (1316 B payload;
  0 partial packets), RTP header = 0.90% of payload, UDP/IPv4 = 2.1%, no RTP
  extensions/CSRC/padding, no null TS stuffing; total wire rate is ~3% over the
  configured video+audio bitrate (RTP PT 33 is fixed by WFD).
* The problem was **burstiness**: each 60 fps video frame was emitted as a
  ~25-packet instant burst. On the synthetic 1080p60 chain (16 Mbit/s video +
  128 kbit/s AAC) the old `udpsink` produced up to **49 KB in a 1 ms window**,
  with 70% of 4 ms bins empty and inter-packet gaps up to 17–33 ms, which fills
  Wi-Fi queues and can trigger aggregation/retry spikes.

Changes:
* `udpsink` now uses `sync=true async=false` with `max-bitrate` set to
  `(video_kbit + audio_kbit + 64) * 1.15` kbit/s (15% headroom above the real
  stream payload budget) so RTP packets are spread over each frame interval
  instead of burst-sent, while average throughput stays unchanged.
* IP QoS marking `qos-dscp=34` (AF41) on RTP packets (Wi-Fi WMM prioritisation).
* Explicit `mtu=1400` (7 TS packets/RTP) and `auto-header-extension=false` on
  `rtpmp2tpay` to pin the zero-extension overhead.

Measured with the same synthetic 2560×1600@60 -> 1080p60 workload:

| Metric | Before | After |
|---|---|---|
| Avg UDP payload rate | 16.45 Mbit/s | 16.49 Mbit/s (unchanged, 0 RTP gaps) |
| Max burst in 1 ms | 49.1 KB | **4.0 KB** (~12× lower) |
| Max burst in 5 ms | 49.1 KB | **13.3 KB** |
| Max inter-packet gap | 16.8–33.4 ms | **7.8 ms** |
| Empty 4 ms bins | 70.0% | **5.7%** |
| TS packets/RTP packet | 7 (100%) | 7 (100%) |

`selftest --seconds 4` with the new paced `udpsink`: 59.9 video fps, 7.48 Mbit/s
RTP, zero RTP sequence gaps — PASSED.

## Measured offline on the target PC

* `cargo test`: 49 tests covering WFD IE parsing, M3/M4 negotiation and
  descriptor compatibility, RTSP framing, the full RTSP M1-M7 + IDR + TEARDOWN
  state machine against a fake sink, and a loopback RTP/MPEG-TS pipeline test
  (validates PT 33, <=7 TS packets/RTP datagram, PIDs 0x1011/0x1100, monotonic
  PCR/PTS, zero RTP sequence gaps).
* `selftest --seconds 5`: 59.9 video fps, 46.7 AAC fps, 7.46 Mbit/s RTP,
  zero sequence gaps, 100 PCR updates (monotonic); process CPU ~19% of one core
  **including** the test pattern generator, UDP receiver and byte-level
  validator; peak RSS ~125 MB including GStreamer libraries and VA driver.
  (The real cast process does not run the generator or receiver.)

## Known limits / notes

* DRM/protected video may render black on the TV depending on the app/browser.
* Only the whole monitor (embedded cursor) is captured, not individual windows.
* If 5 GHz infrastructure Wi-Fi and 2.4 GHz Wi-Fi Direct sharing one radio
  causes stutter on your AP, connect the laptop to the 2.4 GHz AP band (or use
  Ethernet for internet) so the radio can coexist. The included status line
  reports fps and bitrate every 2 seconds to make this visible.
* Audio is 2-channel AAC-LC 48 kHz at 128 kbit/s. LPCM is not implemented.
* Wi-Fi Direct role negotiation uses NetworkManager's default (GO intent 7);
  the Fire TV's Display Mirroring receiver is expected to become group owner.
