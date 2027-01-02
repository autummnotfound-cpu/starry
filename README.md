# Starry

1080p60 instant replay clipper for Windows and Linux. Starry keeps a rolling buffer of your screen and audio — the game you are playing (or desktop output) and, optionally, your microphone — saves clips on hotkeys (default 15 / 30 / 60 seconds, all editable), and records unlimited long-form video to MP4. Clips land in a normal folder, show thumbnails in the Clips library, and play right inside Starry. Windows builds as **Star Edition**; Linux builds as **Jeremy Version**.

## What's new in v1.7.3

- **Quality presets instead of a raw bitrate slider**: Settings → Capture → Quality now offers four one-click tiers — **Low** (10 Mbps), **Medium** (20 Mbps), **High** (30 Mbps, default), **Ultra** (45 Mbps) — with the active tier highlighted and a one-line note showing its bitrate and what it is for. The Home/status readout shows the tier name with the bitrate (`High · 30 Mbps CBR`).
- **Config stays compatible**: `bitrate_mbps` is still what is stored and clamped (10–60), the v0 20 → 30 migration is unchanged, and a hand-edited in-between value shows as `Custom · <N> Mbps CBR` with no tier selected. New test checks the presets are ordered, in range, and include the default (26 local unit tests on Windows).

## What's new in v1.7.2

- **Sharper default bitrate**: clips now record at **30 Mbps CBR** instead of 20 Mbps, and the Settings slider spans 10–60 Mbps. On a real 15 s capture 30 Mbps raised luma SSIM from 0.9941 to 0.9963 at the same encode time. Existing configs saved by older versions with the old 20 Mbps default are lifted to 30 Mbps once; any other chosen bitrate, and any choice made from this version on, is kept as set.
- **Crisp CPU-fallback downscale**: displays that do not go through the AMF video processor now scale with bicubic instead of fast bilinear (SSIM-Y 0.9992 vs 0.9954 against a Lanczos reference on a 2560×1440 desktop), on both Windows and Linux x11grab.
- **Cleaner built-in player downscale**: the player's 1080p → 960×540 decode now uses the area filter instead of fast bilinear, with unchanged decode speed and pacing.
- **Verified smooth capture pipeline**: end-to-end test at 60 Hz (clean 60 fps source through the exact ddagrab → AMF → CFR args, 10 segments, remuxed) produced 600 frames over 10.000 s with 579/600 frame deltas within 0.25 px of the source's exact 4.000 px/frame, and a single startup frame pair as the only outlier. No changes were needed to capture cadence, CFR, or remux.
- **Tests**: 25 local unit tests on Windows (5 new config tests: default 30 Mbps, v0 migration of the old 20 Mbps default, v0 non-default bitrate kept, v1 manual 20 Mbps kept, 10–60 clamp).

## What's new in v1.7.1

- **No stale audio after the capture target switches**: when game audio engages (or drops back to desktop, or the game changes), the rolling buffer's pre-switch history is flushed. A clip saved right after the switch starts silent before the new source begins instead of carrying up to 15 seconds of the previous source's audio. Timeline alignment is preserved, so an in-progress long recording stays in sync.
- **Windowed games isolate too**: per-process game audio no longer requires the foreground window to cover the monitor. Any focused app that is not on the excluded list (shells, browsers, launchers, chat, media players, terminals, editors, office/document apps, Electron shells) is followed, windowed or fullscreen. The target stays sticky while it runs and is unchanged when you alt-tab to an excluded app.
- **Live target switching fixed**: while a game's process loopback is streaming, the supervisor now re-checks the chosen target every 250 ms, so focusing a different non-excluded game or app hands capture over immediately instead of waiting for the old process to exit. Alt-tabbing to an excluded app still keeps the current game.
- **Linux player audio fallback hardened**: the built-in player's Linux renderer now treats `pw-play` as preferred and `aplay` as a real fallback. If a backend cannot spawn, or dies before proving it accepts a stream, the player moves to the next backend; a backend that was streaming for a while before dying (audio server restart, device change) gets a 200 ms pause and a fresh start. New Linux-only unit test exercises a dying first backend falling through to a working one.
- **Tests**: 20 local unit tests on Windows (new flush-history test, rewritten target-selection tests); Linux CI also runs the new renderer fallback test (21 total).

## What's new in v1.7.0

- **Hotkeys while gaming**: clip and long-recording hotkeys now keep firing when Starry is minimized, hidden to the tray, or buried behind a fullscreen game. Closing the window hides it from the taskbar and Alt+Tab while the capture loop keeps ticking; opening Starry from the tray restores the window. (Windows; on Linux there is no tray and closing quits as before.)
- **Game audio only**: on Windows, system capture now targets the game in focus instead of the whole desktop. Starry finds the fullscreen foreground app, asks Windows for per-process loopback on that app's audio session (`VAD\Process_Loopback`), and records only that process tree — music, Discord, and browser audio stay out of the clip. The target sticks while the game keeps running and switches when another fullscreen game takes focus. If a process cannot be isolated (or no game is in focus) Starry falls back to all desktop audio and says so in the status line: `Desktop audio ready · no game in focus` or `Desktop audio ready · <app> couldn't be isolated · all desktop audio`. Toggle in the wizard, **Settings → Capture → Game audio only**, or in `config.json` (`game_audio_only`, on by default). On Linux the default sink's monitor is still recorded (toggle stored, no effect).
- **Built-in clip player**: clicking a clip in the Clips library or Home's Recent captures now plays it in a modal right inside Starry — no system player, no `ffplay.exe`. Video is decoded by the bundled `ffmpeg` to 960×540 RGBA at 60 fps and presented on a wall-clock timeline; audio is decoded separately and rendered straight to the default output device (WASAPI shared-mode on Windows, `pw-play` with `aplay` fallback on Linux). Includes play/pause (click the video, the button, or Space), seek and drag-scrub on the timeline, Left/Right arrows for ±5 s, a volume slider, elapsed/total time, Esc or Close to dismiss, auto-pause when the window is minimized or the clip ends, and silent video if the clip has no audio or no output device exists.
- **Smoother clips**: every encoder arg set now ends with `-r 60 -fps_mode cfr`, so Desktop Duplication's change-driven frame delivery is resampled to a uniform 1/60 s frame timeline. Clips play back without the stutter caused by gappy timestamps (measured 300/300 evenly spaced frames over 5 s).
- **Tests**: added unit tests for game-target selection (fullscreen only, sticky while alive, drops dead targets, excluded apps).

## What's new in v1.6.0

- **Microphone capture, mixed with desktop audio**: Starry records the default microphone in parallel with desktop loopback and sums both into the same clip and long-recording audio track. On Windows the mic is the default WASAPI capture endpoint; on Linux it is the default PulseAudio/PipeWire source through `parec` (pipewire-pulse). The two streams are aligned by wall clock (QPC) before mixing, so one thread never overwrites the other, and disabling the microphone leaves desktop audio untouched.
- **Toggle it during setup**: the wizard's **Capture & audio** step shows the live desktop-audio status with a **Microphone** switch beside it, and the **Ready** step repeats the switch and summary; the choice is applied the moment you click **Start Starry**. It can also be changed later in **Settings → Capture → Microphone**.
- **Status everywhere**: Home's Capture status, Settings, the wizard, About and diagnostics all show the microphone state (on/ready, starting, off, or the exact error if no input device is available). Clips keep desktop audio if the microphone is unavailable.
- **Tests**: added unit tests for QPC timeline alignment and microphone/desktop mixing and clamping.

## What's new in v1.5.0

- **Editions**: the Windows build is **Star Edition** and the Linux build is **Jeremy Version**. The edition shows in the window title, welcome screen, sidebar, wizard footer, About card and diagnostics, tray tooltip, and selftest banner.
- **Slimmer Windows package**: the zip now ships only `Starry.exe`, `ffmpeg.exe` and the FFmpeg license. `ffplay.exe` and `ffprobe.exe` are gone: clip playback uses the bundled `ffplay` when present and otherwise opens the clip in the system player (already the fallback path), and `--selftest` verifies streams with FFmpeg's own decode/stream report when `ffprobe` is absent. `Starry-Star-Edition-Setup.zip` drops from 124.6 MB to 40.4 MB and the extracted folder from 339 MB to 109 MB.
- **Smaller binary**: release profile now uses `opt-level = "z"`, fat LTO, one codegen unit and `panic = "abort"`. `Starry.exe` drops from 5.8 MB to 3.6 MB, idle working set is ~10 MB.
- **Artifact names**: `Starry-Star-Edition-Setup.zip` (Windows) and `Starry-Jeremy-Version-Linux-x86_64.tar.gz` (Linux).

## What's new in v1.4.0

- **Native PipeWire audio on Linux**: desktop audio is captured straight from the default output sink's monitor over PipeWire (48 kHz stereo s16, no `parec` binary or PulseAudio compatibility layer needed). When native PipeWire capture is unavailable the audio thread falls back to `parec` automatically; the audio status chip names which path is active (`PipeWire monitor` vs `PulseAudio monitor`).
- **One screen-share prompt, not two**: the wizard's capture test keeps its ScreenCast session cached for 30 seconds, so the real capture started right after reuses the portal session and opens a PipeWire remote on it instead of showing the picker again. If the cached session went stale (monitor unplugged, share ended), Starry closes it and falls back to a fresh picker.
- **Honest stream-state handling**: a PipeWire stream `Error` is fatal at any time; `Paused` / `Unconnected` end the capture only after the stream had reached `Streaming` (the normal connect sequence passes through `Paused` and is no longer mistaken for a dead stream). A frame whose size differs from the negotiated stream (compositor reconfigured the monitor) ends the capture with an error instead of silently dropping frames or repeating the last one.
- **Shortcut resilience**: `ShortcutsChanged` from the compositor now updates the live Active/Failed states of each binding (e.g. the desktop unbinds a chord). When the portal session is closed by the compositor (share revoked, portal restart), Starry rebuilds the session and rebinds the current chords; if that happens while bindings are paused for chord capture, the rebind waits for Resume. A bind error caused by the portal being missing or incompatible still falls back to X11 grabs; a dialog the user cancelled keeps the portal session and marks the affected actions Failed instead of dropping to X11.
- **Cleaner startup failure**: if the frame feeder thread cannot spawn, FFmpeg is killed, reaped and the portal session closed instead of leaving a stalled child behind.
- **Tests**: added unit tests for bind error classification, shortcut state mapping, `ShortcutsChanged` state updates, stream pause/error handling after streaming starts, frame dimension change detection, and the portal cache window.

## What's new in v1.3.0

- **Native Wayland capture**: on a Wayland session Starry records through the XDG desktop portal (ScreenCast) and reads the compositor's PipeWire stream, pumping raw frames into FFmpeg at 60 fps and scaling/letterboxing to 1920×1080. The first capture shows the system screen-share picker; the choice is remembered with a restore token (`$XDG_CONFIG_HOME/starry/portal_restore_token`, or `~/.config/starry/portal_restore_token`). The monitor picker shows a single entry: `Display 1 · System screen share`.
- **Native Wayland hotkeys**: global hotkeys go through the GlobalShortcuts portal, so the three clip hotkeys and the long-recording hotkey work in native Wayland windows, not just XWayland. Editing a hotkey rebinds through the portal; when capturing a new chord Starry pauses the portal bindings instead of letting them fire. If the GlobalShortcuts portal is unavailable, Starry falls back to X11 grabs (XWayland) automatically.
- **No more Wayland banner**: the amber "Wayland session detected" warning is gone. Starry only warns when neither `DISPLAY` nor `WAYLAND_DISPLAY` is set (no display server at all). X11 sessions keep the existing `x11grab` + `XGrabKey` path unchanged.
- **New Linux build/runtime requirements**: PipeWire development headers (`libpipewire-0.3-dev`, `libspa-0.2-dev`) and Clang (`clang`, `libclang-dev`) for the PipeWire bindings; at runtime `pipewire` and the desktop portal (`xdg-desktop-portal` plus your desktop's backend, e.g. `xdg-desktop-portal-gnome`, `xdg-desktop-portal-kde`, or `xdg-desktop-portal-wlr`).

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

Unzip `Starry-Star-Edition-Setup.zip` and run `Starry.exe`. The folder is self-contained: `Starry.exe` plus `ffmpeg.exe` and `FFMPEG-LICENSE.txt`. No installer. Clips play in Starry's built-in player (the bundled `ffmpeg.exe` does the decoding).

**Requirements:** Windows 10/11 (64-bit), a GPU with a working H.264 encoder (AMD AMF, NVIDIA NVENC, Intel QSV) or a fast CPU for the `libx264` fallback. Capture uses Desktop Duplication.

### Linux

Download `Starry-Jeremy-Version-Linux-x86_64.tar.gz`, unpack, and run `./Starry/Starry`. Starry does not bundle FFmpeg on Linux; install it from your distro (or point `STARRY_FFMPEG` at a binary, or set the path in Settings).

Runtime packages (Debian/Ubuntu names):

```
sudo apt install ffmpeg pulseaudio-utils x11-xserver-utils
```

- `ffmpeg` — encoding and built-in clip playback decoding (`ffprobe` ships with the same package); capture uses `x11grab` on X11 and a PipeWire stream from the ScreenCast portal on Wayland
- `pulseaudio-utils` — `parec` fallback for recording what your speakers play when native PipeWire monitor capture is unavailable (on PipeWire, install `pipewire-pulse`; its Pulse compatibility layer provides `parec` as well). On a PipeWire session Starry captures the default sink's monitor natively and does not need `parec`.
- `x11-xserver-utils` — optional, provides `xrandr` for multi-monitor names and geometry on X11. Without it Starry captures the whole X screen as Display 1.

Wayland sessions also need the runtime pieces the portal and PipeWire stack provides:

```
sudo apt install pipewire xdg-desktop-portal xdg-desktop-portal-gnome   # or -kde / -wlr to match your desktop
```

The PipeWire libraries are linked into the Starry binary; building from source needs the development packages listed under **Build from source**.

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

CachyOS's KDE Plasma defaults to Wayland, and Starry runs there natively: capture uses the ScreenCast portal + PipeWire and hotkeys use the GlobalShortcuts portal. An X11 session (`Plasma (X11)`, install `plasma-x11-session` if it isn't listed) still works through `x11grab` + `XGrabKey`. Starry only shows an amber banner in the wizard when neither `DISPLAY` nor `WAYLAND_DISPLAY` is set (no display server at all).

**Session requirements:** run Starry under **Wayland** (with `xdg-desktop-portal` and a portal backend that implements ScreenCast and GlobalShortcuts — GNOME, KDE Plasma, and wlroots compositors with `xdg-desktop-portal-wlr` all do) or under **X11** / **XWayland**. On Wayland the first capture opens the system screen-share picker; the selection is saved with a restore token so later starts skip the picker. Hotkeys are bound through the GlobalShortcuts portal (the desktop may ask you to confirm them once); if the portal is missing, Starry falls back to X11 grabs, which only see XWayland windows.

Linux specifics:

- **Wayland capture.** On a Wayland session Starry opens a ScreenCast portal session for a monitor, reads the PipeWire stream the compositor hands back, and pipes raw BGRx frames into FFmpeg at 60 fps (FFmpeg scales and letterboxes to 1920×1080). The first run shows the system picker; the restore token is stored in `$XDG_CONFIG_HOME/starry/portal_restore_token` (or `~/.config/starry/portal_restore_token`) so later captures reconnect without asking again. The wizard's capture test keeps its portal session cached for 30 seconds so the capture started right after reuses it without a second picker. Cancel the picker and the wizard reports "screen share was cancelled". The monitor picker shows a single entry (`Display 1 · System screen share`), since the compositor chooses the screen. A stream that pauses after it started, reports an error, or changes frame size ends the capture cleanly instead of repeating a stale frame.
- **Wayland hotkeys.** Global shortcuts go through the GlobalShortcuts portal. While you record a new chord in the wizard or Settings, the portal bindings are paused so the keys reach the window, then rebound when capture ends (only if bindings changed). Live `ShortcutsChanged` updates refresh each binding's state, and a session closed by the compositor is rebuilt and rebound automatically. If the portal is unavailable, Starry falls back to X11 grabs on XWayland; cancelling the shortcut dialog keeps the portal path with the affected actions marked Failed.
- **Multi-monitor.** On X11, with `xrandr` installed, Settings → Capture and the wizard list every monitor (`Display 1 · DP-1`, …). The selected monitor's geometry is passed directly to `x11grab` (`-video_size WxH` and `display+X,Y`) so laptop displays, ultrawides and side-by-side setups capture their own region and letterbox to 1920×1080. Without `xrandr`, Display 1 captures the full X screen. The monitor list is cached for 8 seconds.
- **System audio + microphone.** The default sink's monitor is recorded — natively over PipeWire (`stream.capture.sink`, 48 kHz stereo s16), falling back to `parec --device=@DEFAULT_MONITOR@` when native PipeWire capture is not available. When the microphone switch is on, the default capture source is recorded through `parec` (pipewire-pulse) and mixed with the monitor by wall-clock position. Native PipeWire capture only follows output sinks, so the microphone path always goes through the Pulse compatibility layer. Per-process game audio isolation is a Windows-only feature; Linux always records the default sink monitor (the `game_audio_only` flag is stored but has no effect). Built-in clip playback renders audio through `pw-play`, falling back to `aplay` if `pw-play` is absent or dies before streaming (and retrying a backend that dies mid-playback).
- **Clip app labels** are read in-process from `_NET_ACTIVE_WINDOW` → `_NET_WM_PID` → `/proc/<pid>/comm` (with `WM_CLASS` as a fallback) every 350 ms; desktop shells, file managers, and Starry itself fall back to "Desktop".
- **No tray icon.** Closing the window quits on Linux. The tray setting is hidden.
- **Start with login** writes an XDG autostart entry.
- **Show in folder** opens the containing folder with `xdg-open`.
- **Desktop entry:** `starry.desktop` is included in the tarball if you want a launcher icon.
- **CPU / RAM chips** are read from `/proc`.
- **Low idle wakeups**: the hotkey thread blocks in `poll(2)` and wakes only on X events or commands; the UI repaints at 2 fps when idle and 30 fps only while recording, testing, or animating.
- `./Starry --selftest` runs a headless end-to-end check (capture, loopback audio, clip save, long recording, stream validation via ffprobe or FFmpeg's own report) and logs to `$TMPDIR/starry-selftest.log`.

## First run

A 5-step setup wizard opens:

1. **Welcome** — what Starry does.
2. **Capture** — picks the fastest working encoder (on Windows AMD → NVIDIA → Intel → CPU; on Linux NVIDIA → Intel → CPU), lists the live audio status with a **Game audio only** switch (Windows) and a **Microphone** on/off switch, and offers **Test capture**: it records a real 1.6 s clip from the selected display with the chosen encoder, decodes a frame from the file, and prints the encode time, file size and encoder. Continue waits until the probe finishes and is blocked while a test is still running.
3. **Clips** — edit each slot's clip length (5–300 s) and rebind the three clip hotkeys plus the long-recording hotkey. Click a hotkey, press the new chord (modifiers held, F1–F24, letters, digits, or navigation keys). Esc cancels; conflicts are shown per slot. Hotkeys can be left as **Not set**; any assigned chord must be valid and unique.
4. **Folder** — pick where clips go and edit the saved-file name format. Tokens: `{game}`, `{date}`, `{time}`, `{timestamp}`, `{kind}` (with `{kind}` becoming `clip<N>` or `recording`). The folder is created if needed and checked for real write access (a probe file is written and removed) as you type; it reports how many existing clips are already there, and Continue stays blocked until the folder is writable.
5. **Ready** — full summary, including the selected display by name, encoder, audio/microphone state, buffer length, clips folder, hotkeys, a **Game audio only** switch, a **Record microphone** switch, and a **Start Starry when I sign in** switch; **Start Starry** saves, applies the audio choices, and starts the replay buffer.

Defaults: clip slots 15 s / 30 s / 60 s on `F8` / `F9` / `F10`, long recording on `Ctrl+Shift+R`.

Each step fades in, and the wizard reopens from Settings → App → Setup wizard without losing your settings.

## Daily use

- **Hotkeys** work globally, even when Starry is unfocused, minimized, or hidden in the tray, unless a higher-priority chord is already taken; Settings → Clips shows each binding's live state. Closing the window on Windows hides it from the taskbar and Alt+Tab; click the tray icon to bring it back (or use the tray menu's Show / Quit).
- **Clip save** grabs the last N seconds from the rolling buffer, muxes the matching audio into an MP4, and writes a `.mp4.meta.json` sidecar next to it.
- **Long recording** streams to disk until you toggle it off, with no time limit.
- **Clips library**: thumbnails, filter, Play, Show in folder, Delete (asks for confirmation). Deleting removes the MP4 and its sidecar only. **Play** opens Starry's built-in player: click the video or press Space to play/pause, click or drag the timeline to seek, Left/Right arrows jump ±5 s, slider sets volume, Esc or Close returns to the library; minimizing Starry pauses playback.
- **Capture / Buffer**: display, bitrate, buffer length (how far back clips can reach), game audio only (Windows per-process capture), microphone on/off (mixed with system audio), encoder, and folder. Changing capture settings restarts the buffer on the next save.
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

- **Windows package:** `powershell -ExecutionPolicy Bypass -File .\build.ps1` (set `FFMPEG_BIN` or `-FfmpegBin` if FFmpeg isn't at the default path). It refreshes `dist\Starry\` and `dist\Starry-Star-Edition-Setup.zip`.
- **Linux package:** `bash build-linux.sh` on a Linux host with `pkg-config`, `libgtk-3-dev`, `libxkbcommon-dev`, `libx11-dev`, `libxcb1-dev`, `libwayland-dev`, `libpipewire-0.3-dev`, `libspa-0.2-dev`, `clang`, `libclang-dev`. Output: `dist/Starry-Jeremy-Version-Linux-x86_64.tar.gz`.
- **CI:** pushing a `v*` tag runs the unit tests (`cargo test --release --locked`), builds the Linux tarball on `ubuntu-24.04`, and attaches it to that GitHub release (`.github/workflows/release.yml`). It can also be run manually for an existing tag.
- **Selftest:** `Starry.exe --selftest` (Windows) or `./Starry --selftest` (Linux). Needs FFmpeg on PATH or configured (`ffprobe` optional; FFmpeg's stream report is used when it is absent); exits 0 on pass.

## Notes

- Microphone capture is on by default (`record_mic` in `config.json`). Turn it off in the wizard or Settings → Capture to record desktop audio only.
- Game audio only is on by default (`game_audio_only` in `config.json`; configs saved before v1.7.0 load it as on). Turn it off in the wizard or Settings → Capture to record all desktop audio.
- Per-process loopback needs Windows 10 build 20348 or newer (Windows 11 has it). On older builds activation fails and Starry automatically records all desktop audio with a `couldn't be isolated` note in the status line.
- Sidecars are plain JSON (`kind`, duration, start time, source app label, codec info) and are ignored by players.
- Windows screen capture uses DXGI Desktop Duplication; if the desktop is fully static FFmpeg slows to a trickle, which is normal. Output is pinned to constant 60 fps (`-r 60 -fps_mode cfr`) so clips have a uniform frame timeline regardless of how often the screen changed.
- Linux runtime behaviour (PulseAudio monitor, x11grab/XGrabKey on X11, ScreenCast + PipeWire and GlobalShortcuts portals on Wayland) is built and packaged in CI; if `parec` is missing the audio chip reports the exact error rather than failing silently.

## License

MIT — see [LICENSE](LICENSE).
