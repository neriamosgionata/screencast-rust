# Architecture

`screenshare` is a single Rust binary. Rust owns the CLI, session state machine, Wi-Fi Direct setup, WFD/RTSP control plane, audio routing, capability cache, popups and cleanup. GStreamer (through `gstreamer-rs`) is used only for the media graph: PipeWire capture, GPU scaling/colour conversion, VA-API H.264 encode, AAC encode, MPEG-TS mux and RTP/UDP output.

## Cast flow

```
Fire TV (Display Mirroring)  <-- Wi-Fi Direct (P2P)  -->  NetworkManager / wpa_supplicant
                                                            ^
Rust control plane (src/session.rs):
  discovery -> TV picker (if multiple) -> xdg portal capture (monitor + cursor)
  -> cached-capability resolution picker (if known TV and no --mode)
  -> audio routing -> P2P connect -> wait for sink TCP -> RTSP server (WFD M1-M16)
  -> live capability resolution popup (if unknown TV and no --mode) / mode validation
  -> media start on PLAY -> supervision/stats -> cleanup on stop/error/signal
                                                            |
Media pipeline (GStreamer, driven from Rust; src/media.rs):
  pipewiresrc (DMA-BUF) -> videorate
    -> vapostproc add-borders=true (GPU scale + letterbox + CSC)
    -> video/x-raw(memory:VAMemory),format=NV12,width=W,height=H,framerate=F/1
    -> queue (leaky, 2 buffers) -> vah264enc (VA-API, CBR, 1 s GOP, one slice,
       constrained baseline, no B-frames/CABAC/8x8)
    -> h264parse -> constrained-baseline caps -> queue -> mux.sink_4113
  pulsesrc (cast sink monitor) -> audioresample -> audioconvert -> avenc_aac
    -> audio/mpeg 48 kHz stereo -> queue -> mux.sink_4352
  mpegtsmux (alignment=7; PIDs 0x1011 video / 0x1100 audio)
    -> queue -> rtpmp2tpay (PT 33, mtu=1400, no RTP extensions)
    -> udpsink (sync=false async=false, qos-dscp=34 AF41, 1 MiB send buffer;
                no sender pacing)
```

Key design choices:

- One live pipeline clock; A/V sync relies on MPEG-TS PTS/PCR and the TV as the presentation clock. No RTP retransmission/NACK (not in WFD) and no latency-hiding 500 ms pipeline budget.
- Hardware H.264 only. If `vah264enc`/VA-API is missing the app fails preflight; there is no silent software fallback.
- `pipewiresrc` captures the GNOME portal node directly as DMA-BUF (`video/x-raw(memory:DMABuf)`). This avoids the Mutter 50.1 SHM screencast bug where a fullscreen window handed to direct scanout stops delivering frames until compositing resumes (e.g. mouse movement); DMA-BUF consumers are unaffected. It also avoids a full-screen SHM copy. `videorate` normalises the native framerate to the chosen fps while passing DMA-BUF buffers by reference; the VA postprocessor (`vapostproc` or its per-render-node variant) imports the DMA-BUF, performs scaling, aspect-preserving borders and colour conversion on the GPU into VA memory; the matching VA H.264 encoder consumes that without a CPU `videoscale` pass.
- **Multi-GPU selection:** GStreamer VA registers one postproc/encoder element per DRM render node (`vah264enc`/`vapostproc` for the first, `varenderDnnnh264enc`/`varenderDnnnpostproc` for others). The app picks the pair matching the render node GNOME Shell uses (detected from its open `/dev/dri/renderD*` fd, or `SCREENSHARE_VA_DEVICE` if set). Using a different GPU's VA device produces different DRM modifiers, so DMA-BUF negotiation with Mutter fails with "no more input formats".
- Encoding settings: CBR, 1-second GOP (`key-int-max=fps`), constrained baseline profile, 1 reference frame, no B-frames, 1 slice, CABAC/8x8 disabled, `qos=true`.

## Components

| Path | Responsibility |
|---|---|
| `src/main.rs` | CLI parsing (`clap`), logging setup, `list`/`doctor`/casting subcommands. |
| `src/session.rs` | Orchestrates discovery, TV/resolution pickers, portal, audio, P2P connect, RTSP task, media supervision, stats and cleanup. |
| `src/portal.rs` | xdg-desktop-portal ScreenCast D-Bus session (CreateSession/SelectSources/Start/OpenPipeWireRemote) and stream size extraction. |
| `src/audio.rs` | `pactl` calls: temporary null sink, default-sink switching, moving existing sink inputs, restore/unload. |
| `src/nm.rs` | NetworkManager D-Bus Wi-Fi P2P discovery/connection/teardown. |
| `src/iface.rs` | `getifaddrs` helper for active `p2p-*` IPv4 interfaces. |
| `src/wfd/ie.rs` | WFD Information Element source advertisement bytes and peer Device Information parsing. |
| `src/wfd/params.rs` | WFD mode tables (CEA/VESA/HH), M3 parsing, M4 descriptor/body generation, mode selection and bitrate defaults. |
| `src/wfd/rtsp.rs` | RTSP/1.0 message framing/encoding for the WFD control channel. |
| `src/rtsp_server.rs` | Async WFD RTSP session (M1–M7, M13 IDR, M16 keep-alive, timeouts, capability selection handshake). |
| `src/media.rs` | GStreamer pipeline description, probes/stats, bus error polling, keyframe forcing, start/stop. |
| `src/picker.rs` | `zenity` forms popup for TV choice and TV-supported resolution choice, with recommended mode ordering and label parsing. |
| `src/caps_cache.rs` | Per-TV raw M3 capability cache in `~/.cache/screenshare/tv_caps.json`. |
| `src/selftest.rs` | Offline synthetic pipeline test and real-capture localhost validation. |

## Portal capture

`portal.rs` talks to `org.freedesktop.portal.Desktop` on the session bus:

1. `CreateSession` (predicted Request handle via `handle_token`/`session_handle_token`).
2. `SelectSources` with `types=1` (monitor), `multiple=false`, `cursor_mode=2` (embedded cursor), `persist_mode=0`.
3. `Start` — waits for the GNOME screen-share dialog. The `streams` result gives the PipeWire node id and its `size` property `(ii)`, which provides the current pixel resolution of the selected monitor for the "(recommended)" label and popup text.
4. `OpenPipeWireRemote` returns a PipeWire fd; it is duplicated for `pipewiresrc`'s `fd` property while the original stays open until session close.

The session is closed explicitly on cleanup; `Drop` also spawns a best-effort close if needed. The portal version on the target machine is 5 (node ids are supported there).

## Audio routing

`audio.rs` uses `pactl` only at cast start/stop:

- Reads the previous default sink.
- Loads `module-null-sink` named `screenshare_cast_<pid>` (48 kHz).
- Sets it as default, then moves existing sink inputs to it so already-playing media follows.
- Captures `screenshare_cast_<pid>.monitor` with `pulsesrc`.
- On stop: moves sink inputs still on the temporary sink back to the previous default, restores the default sink, then unloads the module. Errors are logged but don't block the rest of teardown.

## Wi-Fi Direct / NetworkManager

- Finds the `p2p-dev-*` Manager device via `GetDevices`/`DeviceType == 30`.
- Starts discovery once (`StartFind`, NetworkManager default ~30 s timeout). Avoids restarting finds repeatedly; overlapping finds are rejected by wpa_supplicant.
- Collects WifiP2PPeer objects with non-empty WFD IEs. The NetworkManager D-Bus property is spelled `WfdIEs` (capital E); the app also tolerates `WfdIes`. Peers with a sink-looking WFD Device Information role sort first; any peer with WFD IEs can be selected if only one is present.
- Connection setup mirrors GNOME Network Displays: an in-memory `wifi-p2p` profile containing `wfd-ies` (see `ie.rs`), `ipv4`/`ipv6` auto with `never-default=true`/`may-fail=true`, `autoconnect=false`, activated with `AddAndActivateConnection2` using `bind-activation=dbus-client`, `persist=volatile`, the P2P device path and the selected peer path as `specific_object`.
- Source WFD IE bytes (9 bytes): `00 00 06 00 90 1C 44 00 C8` = WFD source, session available, control port 7236, 200 Mbit/s.
- Teardown calls `DeactivateConnection`, then best-effort `Settings.Delete` and P2P device `Disconnect`. The temporary volatile profile disappears on deactivation; `Delete` returning UnknownMethod is ignored.

The RTSP listener binds `0.0.0.0:7236` before P2P activation so the sink can connect as soon as it has a DHCP lease. On accept, unless `--test-pattern` is active, the local address must belong to an active `p2p-*` IPv4 interface if any P2P interface is visible; connections arriving on other interfaces are rejected.

## WFD RTSP session

`rtsp_server.rs` is a tokio task owning the sink TCP connection:

- RTSP framing supports requests and responses on the same connection, CSeq, multiple headers, Content-Length bodies, size limits (16 KiB headers, 256 KiB bodies) and incremental parsing.
- Source sends **M1** `OPTIONS *` with `Require: org.wfa.wfd1.0` ~300 ms after the sink connects, then answers the sink's **M2** `OPTIONS`.
- Source sends **M3** `GET_PARAMETER` querying `wfd_client_rtp_ports`, `wfd_audio_codecs`, `wfd_video_formats`, `wfd_display_edid`, `wfd_idr_request_capability`, `microsoft_cursor`.
- On the M3 response: parse `SinkParams`; emit `WfdEvent::Capabilities(params)` to the orchestrator; pause in `AwaitSelection` (up to 5 minutes, but socket reads remain active so a sink disconnect still ends the session). The orchestrator chooses a mode (cached popup, live popup, or `--mode`) and sends `SelectedFormats` through a oneshot channel.
- Source sends **M4** `SET_PARAMETER` with the selected formats, `wfd_presentation_URL: rtsp://<local_ip>:<local_port>/wfd1.0/streamid=0 none`, and the sink's RTP port pair; on 2xx sends **M5** `SET_PARAMETER` (`wfd_trigger_method: SETUP`).
- Source answers **M6** `SETUP` with `Session: <8-hex-id>;timeout=30` and an RTP transport header using the parsed `client_port` (fallback to the M3 RTP ports); answers **M7** `PLAY` with 200 and emits `WfdEvent::Play(PlayInfo { sink_ip, rtp_port, local_ip, selected })`.
- While streaming: answers sink `GET_PARAMETER` (if body/URL mentions `wfd_idr_request`, emits `WfdEvent::IdrRequest` which forces a keyframe; otherwise it's a keep-alive probe), `SET_PARAMETER`, `PAUSE`, and `TEARDOWN` (clean end). Sends an **M16** keep-alive `GET_PARAMETER` every 20 s with `Session` header; aborts if no message arrives from the sink for 75 s or the TCP connection closes.
- Handshake progress deadline is 8 s per exchange; timeout/error paths post `WfdEvent::Ended { error }` and the orchestrator cleans up and aborts the task.
- M4 descriptor format: `00 00 <profile:02X> <level:02X> <CEA:08X> <VESA:08X> <HH:08X> <latency:02X> <min_slice:04X> 0000 <frame_rate_ctrl:02X> none none`. The selected resolution bit is placed in the correct table bitmap; profile is constrained baseline (`0x01`). Audio descriptor is `AAC 00000001 00` or `none`.
- The sink's RTP receive port comes from M3 `wfd_client_rtp_ports` (`RTP/AVP/UDP;unicast <p0> <p1> mode=play`); `SETUP` `client_port` overrides the destination port if present. `wfd_list`/`M3` from this Fire TV reports port 19000 with secondary 0.

## Capabilities, modes and cache

- `params.rs` defines the WFD R1 tables: CEA Table 34 (indices 0–16; 13 progressive, 4 interlaced marked/not offered), VESA Table 35 (indices 0–28; index 25 = `1680x1024p60` per spec, index 28 = `1920x1200p30`) and HH Table 36 (12 modes): **54 progressive modes**. Interlaced modes are excluded because the capture/encode pipeline is progressive-only.
- A peer/sink capability is `(profile & 0x01) != 0` (constrained baseline) and the bit for the mode's table index set in the CEA/VESA/HH 32-bit mask parsed from the M3 `wfd_video_formats` value.
- **Reserved-bit finding:** this Fire TV's M3 masks contain all high bits (`CEA ffffffff`, `VESA cfffffff`, `HH ffffffff`). Treating them as 4K/2560 modes (as GND-like tables do) is wrong for WFD R1: a live test selecting `2560x1440p60` got M4 `200 OK`, then the TV never sent SETUP and closed the RTSP connection after ~10 s. The tables follow R1 strictly; the Fire TV therefore advertises **53** progressive modes, max `1920x1080p60`.
- `caps_cache.rs` saves `raw_video_formats`, `raw_audio_codecs` and `idr_request` per uppercase Wi-Fi Direct MAC in `$XDG_CACHE_HOME/screenshare/tv_caps.json` (default `~/.cache/screenshare/tv_caps.json`), atomically via temp file+rename. `SinkParams::from_raw_capabilities` parses the cached raw values with placeholder RTP ports. Cache is refreshed on every M3 response; a stale selection is re-validated against the live M3 response.
- Resolution popup ordering lives in `picker.rs`: `recommended_for(supported, screen_size)` picks an exact WxH match (highest fps) if available, otherwise the highest-resolution supported mode then highest fps; without screen info it prefers `1080p60`, `1080p30`, `720p60`, `720p30`, `480p60`, then highest pixel rate. `modes_for_tv` puts the recommended mode first, then common modes, then remaining supported modes by pixel rate. The recommended entry's label gets the suffix ` (recommended)`.

## Media pipeline details

- Video: `pipewiresrc name=vsrc path=<node> fd=<dup_fd> do-timestamp=true keepalive-time=<500/F> ! capsfilter name=dmafilter ! videorate ! <va-postproc> add-borders=true ! video/x-raw(memory:VAMemory),format=NV12,width=W,height=H,framerate=F/1 ! queue leaky=downstream max-size-buffers=2 max-size-bytes=0 max-size-time=0 ! <va-h264enc> name=venc ...`, where `<va-postproc>`/`<va-h264enc>` are the VA elements matching GNOME Shell's render node.
  - `dmafilter` is populated in `MediaPipeline::build` with the DMA-BUF caps (`format=DMA_DRM` + `drm-format` modifier list) from the selected VA postprocessor's sink pad template. A bare `video/x-raw(memory:DMABuf)` filter is rejected by pipewiresrc's caps sanitizer; querying the postproc keeps modifiers portable across drivers and matching the GPU that produced Mutter's portal buffers. This forces DMA-BUF buffers from the portal/Mutter stream. On Ubuntu 26.04 with mutter 50.1, SHM screencast streams stop receiving frames while a fullscreen window is direct-scanned-out; DMA-BUF streams keep updating. This also removes the old `intervideosink`/`intervideosrc` pair and its 1-second black-frame timeout/black-flicker failure mode.
  - `pipewiresrc keepalive-time=<half target frame interval>` resends the last buffer when Mutter's damage-driven DMA-BUF screen cast is idle (it can otherwise deliver sparse bursts on a static screen). This keeps `videorate` fed with regular frames so it does not emit catch-up bursts that the small leaky encoder queue would drop.
  - `videorate` works on DMA-BUF references (no frame copy) and normalises the portal's native framerate to the WFD mode fps.
  - `vapostproc add-borders=true` imports the DMA-BUF, performs GPU scaling, aspect-preserving black borders (16:10 desktop in 16:9 mode without stretching) and colour conversion into VA memory; the explicit VAMemory NV12 caps keep the encoder zero-copy.
- Audio: `pulsesrc name=asrc device=<cast_sink>.monitor do-timestamp=true client-name=screenshare ! audioresample ! audioconvert ! avenc_aac name=aenc bitrate=128000 ! audio/mpeg,channels=2,rate=48000 ! queue name=amuxq max-size-buffers=64 max-size-bytes=0 max-size-time=150000000 ! mux.sink_4352`.
- Test pattern source (`--test-pattern` / `selftest`) uses `videotestsrc` NV12 → queue → encoder and `audiotestsrc` → AAC instead of portal/pulse capture.
- Mux/transport: `mpegtsmux name=mux alignment=7 ! queue name=payq max-size-buffers=16 max-size-bytes=0 max-size-time=0 ! rtpmp2tpay name=pay ssrc=1 pt=33 perfect-rtptime=false timestamp-offset=0 seqnum-offset=0 mtu=1400 auto-header-extension=false ! udpsink name=usink host=<sink_ip> port=<rtp_port> sync=false async=false qos-dscp=34 buffer-size=1048576`.
  - Packets are sent immediately (no `udpsink` `max-bitrate` pacing). GstBaseSink's byte limiter serializes a 1-second IDR keyframe across tens of milliseconds, queueing later video and audio behind it and producing a deterministic lag spike every second. `qos-dscp=34` marks RTP as AF41; `mtu=1400`/`auto-header-extension=false` keep packetisation at the 7-TS-packet/minimum-overhead layout.
  - `udpsink buffer-size=1048576` (1 MiB) absorbs the per-second keyframe burst. With the Linux default ~208 KiB send buffer, the ~170-packet keyframe burst exceeded the socket skb-memory limit and `udpsink` skipped/dropped 1–3 RTP packets per GOP (`UdpSndbufErrors`), causing visible artifacts and receiver resync/lag.
- A/V sync: live sources timestamp with the pipeline clock; `mpegtsmux` derives PTS/DTS and PCR. `--av-offset-ms` installs a buffer probe on the audio queue's src pad before the muxer to shift PTS/DTS by the requested offset (clamped at 0). Default offset is 0.
- Probes/statistics: counters on `venc.src` (video frames), `aenc.src` (audio frames), and `pay.src` (RTP packets/bytes) feed the 2-second status line. Bus errors/EOS are drained by `poll_message()`.
- Keyframe requests: M13 `wfd_idr_request` calls `force_keyframe()`, sending an `upstream-force-key-unit` event on `vmuxq.src`.
- Supervision: `session.rs` starts the pipeline on `WfdEvent::Play`, polls the bus every 250 ms, logs fps/bitrate, treats GStreamer errors/EOS as fatal, and aborts if no RTP packets are sent for 15 s. The RTSP task is aborted on exit.
- Cleanup order (`Cleanup::run`): stop/drop media pipeline → close portal session → restore audio routing → deactivate/delete P2P connection. SIGINT/SIGTERM are handled via a pinned shutdown future used across discovery, picker dialogs, portal approval, P2P wait and streaming.

## Trust boundary and limitations

- Wi-Fi Direct traffic is local to the P2P group; WFD RTSP has no authentication and RTP is unencrypted. The source still restricts accepted RTSP connections to a P2P interface IPv4 when one is visible and only serves one sink per cast.
- Portal capture requires explicit GNOME consent for each session. The temporary NetworkManager profile is volatile and `dbus-client`-bound, created with a random UUID and deleted/deactivated on stop.
- No HDCP/DRM handling; protected content may appear black on the TV. HDCP is not bypassed.
- No UIBC input-backchannel, no R2/HEVC, no window-only capture, no LPCM audio, no MICE/LAN transport (Wi-Fi Direct P2P only).
