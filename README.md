# Starry

1080p60 instant replay clipper for Windows. It keeps a rolling buffer of your screen and desktop audio, saves clips of 15 / 30 / 60 seconds on hotkeys (durations and hotkeys are editable), and records unlimited long-form video to MP4. Clips land in a normal folder and play in the bundled player.

## Run it

`dist\Starry\Starry.exe`

The folder is self-contained: `Starry.exe` plus `ffmpeg.exe`, `ffprobe.exe`, `ffplay.exe`. No installer.

**Requirements:** Windows 10/11 (64-bit), a GPU with a working H.264 encoder (AMD AMF, NVIDIA NVENC, Intel QSV) or a fast CPU for the `libx264` fallback. GPU drivers must be current; capture uses Desktop Duplication.

## First run

A 5-step setup wizard opens:

1. **Welcome** — what Starry does.
2. **Capture** — picks the fastest working encoder (AMD → NVIDIA → Intel → CPU), shows the capture format, and lists the desktop loopback audio format. No audio devices to choose.
3. **Clips** — edit each slot's clip length (5–300 s) and rebind the three clip hotkeys plus the long-recording hotkey. Click a hotkey, press the new chord (modifiers held, F1–F24 work alone), `Esc` cancels. Duplicates are rejected with "already used by another action". The Ready step and the Home screen show the values you picked.
4. **Folder** — where MP4s go and how they are named. Default folder: `C:\Users\<you>\Videos\Starry Clips`; default file name format: `{game}_{date}_{time}_{kind}`. The filename field has a live preview (clip, long recording, sidecar) and validates as you type.
5. **Ready** — summary of encoder, display, clip durations, hotkeys, folder and a sample file name; starts capture.

The wizard can be re-run any time from **Settings → Run setup wizard again**.

## Using it

| Action | Default hotkey | On screen |
|---|---|---|
| Save last 15 s | `F8` | Home → Clip 1 tile |
| Save last 30 s | `F9` | Home → Clip 2 tile |
| Save last 60 s | `F10` | Home → Clip 3 tile |
| Start / stop long recording | `Ctrl+Shift+R` | Home → Start / Stop recording button |

- Every clip slot's length (5–300 s) and hotkey, plus the long-recording hotkey, are editable in **Settings → Clips & hotkeys** and in the wizard's **Clips** step. Unsaved edits show `unsaved`; **Save changes** persists them and restarts the hotkey listener and capture so the new buffer length is honoured. While a hotkey row is capturing, global hotkeys are suspended so the key reaches the window.
- Hotkeys are global, so they work while a game has focus. The Home → Hotkeys card shows `active` only if Windows granted the registration.
- **Clips** lists everything in the clips folder, newest first, with duration, size, resolution, audio status and game/desktop label. Each row has **Play**, **Show in folder**, and **Delete** (asks for confirmation).
- **Play** opens the clip in the bundled `ffplay.exe` (`-x 1280 -y 720 -hwaccel auto -autoexit`, fixed 16:9 preview) so playback does not depend on the system's default player. Only one preview runs at a time: pressing Play on another row (or the same row again) kills the current preview and starts the new one.
- Saving a clip happens in the background: the last N seconds of segments are re-muxed with the matching audio slice into one MP4. During the first seconds after startup, or after changing settings, the buffer is still filling and the tiles show `Buffering X / N s`.
- **Long recording** writes from the moment you start until you stop, with no time limit, then appears in Clips as a single MP4. If disk space runs low the capture stops with the real FFmpeg error shown.
- **Settings** — display, bitrate (10–40 Mbps), buffer length (60–300 s, automatically raised to cover the longest clip slot), FFmpeg path, clips folder, file name format (with live example), clip slots & hotkeys, and the setup wizard. Saving settings that affect capture restarts it; saving an invalid file name format is rejected with the reason shown.

## Capture pipeline

- FFmpeg Desktop Duplication (`ddagrab`) captures the selected display at 1920×1080 60 fps.
- On AMD AMF with a 16:9 primary display, scaling and colour conversion stay on the GPU: `ddagrab=...,vpp_amf=w=1920:h=1080:format=nv12:in_color_range=full:out_color_range=studio:color_profile=bt709,hwdownload,format=nv12`. Full-range desktop RGB is converted to studio-range BT.709 NV12 and fed straight to `h264_amf`, with no CPU `swscale` pass. Any other encoder, non-primary monitor or non-16:9 display uses the `swscale` letterbox chain instead, so the output is always 1920×1080 with correct colour.
- Video is encoded as H.264 High, 20 Mbps CBR default, 1-second MPEG-TS segments. Audio is AAC 160 kbps stereo.

## Where files go

- Clips: chosen folder (default `%USERPROFILE%\Videos\Starry Clips`), named by the configurable `filename_format` pattern — default `<Game>_<date>_<time>_clip<N>.mp4` (where N is the slot's duration in seconds at save time) or `_recording.mp4` — each with an `.mp4.meta.json` sidecar (`file_name`, `kind`, `created`, `duration_secs`, `game`, `size_bytes`, `width`, `height`, `fps`, `has_audio`). A name collision gets `_2`, `_3`, … appended before `.mp4`.
- Rolling buffer: `%LOCALAPPDATA%\Starry\ring\session_<pid>\` (1-second MPEG-TS segments, kept on disk — not in RAM — and pruned to the buffer length; removed on exit).
- Config: `%APPDATA%\Starry\config.json` (`setup_complete`, `clips_dir`, `filename_format`, `monitor`, `bitrate_mbps`, `keep_segments`, `ffmpeg_path`, `clips` = array of `{duration_secs, hotkey}`, `long_hotkey`). Out-of-range values are clamped, invalid chords fall back to defaults, invalid filename formats fall back to the default pattern, and duplicate chords are resolved on load.
- Staging for saves/recordings lives under `<clips_dir>\.staging\` and is cleaned up after the MP4 is written.

## File naming

`filename_format` is a plain pattern; the `.mp4` and `.mp4.meta.json` extensions are appended automatically.

| Token | Expands to | Example |
|---|---|---|
| `{game}` | Foreground window label, sanitized to letters/digits/`-`/`_` (max 28 chars, `Desktop` if unknown) | `Valorant` |
| `{date}` | Local date | `2026-12-31` |
| `{time}` | Local time | `21-14-08` |
| `{timestamp}` | `{date}_{time}` | `2026-12-31_21-14-08` |
| `{kind}` | `clip<N>` (`N` = slot duration in seconds at save time) or `recording` | `clip15`, `recording` |

- Default: `{game}_{date}_{time}_{kind}` → `Valorant_2026-12-31_21-14-08_clip15.mp4`.
- Example: `{date}_{game}_{kind}` → `2026-12-31_Valorant_clip15.mp4`; `Clips-{timestamp}-{game}-{kind}` → `Clips-2026-12-31_21-14-08-Valorant-clip15.mp4`.
- Edit it in **Settings → File names** or in the wizard's **Folder** step. Both show a live preview; the wizard preview shows a clip name, a long-recording name and the sidecar.
- Validation: non-empty, at most 120 characters, only known tokens (no unknown `{...}`, no stray `{` or `}`), no `\ / : * ? " < > |` or control characters, no trailing dot/space, no reserved Windows device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`). The expanded name must satisfy the same limits.
- Invalid patterns are rejected on Save and on the wizard's Ready step with the reason shown; a hand-edited `config.json` with a bad pattern falls back to the default on load.

## Resource use

The live chips in the title bar show real numbers every 0.5 s: CPU is Starry plus FFmpeg divided by total logical CPUs; RAM is Starry plus FFmpeg working set. Idle working sets of both Starry and the capture child are trimmed every 8 seconds (`SetProcessWorkingSetSize`) so pages that are not in use do not sit in RAM.

Measured on the build machine (24 logical CPUs, 2560×1440 primary display, 1080p60 capture, `h264_amf` + `vpp_amf`, 20 Mbps, default clip slots):

- **Live GUI, idle/capturing on Home** (sampled every second): CPU **avg 0.74%**, max 2.78% on redraw/save bursts; RAM **avg 33.2 MB total**, max 36.9 MB (Starry ~12–16 MB + FFmpeg ~18–20 MB).
- **Self-test steady state** (fresh capture process, 8 samples over ~8 s): CPU **avg 0.70%**; RAM **116.3 MB** before the trim cadence settles.

Both targets are met: CPU stays under 1.5% average and total RAM stays well under 200 MB while idle or capturing.

## Audio

- **Desktop audio (system loopback)** is captured natively via WASAPI at 48 kHz stereo, i16, kept in an in-memory ring sized from the longest clip slot (max clip + 10 s, clamped 30–315 s), and muxed into clips/recordings as AAC 160 kbps stereo.
- **Silent desktop:** Windows loopback delivers no packets while nothing is playing, so the ring's timeline clock is seeded when loopback capture starts. Reading from the ring then returns silence for gaps, which means clips and recordings made during silence still carry a silent AAC stereo track (`has_audio: true`) instead of losing the audio stream.
- **Long recordings** stream the ring to `audio.pcm` in the staging folder while video is captured. On stop the dumper waits up to 1.2 s for the loopback clock to reach the last video boundary and pads any remaining silence, so audio and video lengths match even when the desktop went quiet before the stop.
- **Microphone is not part of v1.** Settings states this explicitly ("Desktop loopback only — microphone capture is not part of v1"). Only system audio is recorded.

## Self-test

Run the end-to-end check (starts capture, plays a 440 Hz test tone through FFmpeg, saves a 4 s clip and a 5 s recording, verifies both with ffprobe, checks audio is non-silent, samples CPU/RAM, scans the library). The clip uses the default pattern and the recording is saved through a non-default pattern (`{date}_{game}_{kind}`) so custom file naming is exercised through the whole remux and library path:

```powershell
Start-Process .\dist\Starry\Starry.exe -ArgumentList --selftest -Wait -PassThru | Select-Object ExitCode
Get-Content "$env:TEMP\starry-selftest.log"
```

`Starry.exe` is a GUI-subsystem binary, so run it with `Start-Process -Wait` (a plain `&` call returns immediately). Exit code 0 and `SELFTEST PASS` in the log mean everything passed. The log also prints per-sample CPU/RAM and the steady-state summary. Temporary files go to `%TEMP%\starry-selftest\`.

## FFmpeg

Starry ships with FFmpeg 9.1 essentials (`ffmpeg.exe`, `ffprobe.exe`, `ffplay.exe`) beside the exe. Lookup order: `ffmpeg_path` in Settings, `STARRY_FFMPEG` env var, next to `Starry.exe`, `PATH`. If no usable FFmpeg or encoder is found, Home shows **Capture is offline** with the real reason and **Retry capture** / **Open settings** buttons.

## Build from source

```powershell
powershell -ExecutionPolicy Bypass -File .\build.ps1
```

Needs Rust (stable, MSVC toolchain), the `cargo` bin and the MinGW/linker `bin` on PATH (the script prepends `C:\Users\starb\Tools\mingw64\bin` and `%USERPROFILE%\.cargo\bin`), and FFmpeg binaries in `FFMPEG_BIN` (defaults to the machine's `C:\Users\starb\Tools\ffmpeg\ffmpeg-9.1-essentials_build\bin`). Output refreshes `dist\Starry\` and `dist\Starry-Setup.zip`.
