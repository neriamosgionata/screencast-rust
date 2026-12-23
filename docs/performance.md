# Performance & optimization notes

## CPU / GPU optimization

### What profiling showed

The original capture pipeline used a CPU `videoscale` pass to scale the GNOME portal frame (2560×1600 BGRx on the test laptop) down to the WFD output mode before `vapostproc` converted it to NV12/VAMemory for `vah264enc`.

On a synthetic capture-to-1080p60 chain (2560×1600 BGRx@60 → videorate → capsfilter 1920×1080@60 → vapostproc → queue → `vah264enc` 16 Mbit/s → h264parse → fakesink):

- Full old chain: **~73–79% of one core**.
- Scale/colour-conversion alone (`videoscale` + `vapostproc`, no encoder): **~71% of one core**.
- Encoder-only (NV12 direct): ~16% of one core (includes the synthetic source cost).
- iGPU (VA-API) was mostly idle (~14–15% busy).

### Change

The portal pipeline now lets **VA-API VPP do scaling, aspect-preserving borders and colour conversion on the GPU**:

```
pipewiresrc (DMA-BUF) -> videorate
  -> vapostproc add-borders=true
  -> video/x-raw(memory:VAMemory),format=NV12,width=W,height=H,framerate=F/1
  -> queue (leaky, 2 buffers) -> vah264enc -> h264parse -> ...
```

- No CPU `videoscale` element in the live pipeline.
- `vapostproc` outputs VA memory directly so the encoder consumes it without an extra system-memory copy.
- `add-borders=true` preserves the 16:10 desktop aspect inside a 16:9 WFD mode (no stretching).
- `videoscale` was removed from the required-elements check; a regression unit test asserts the portal pipeline uses `vapostproc add-borders=true`, `VAMemory` NV12 caps, and no `videoscale`.

### Measured result

Repeated runs of the same synthetic workload, measuring the process's own CPU time from `/proc/<pid>/task/*/stat` (summed threads) and sampling `/sys/class/drm/card*/device/gpu_busy_percent`:

| | CPU (one core) | iGPU busy (card2) |
|---|---|---|
| Before (`videoscale` → `vapostproc` → `vah264enc`) | 72.8% / 74.0% / 78.7% | ~14–15% |
| After (`vapostproc add-borders` → `vah264enc`) | **37.7% / 40.6% / 38.4%** | ~17–20% |

CPU usage dropped **~45–50%**; scaling work moved to the otherwise idle iGPU for a few percent extra iGPU busy. The synthetic `videotestsrc` generation itself is a large part of the remaining CPU in this benchmark (the live capture source is Mutter via PipeWire, not a software test-pattern generator). `card0` busy in samples was background GPU load from other desktop processes, not this app.

## Capture path: black-flicker and fullscreen-freeze fixes

The original pipeline used `intervideosink`/`intervideosrc` to bridge the portal node into `videorate`; `intervideosrc`'s default timeout (1 s) injected black frames during capture stalls and caused occasional whole-screen black flashes. The pipeline now captures **DMA-BUF directly**:

```
pipewiresrc -> capsfilter(DMA-BUF caps from selected VA postproc) -> videorate
  -> VA postproc add-borders=true -> VAMemory NV12 -> queue -> matching VA H.264 enc
```

The capsfilter is populated at build time from the selected VA postprocessor's sink template DMA-BUF caps (`format=DMA_DRM` plus `drm-format` modifiers); this is needed because `pipewiresrc` rejects a bare `memory:DMABuf` filter and keeps the modifier list portable across GPU drivers. On multi-GPU systems the GStreamer VA plugin registers per-render-node elements (`varenderD129postproc`/`varenderD129h264enc` alongside the default `vapostproc`/`vah264enc`); the app detects GNOME Shell's render node and selects the matching pair (override with `SCREENSHARE_VA_DEVICE`). Using the wrong GPU gives a different DRM modifier and PipeWire fails DMA-BUF negotiation with `no more input formats`. `pipewiresrc keepalive-time` is set to half the target frame interval because Mutter's DMA-BUF screen cast is damage-driven/variable-rate; this prevents sparse idle periods from making `videorate` emit catch-up bursts that the leaky encoder queue drops.

This removes the inter-video pair (and its black-frame timeout) and fixes the fullscreen freeze caused by Ubuntu 26.04's mutter 50.1 SHM screencast bug: with an SHM `pipewiresrc`, a fullscreen video handed to direct scanout stops producing frames (the TV shows the last frame while audio continues) until compositing resumes (e.g. moving the mouse). DMA-BUF consumers are unaffected. It also avoids a full-screen shared-memory copy before GPU processing: live 1080p60 profiling with the DMA-BUF pipeline measured **~13% of one core** (down from ~30–32% with the SHM/intervideo path), ~29% iGPU busy, ~133 MB RSS, ~60 fps and ~16.7 Mbit/s RTP. Unit tests assert the portal pipeline uses `capsfilter name=dmafilter` and no `intervideosink`/`intervideosrc`, and that the selected VA postproc exposes negotiable DMA-BUF caps.

## Network optimization

### Profiling

The RTP/UDP stream was captured on loopback with a Python receiver and parsed at RTP/MPEG-TS level (synthetic 1080p60 chain: 2560×1600 BGRx@60 → 1080p60 H.264 16 Mbit/s + AAC 128 kbit/s → `mpegtsmux` → `rtpmp2tpay` → `udpsink`):

- Every RTP datagram carried exactly **7 MPEG-TS packets** (1316 B payload); 0 partial packets.
- No RTP header extensions/CSRC/padding, no null TS packets (`PID 0x1FFF = 0`), PAT/PMT tiny.
- RTP header = 0.90% of payload; UDP/IPv4 headers = 2.1%; wire rate ≈ configured video+audio bitrate + ~3% protocol cost. WFD requires RTP PT 33 MPEG-TS with at most 7 TS packets per RTP packet, so packetisation overhead was already at the practical minimum.
- **Burstiness was the problem:** each 60 fps frame was emitted as an instant ~25-packet burst. Baseline probe: up to **49,136 bytes in a 1 ms window**, mean inter-packet gap 0.64 ms but max gap 16.8–33.4 ms, 70% of 4 ms bins empty. On Wi-Fi this fills driver/AP queues, encourages aggregation/retry spikes, and can add jitter.

### Changes kept

- IP QoS marking **`qos-dscp=34` (AF41)** on RTP packets for Wi-Fi WMM prioritisation.
- `rtpmp2tpay` explicitly uses **`mtu=1400`** (7 TS packets per RTP packet) and **`auto-header-extension=false`** to pin zero RTP extension overhead.
- No null TS stuffing, no retransmission and no extra protocol overhead were added; average stream rate is unchanged (~16.5 Mbit/s RTP at 1080p60).

### Attempted sender-side pacing and why it was removed

`udpsink sync=true async=false max-bitrate=(video_kbit + audio_kbit + 64) * 1150` was tried briefly to reduce 1 ms bursts. On loopback it smoothed bursts (1080p60: max 1 ms burst 49.1 KB → 4.0 KB, empty 4 ms bins 70% → 5.7%, average rate unchanged, 0 RTP gaps).

However, it introduced deterministic **~1-second lag spikes** in live playback, plus audio lag spikes:

- The encoder uses a 1-second GOP (`key-int-max=60` at 60 fps), so each IDR keyframe is far larger than an average frame (hundreds of KB vs ~33 KB at 1080p60).
- GstBaseSink's `max-bitrate` paces buffers one after another at the cap. While the keyframe drains at ~18.6 Mbit/s, following video frames and interleaved audio packets accumulate behind it in the queue. The lag repeats once per keyframe and grows with high-motion content (e.g. 4K HDR video on the captured screen).
- A synthetic 720p60 high-motion (`videotestsrc pattern=snow`) test made the failure obvious: with 1.15× pacing the pacer ran saturated at 8.27 Mbit/s and PTS/arrival offsets grew past 2 s over 4 s; unpaced stayed within one frame interval (~17 ms).
- Higher headroom only reduces the spike; any byte cap below the instantaneous keyframe rate still delays the keyframe. A real-time live stream cannot trade unbounded keyframe queue delay for burst smoothing.

The pacer was therefore removed: `udpsink` is back to `sync=false async=false` (no `max-bitrate`), so keyframes are sent immediately while the packetisation, QoS and MTU improvements remain. A regression unit test asserts that the pipeline does not contain `max-bitrate`.

### Socket send-buffer sizing for keyframe bursts

Live profiling of an unpaced 1080p60 cast showed the 1-second IDR keyframe emitted as a ~170-packet burst (peak interface rate 40–57 Mbit/s over ~50 ms). The Linux default UDP send buffer (`net.core.wmem_default` = 208 KiB) was smaller than the burst's skb truesize (~400 KiB), so `udpsink` hit full-socket send errors and skipped/dropped 1–3 RTP packets per second (`/proc/net/snmp` `UdpSndbufErrors` rose ~2/s). Those drops cause decoder artifacts and receiver resync/lag episodes. `udpsink` now sets `buffer-size=1048576` (1 MiB; `net.core.wmem_max` is 4 MiB here) to absorb the keyframe burst without adding sender-side pacing delay; the pipeline description test asserts the setting.

## Verification status

### Live Fire TV verification (earlier build)

- Real cast verified live against a Fire TV (stock Fire TV Stick in Display Mirroring mode): NetworkManager P2P activation, GNOME portal capture, automatic audio routing, full WFD RTSP M1–M7 handshake and M16 keep-alives (sink answered 200 OK), streaming at **720p60 ~7.4 Mbit/s** and **1080p60 ~16.6 Mbit/s**, both at ~60.0 video fps and ~46.8 AAC fps without stalling; the 1080p60 session ran >4 minutes continuously.
- Ctrl+C/SIGINT cleanup verified live: pipeline stopped, portal session closed, default audio sink restored, temporary cast sink unloaded, P2P connection deactivated, no temp profile/sink/interface left behind.
- Measured on the 720p60 live session before the optimizations: ~48.8% of one core, RSS ~148 MB, 20 threads.
- Capture path note: the GNOME portal node was natively 2560×1600 BGRx up to 165 Hz on the test laptop; `pipewiresrc` now takes DMA-BUF frames and `videorate`/`vapostproc` adapt them to the WFD output caps.

### Offline / synthetic checks (current build)

- `cargo test`: **49 tests** covering WFD IE parsing, mode tables and M3/M4 descriptors, RTSP framing, fake-sink M1–M7/IDR/TEARDOWN with capability pause/selection, capability cache parsing, picker argument/parsing/recommended-mode logic, and a loopback RTP/MPEG-TS pipeline test (PT 33, ≤7 TS packets/RTP datagram, PIDs 0x1011/0x1100, monotonic PCR/PTS, zero RTP sequence gaps).
- `selftest --seconds 5` (offline synthetic 720p60): 59.9 video fps, 46.7 AAC fps, 7.46 Mbit/s RTP, zero sequence gaps, 100 monotonic PCR updates; process CPU ~19% of one core including test-pattern generator, UDP receiver and byte-level validator; peak RSS ~125 MB including GStreamer libraries and VA driver.
- CPU/GPU optimization results come from the synthetic 2560×1600 BGRx@60 → 1080p60 workload and loopback probes/self-tests. Live 1080p60 profiling with the GPU pipeline showed ~32% of one core, ~18–28% iGPU busy (card2), ~150 MB RSS, ~60 fps and ~16.5–16.8 Mbit/s RTP, zero RTP sequence gaps.
- The capability-linked resolution picker, per-TV cache recommendation and the final GPU-converted pipeline still need a full live Fire TV soak before being considered hardware-verified; the periodic lag regression from sender pacing was reproduced live and removed.
