# Troubleshooting

Run the built-in checks first:

```bash
./target/release/screenshare doctor
./target/release/screenshare -v
```

Verbose logs go to the terminal (stderr).

## No Fire TV found

- Put the Fire TV on the **Display Mirroring** waiting screen (**Settings → Display & Sounds → Enable Display Mirroring**, or hold **Home → Mirroring**) and leave it open.
- Wait a few seconds and run again; `screenshare list` can show what is discovered.
- Make sure the PC's Wi-Fi radio is enabled and managed by NetworkManager with a `p2p-dev-*` device (check with `nmcli device`). `screenshare doctor` verifies the P2P device and `wpa_supplicant` support.
- After a failed connection the TV may return to its home screen and stop advertising; reopen Display Mirroring mode before retrying.
- If the TV never appears, check NetworkManager/wpa_supplicant P2P support (wpa_supplicant must be built with `CONFIG_P2P`; `iw dev` should show a `P2P-device` interface).

## The TV closes the stream while I choose on the first run

On the first cast to an unknown TV, the app pauses the WFD handshake after M3 so the resolution popup can list the TV's real modes. If you take too long, the TV may time out and close the connection.

- The TV's capabilities are already saved in `~/.cache/screenshare/tv_caps.json` during that M3 exchange.
- Simply run `screenshare` again: the resolution popup appears earlier (after the GNOME capture dialog), and the connection completes without pausing at M3.
- You can also avoid the popup entirely with `--mode 1080p60`.

## The Fire TV never connects (RTSP port 7236)

The app waits up to 60 seconds for the TV to connect to TCP port 7236 on the Wi-Fi Direct interface.

- If a firewall is enabled (UFW is enabled on some systems; on this PC `ENABLED=no`), allow inbound TCP **7236** on the `p2p-*` interface. Find the interface name while casting with:
  ```bash
  ip -4 -o addr show | grep p2p
  ```
  Then allow TCP 7236 on that interface in your firewall and try again.
- Confirm no other casting app (for example GNOME Network Displays) is already holding port 7236: `ss -ltn | grep 7236`.
- Keep the TV on the Display Mirroring screen during connection.
- Cancelling or stopping closes the listening socket and cleans up the P2P connection.

## No popup appears

- The TV picker and resolution picker use `zenity` from a desktop session. Verify `zenity` is installed and run the app from a terminal inside your GNOME session (not over a bare TTY/SSH without a display).
- If the picker can't run, the app logs a warning and uses the best TV-supported mode for a single TV; when several TVs are found it exits and asks you to pass `--sink`.

## Resolution questions

- **Why don't I see 4K or 2560×1440/1600?** The Fire TV's M3 masks set reserved high bits in the WFD R1 bitmap. They are not valid resolution capabilities in WFD R1; treating them as such caused the TV to accept M4 and then never send SETUP. The app follows the valid WFD R1 tables strictly, so this Fire TV advertises 53 progressive modes and a maximum of 1920×1080p60.
- **Why is the top "(recommended)" mode not my exact screen resolution?** The TV only supports the modes it advertises. If it does not support your screen's width/height, the app recommends the highest-resolution TV-supported mode (then highest fps). For example, a 2560×1600 screen with this Fire TV recommends `1920x1080p60 (16 Mbit/s) (recommended)`. The 16:10 desktop is scaled on the GPU with aspect-preserving borders, not stretched.
- **`--mode` rejected:** the message lists the modes the TV advertises. Remove `--mode` to use the TV-filtered popup, or choose one of the listed modes.
- **Changing resolution on a later run:** the cache is keyed per TV MAC and refreshed on every M3 exchange.

## Audio problems

- While casting, a temporary null sink (`screenshare_cast_<pid>`) becomes the default output and existing playback streams are moved to it; the PC speakers are silent by design. The TV should play the system audio.
- On stop, the previous default sink is restored and streams still on the temporary sink are moved back.
- Check the audio server with `pactl info` and `./target/release/screenshare doctor`.
- To cast silently/video only, use `--no-audio`; the app then leaves audio routing untouched and negotiates video only.
- If audio and video are slightly out of sync, try `--av-offset-ms <MS>` (positive delays audio, negative advances it).
- Audio is stereo AAC-LC 48 kHz at 128 kbit/s; LPCM is not implemented.

## Stutter or instability

- Wi-Fi Direct and your normal Wi-Fi share the same radio. On this laptop's adapter, 5 GHz infrastructure Wi-Fi combined with a 2.4 GHz P2P group was less stable than keeping both on 2.4 GHz. If you see stutter, connect the laptop to the 2.4 GHz AP band (or use Ethernet for internet while casting) so the radio can coexist.
- The app logs fps and RTP bitrate every 2 seconds; use `-v` for more detail.
- Try a lower load mode/bitrate, e.g. `--mode 720p30` or `--mode 1080p60 --bitrate 12000`.
- RTP packets are sent immediately with minimal overhead (7 MPEG-TS packets per RTP datagram, no RTP extensions, DSCP AF41 marking). Sender-side byte pacing was removed because it delayed the 1-second keyframe burst and caused deterministic periodic lag spikes for both video and audio.

## Black flicker, frozen picture or black screen

- The pipeline captures with DMA-BUF (`pipewiresrc ! video/x-raw(memory:DMABuf) ! videorate ! vapostproc ...`). This fixes two capture-path problems: the old `intervideosrc` black-frame timeout (brief whole-screen black flashes) and Ubuntu 26.04/mutter 50.1's SHM screencast bug where fullscreen video freezes the TV picture while audio continues until the mouse moves. Make sure you are running a freshly built binary.
- If pipeline startup fails with `GstPipeWireSrc ... no more input formats`, the VA-API device selected for `vapostproc`/`vah264enc` is on a different GPU than the GNOME compositor that produced the portal DMA-BUF buffers (common on dual-GPU laptops). The app normally auto-selects the VA elements matching GNOME Shell's render node; if detection fails, set `SCREENSHARE_VA_DEVICE=/dev/dri/renderDNNN` to the render node GNOME Shell uses (see `ls -l /proc/$(pgrep -x gnome-shell)/fd | grep renderD`).
- Protected/DRM video may render black on the TV even while the rest of the desktop works; the app does not bypass content protection.
- Isolated brief blocky artifacts can happen if a Wi-Fi Direct UDP packet is lost, since Miracast/WFD has no retransmission; they should clear at the next keyframe (within about a second). If they happen repeatedly, make sure the binary includes the `udpsink buffer-size=1048576` fix (otherwise keyframe bursts overflow the default 208 KiB socket buffer and drop RTP packets every second); check `/proc/net/snmp` `UdpSndbufErrors` staying constant during a cast. If Wi-Fi loss is frequent, see [Stutter or instability](#stutter-or-instability) and try lowering bitrate/mode or reducing Wi-Fi interference.
- If capture fps is low on a static screen (Mutter's screen cast is damage-driven), `pipewiresrc keepalive-time` replenishes the last frame at half the target frame interval; a unit test asserts the configured pipeline keeps this enabled.

## Stopping and cleanup

- Press **Ctrl+C** (SIGINT) or send SIGTERM. Cleanup stops the media pipeline, closes the portal session, restores the audio sink, and deactivates/removes the temporary NetworkManager P2P profile.
- If the process was force-killed (`SIGKILL`) or crashed, leftovers may remain. Check:
  ```bash
  pactl get-default-sink
  ip -4 -o addr show | grep p2p
  nmcli device
  ss -ltn | grep 7236
  ```
  If needed, restore your preferred audio sink (`pactl set-default-sink <name>`), disconnect any stale P2P connection/interface, and reopen Display Mirroring mode on the TV.
