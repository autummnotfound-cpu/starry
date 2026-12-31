# Starry

1080p60 instant replay clipper for Windows and Linux. Starry keeps a rolling buffer of your screen and desktop audio, saves clips on hotkeys (default 15 / 30 / 60 seconds, all editable), and records unlimited long-form video to MP4. Clips land in a normal folder, show thumbnails in the Clips library, and play in any player.

## What's new in v1.0.0

- **System tray icon** (Windows): Open, Save clip 1/2/3, Start / Stop recording, Quit. Closing the window can minimize to the tray instead of quitting, and a tray balloon shows once when it does.
- **Clip thumbnails**: the Clips library and Home's **Recent captures** strip render real frame previews, with a kind-colored badge when a preview isn't available yet.
- **Home · Recent captures**: the six newest clips as large cards. Click one to play it, or jump to the full library.
- **Start with login**: one switch in Settings → App. Windows writes the current-user Run entry; Linux writes `~/.config/autostart/starry.desktop`. If the OS refuses, the switch reverts and says why.
- **About card**: version, platform, Copy diagnostics, Open GitHub, Open config folder.
- **Linux build**: the same app compiled natively for X11 / XWayland desktops.

## Run it

### Windows

Unzip `Starry-Setup.zip` and run `Starry.exe`. The folder is self-contained: `Starry.exe` plus `ffmpeg.exe`, `ffprobe.exe`, `ffplay.exe`. No installer.

**Requirements:** Windows 10/11 (64-bit), a GPU with a working H.264 encoder (AMD AMF, NVIDIA NVENC, Intel QSV) or a fast CPU for the `libx264` fallback. Capture uses Desktop Duplication.

### Linux

Download `Starry-Linux-x86_64.tar.gz`, unpack, and run `./Starry/Starry`. Starry does not bundle FFmpeg on Linux; install it from your distro (or point `STARRY_FFMPEG` at a binary, or set the path in Settings).

Runtime packages (Debian/Ubuntu names):

```
sudo apt install ffmpeg pulseaudio-utils x11-utils
```

- `ffmpeg` — capture and encoding (`x11grab`, `x11` input for hotkeys is built into Starry, `ffprobe`/`ffplay` ship with the same package)
- `pulseaudio-utils` — `parec` for recording what your speakers play (on PipeWire, install `pipewire-pulse`; its Pulse compatibility layer provides `parec` as well)
- `x11-utils` — `xprop`, used to name the focused app in clip metadata

On Arch-based distros (tested instructions for **CachyOS**):

```
sudo pacman -S --needed ffmpeg libpulse xorg-xprop gtk3
```

- `ffmpeg` — capture and H.264 encoding (CPU fallback works out of the box; NVIDIA/Intel hardware encoding is picked automatically when the drivers expose it)
- `libpulse` — provides `parec`; works through PipeWire's Pulse layer, which CachyOS runs by default
- `xorg-xprop` — the app label helper
- `gtk3` — needed for the "choose folder" dialog

CachyOS's KDE Plasma defaults to Wayland. At the SDDM login screen pick the **Plasma (X11)** session (if it isn't listed, install `plasma-x11-session`, then reboot). Under Wayland the window opens and audio works, but global hotkeys don't fire outside the app and screen capture fails — that is a Wayland restriction, not a Starry bug. The Linux build also has one logical display: it grabs the whole X screen and scales it to 1080p60.

**Session requirements:** run Starry under **X11**, or under **XWayland** with global shortcuts permitted. Global hotkeys use `XGrabKey` on the X display and capture uses `x11grab`, so a pure Wayland session does not expose either. On GNOME Wayland, log into "Ubuntu on Xorg" (or equivalent). On KDE Plasma Wayland, XWayland apps may not receive global grabs unless the compositor allows them; an X11 session is the reliable choice.

Linux specifics:

- **One display.** `x11grab` captures the whole X screen and letterboxes it to 1920×1080. Use Settings → Capture to pick the encoder (NVENC → QSV → libx264).
- **System audio only.** `parec --device=@DEFAULT_MONITOR@` records the default sink's monitor; microphones are not recorded.
- **No tray icon.** Closing the window quits on Linux. The tray setting is hidden.
- **Start with login** writes an XDG autostart entry.
- **Show in folder** opens the containing folder with `xdg-open`.
- **Desktop entry:** `starry.desktop` is included in the tarball if you want a launcher icon.
- **CPU / RAM chips** are read from `/proc`.
- `./Starry --selftest` runs a headless end-to-end check (capture, loopback audio, clip save, long recording, ffprobe validation) and logs to `$TMPDIR/starry-selftest.log`.

## First run

A 5-step setup wizard opens:

1. **Welcome** — what Starry does.
2. **Capture** — picks the fastest working encoder (on Windows AMD → NVIDIA → Intel → CPU; on Linux NVIDIA → Intel → CPU), shows the capture format, and lists the desktop loopback audio status.
3. **Clips** — edit each slot's clip length (5–300 s) and rebind the three clip hotkeys plus the long-recording hotkey. Click a hotkey, press the new chord (modifiers held, F1–F24, letters, digits, or navigation keys). Esc cancels; conflicts are shown per slot.
4. **Folder** — pick where clips go and edit the saved-file name format. Tokens: `{game}`, `{date}`, `{time}`, `{timestamp}`, `{kind}` (with `{kind}` becoming `clip<N>` or `recording`).
5. **Ready** — summary; Finish saves and starts the replay buffer.

Defaults: clip slots 15 s / 30 s / 60 s on `F8` / `F9` / `F10`, long recording on `F11`.

## Daily use

- **Hotkeys** work globally, even when Starry is unfocused, unless a higher-priority chord is already taken; Settings → Clips shows each binding's live state.
- **Clip save** grabs the last N seconds from the rolling buffer, muxes the matching audio into an MP4, and writes a `.mp4.meta.json` sidecar next to it.
- **Long recording** streams to disk until you toggle it off, with no time limit.
- **Clips library**: thumbnails, filter, Play, Show in folder, Delete (asks for confirmation). Deleting removes the MP4 and its sidecar only.
- **Capture / Buffer**: display, bitrate, buffer length (how far back clips can reach), encoder, and folder. Changing capture settings restarts the buffer on the next save.
- **App**: minimize to tray (Windows) and start with login.
- **About**: version, platform, diagnostics for bug reports.

## Where things live

| | Windows | Linux |
|---|---|---|
| Config | `%APPDATA%\Starry\config.json` | `$XDG_CONFIG_HOME/starry/config.json` or `~/.config/starry/config.json` |
| Data (log, staging) | `%LOCALAPPDATA%\Starry` | `$XDG_DATA_HOME/starry` or `~/.local/share/starry` |
| Clips | `%USERPROFILE%\Videos\Starry Clips` | `~/Videos/Starry Clips` |
| Autostart | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` value `Starry` | `~/.config/autostart/starry.desktop` |

## Build from source

Requires Rust (stable). Windows needs the GNU or MSVC toolchain plus a linker, and FFmpeg binaries for packaging.

```
cargo build --release
```

- **Windows package:** `powershell -ExecutionPolicy Bypass -File .\build.ps1` (set `FFMPEG_BIN` or `-FfmpegBin` if FFmpeg isn't at the default path). It refreshes `dist\Starry\` and `dist\Starry-Setup.zip`.
- **Linux package:** `bash build-linux.sh` on a Linux host with `pkg-config`, `libgtk-3-dev`, `libxkbcommon-dev`, `libx11-dev`, `libxcb1-dev`, `libwayland-dev`. Output: `dist/Starry-Linux-x86_64.tar.gz`.
- **CI:** pushing a `v*` tag builds the Linux tarball on `ubuntu-24.04` and attaches it to that GitHub release (`.github/workflows/release.yml`). It can also be run manually for an existing tag.
- **Selftest:** `Starry.exe --selftest` (Windows) or `./Starry --selftest` (Linux). Needs FFmpeg/ffprobe on PATH or configured; exits 0 on pass.

## Notes

- Microphones are never recorded; audio is the system output only.
- Sidecars are plain JSON (`kind`, duration, start time, source app label, codec info) and are ignored by players.
- Windows screen capture uses DXGI Desktop Duplication; if the desktop is fully static FFmpeg slows to a trickle, which is normal.
- Linux runtime behaviour (PulseAudio monitor, x11grab, XGrabKey) is built and packaged in CI; if `parec` is missing the audio chip reports the exact error rather than failing silently.
