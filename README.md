# Starry

1080p60 instant replay clipper for Windows and Linux. Starry keeps a rolling buffer of your screen and desktop audio, saves clips on hotkeys (default 15 / 30 / 60 seconds, all editable), and records unlimited long-form video to MP4. Clips land in a normal folder, show thumbnails in the Clips library, and play in any player.

## What's new in v1.2.1

- **Linux capture fixed on FFmpeg 9**: dropped the input-side `-thread_queue_size` flag from the x11grab command. FFmpeg 9 made that option muxer-only and rejects it before `-i` ("cannot be applied to input url"), which broke the capture test and every capture start on Linux with FFmpeg 9 (exit code 234). Older FFmpeg versions accepted it; leaving it out works on both.

## What's new in v1.2.0

- **Setup wizard fits 1180×760**: fixed-height card so all five steps show in full without scrolling or a hidden footer; tighter spacing and compaction on Capture, Folder and Ready; the Capture test result now sits beside the preview in a fixed-geometry block (recorded length, encode time, file size, encoder). The footer tagline stays visible on every step.
- **Home fits one screen**: shorter clip tiles and recording strip, Recent captures shown as three compact click-to-play cards (View all opens the Clips library), fixed-pitch status and hotkey rows, and a single-line summary note. Usage CPU/RAM stays in the Capture status card.
- **Correct Windows display labels**: monitor pickers and summaries list only active displays with their resolution (`Display 1 · 1920×1080`) instead of counting inactive adapter slots; Home Capture status and the wizard Ready tile share the same label, with `Display 1 of N` when several monitors are active.
- **Branding**: welcome screen "Welcome to Starry — a free, open source clipping software", and "Starry ; clipping is life" in the sidebar, wizard footer and Settings About.
- **Polish**: status rows (Home and Settings) are painted at a fixed 17 px pitch and elide long values to the column, long recent-capture file names truncate cleanly, and card padding is slightly tighter.

## What's new in v1.1.0

- **Real setup wizard**: step gating (missing encoder, bad hotkeys, unwritable folder), a **Test capture** button that records a real 1.6 s clip from the selected display and shows a decoded frame plus encode time and file size, live folder write-check with existing clip count, step fade-in, an amber session warning banner when the Linux display server can't support capture or hotkeys, and a start-with-login switch on the Ready step.
- **Visual refinement**: gradient primary/danger/violet buttons with stacked soft glow, gradient clip tiles and buffer progress bars, glowing selected nav item and logo badge, card shadows, gradient section bars, pulsing chip halo, star-field generated once and cached, and a subtle background vignette. Monitor pickers show names (`Display 1 · DP-1`).
- **Faster and lighter**: capture startup (process spawn, warm-up, stale-session cleanup) and thumbnail decodes run on worker threads; the segment list read is throttled; the UI drops to 2 fps when idle; the Linux hotkey thread blocks in `poll(2)` on the X connection plus a self-pipe instead of waking every 8 ms; Windows hotkey/tray wake the UI directly; live CPU/RAM chips only refresh twice a second; wizard filesystem checks are debounced and off-thread.
- **Fixed**: unset hotkeys no longer collapse to dead default keys or report false duplicates; the Linux X error handler no longer chains onto itself (which could overflow the stack on a BadWindow); Linux foreground-app detection no longer spawns `xprop` per clip; Linux auto-repeat no longer fires a held hotkey repeatedly.
- **Linux**: multi-monitor discovery through `xrandr --listmonitors` (cached), per-output geometry passed to `x11grab`, monitor names in pickers, X11 foreground app watcher via Xlib (no `xprop` package needed), Wayland/XWayland session detection with a plain-language warning, and clearer grip/audio handling.
- **v1.0.0**: system tray icon (Windows), clickable clip thumbnails and Home **Recent captures**, Start with login, About card, and the first native Linux build.

## Run it

### Windows

Unzip `Starry-Setup.zip` and run `Starry.exe`. The folder is self-contained: `Starry.exe` plus `ffmpeg.exe`, `ffprobe.exe`, `ffplay.exe`. No installer.

**Requirements:** Windows 10/11 (64-bit), a GPU with a working H.264 encoder (AMD AMF, NVIDIA NVENC, Intel QSV) or a fast CPU for the `libx264` fallback. Capture uses Desktop Duplication.

### Linux

Download `Starry-Linux-x86_64.tar.gz`, unpack, and run `./Starry/Starry`. Starry does not bundle FFmpeg on Linux; install it from your distro (or point `STARRY_FFMPEG` at a binary, or set the path in Settings).

Runtime packages (Debian/Ubuntu names):

```
sudo apt install ffmpeg pulseaudio-utils x11-xserver-utils
```

- `ffmpeg` — capture and encoding (`x11grab`; `ffprobe`/`ffplay` ship with the same package)
- `pulseaudio-utils` — `parec` for recording what your speakers play (on PipeWire, install `pipewire-pulse`; its Pulse compatibility layer provides `parec` as well)
- `x11-xserver-utils` — optional, provides `xrandr` for multi-monitor names and geometry. Without it Starry captures the whole X screen as Display 1.

X11 hotkeys, the foreground-app label, and desktop integration are built into the Starry binary through `libX11` — no `xprop` or `x11-utils` package is needed.

On Arch-based distros (tested instructions for **CachyOS**):

```
sudo pacman -S --needed ffmpeg libpulse gtk3
sudo pacman -S --needed xorg-xrandr   # optional: multi-monitor discovery
```

- `ffmpeg` — capture and H.264 encoding (CPU fallback works out of the box; NVIDIA/Intel hardware encoding is picked automatically when the drivers expose it)
- `libpulse` — provides `parec`; works through PipeWire's Pulse layer, which CachyOS runs by default
- `gtk3` — needed for the "choose folder" dialog
- `xorg-xrandr` — optional, lets the Display picker list each monitor by name and capture only the selected output

CachyOS's KDE Plasma defaults to Wayland. At the SDDM login screen pick the **Plasma (X11)** session (if it isn't listed, install `plasma-x11-session`, then reboot). Under Wayland the window opens and audio works, but native Wayland outputs cannot be grabbed by X11 tools and global grabs only reach XWayland windows. Starry shows an amber banner in the wizard when it detects that situation instead of failing silently.

**Session requirements:** run Starry under **X11**, or under **XWayland** with global shortcuts permitted. Global hotkeys use `XGrabKey` on the X display and capture uses `x11grab`, so a pure Wayland session does not expose either. On GNOME Wayland, log into "Ubuntu on Xorg" (or equivalent). On KDE Plasma Wayland, XWayland apps may not receive global grabs unless the compositor allows them; an X11 session is the reliable choice.

Linux specifics:

- **Multi-monitor.** With `xrandr` installed, Settings → Capture and the wizard list every monitor (`Display 1 · DP-1`, …). The selected monitor's geometry is passed directly to `x11grab` (`-video_size WxH` and `display+X,Y`) so laptop displays, ultrawides and side-by-side setups capture their own region and letterbox to 1920×1080. Without `xrandr`, Display 1 captures the full X screen. The monitor list is cached for 8 seconds.
- **System audio only.** `parec --device=@DEFAULT_MONITOR@` records the default sink's monitor; microphones are not recorded.
- **Clip app labels** are read in-process from `_NET_ACTIVE_WINDOW` → `_NET_WM_PID` → `/proc/<pid>/comm` (with `WM_CLASS` as a fallback) every 350 ms; desktop shells, file managers, and Starry itself fall back to "Desktop".
- **No tray icon.** Closing the window quits on Linux. The tray setting is hidden.
- **Start with login** writes an XDG autostart entry.
- **Show in folder** opens the containing folder with `xdg-open`.
- **Desktop entry:** `starry.desktop` is included in the tarball if you want a launcher icon.
- **CPU / RAM chips** are read from `/proc`.
- **Low idle wakeups**: the hotkey thread blocks in `poll(2)` and wakes only on X events or commands; the UI repaints at 2 fps when idle and 30 fps only while recording, testing, or animating.
- `./Starry --selftest` runs a headless end-to-end check (capture, loopback audio, clip save, long recording, ffprobe validation) and logs to `$TMPDIR/starry-selftest.log`.

## First run

A 5-step setup wizard opens:

1. **Welcome** — what Starry does.
2. **Capture** — picks the fastest working encoder (on Windows AMD → NVIDIA → Intel → CPU; on Linux NVIDIA → Intel → CPU), lists the desktop loopback audio status, and offers **Test capture**: it records a real 1.6 s clip from the selected display with the chosen encoder, decodes a frame from the file, and prints the encode time, file size and encoder. Continue waits until the probe finishes and is blocked while a test is still running.
3. **Clips** — edit each slot's clip length (5–300 s) and rebind the three clip hotkeys plus the long-recording hotkey. Click a hotkey, press the new chord (modifiers held, F1–F24, letters, digits, or navigation keys). Esc cancels; conflicts are shown per slot. Hotkeys can be left as **Not set**; any assigned chord must be valid and unique.
4. **Folder** — pick where clips go and edit the saved-file name format. Tokens: `{game}`, `{date}`, `{time}`, `{timestamp}`, `{kind}` (with `{kind}` becoming `clip<N>` or `recording`). The folder is created if needed and checked for real write access (a probe file is written and removed) as you type; it reports how many existing clips are already there, and Continue stays blocked until the folder is writable.
5. **Ready** — full summary, including the selected display by name, encoder, buffer length, clips folder, hotkeys, and a **Start Starry when I sign in** switch; **Start Starry** saves and starts the replay buffer.

Defaults: clip slots 15 s / 30 s / 60 s on `F8` / `F9` / `F10`, long recording on `Ctrl+Shift+R`.

Each step fades in, and the wizard reopens from Settings → App → Setup wizard without losing your settings.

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
- **CI:** pushing a `v*` tag runs the unit tests (`cargo test --release --locked`), builds the Linux tarball on `ubuntu-24.04`, and attaches it to that GitHub release (`.github/workflows/release.yml`). It can also be run manually for an existing tag.
- **Selftest:** `Starry.exe --selftest` (Windows) or `./Starry --selftest` (Linux). Needs FFmpeg/ffprobe on PATH or configured; exits 0 on pass.

## Notes

- Microphones are never recorded; audio is the system output only.
- Sidecars are plain JSON (`kind`, duration, start time, source app label, codec info) and are ignored by players.
- Windows screen capture uses DXGI Desktop Duplication; if the desktop is fully static FFmpeg slows to a trickle, which is normal.
- Linux runtime behaviour (PulseAudio monitor, x11grab, XGrabKey) is built and packaged in CI; if `parec` is missing the audio chip reports the exact error rather than failing silently.

## License

MIT — see [LICENSE](LICENSE).
