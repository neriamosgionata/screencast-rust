# screenshare

Cast your Linux PC's screen and sound to a Fire TV. No app is needed on the TV — it uses the Fire TV's built-in **Display Mirroring** mode.

Written in Rust, light on CPU, with GPU video encoding and low-overhead network output.

## What you need

- A Linux PC running GNOME on Wayland with Wi-Fi Direct (P2P) support. Tested on Ubuntu 26.04.
- A Fire TV with **Display Mirroring**.
- `zenity` for the selection popups (preinstalled on Ubuntu).
- If a firewall is enabled, allow incoming TCP port **7236** on the `p2p-*` interface.

More details: [Requirements](docs/usage.md#requirements).

## Quick start

1. Build:
   ```bash
   cargo build --release
   ```

2. On the Fire TV, open **Settings → Display & Sounds → Enable Display Mirroring** (or hold **Home → Mirroring**) and leave that screen open.

3. On the PC, run:
   ```bash
   ./target/release/screenshare
   ```

4. Follow the popups:
   - If more than one Fire TV is found, pick your TV.
   - Approve the GNOME screen-share dialog.
   - Pick the resolution. Only modes your TV supports are shown, with the best match for your PC screen at the top marked **(recommended)**.

5. Your screen is now on the TV. Press **Ctrl+C** in the terminal to stop. Your audio and network settings are restored automatically.

To skip the popups:

```bash
./target/release/screenshare --sink "Fire TV" --mode 1080p60
```

## Handy commands

| Command | What it does |
|---|---|
| `screenshare --help` | Show all options |
| `screenshare list` | Find Fire TVs in Display Mirroring mode |
| `screenshare doctor` | Check everything needed for casting |
| `screenshare selftest` | Test the video/audio pipeline without a TV |

## If something goes wrong

- **No Fire TV found** — make sure the TV is still on the Display Mirroring waiting screen, then try again.
- **The TV closes the connection while you choose on the very first run** — just run it again. The app remembers what your TV supports, so the resolution list appears earlier and connecting is quick.
- **No popups appear** — make sure `zenity` is installed and you are running from a desktop session (Wayland or X11).

More help: [docs/troubleshooting.md](docs/troubleshooting.md).

## Documentation

- [Usage, options & interactive popups](docs/usage.md)
- [Troubleshooting](docs/troubleshooting.md)
- [How it works & architecture](docs/architecture.md)
- [Performance & optimization notes](docs/performance.md)
- [Development & testing](docs/development.md)
- [Documentation index](docs/README.md)

## Good to know

- It mirrors the **whole selected monitor**, including the mouse pointer.
- While casting, system audio is sent to the TV and the PC stays silent. Everything is restored when you stop.
- Protected/DRM video may show black on the TV.
