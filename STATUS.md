# Starry — Release Status (v1.2.1)

Last updated: 2027-01-01

## Release

- Tag: `v1.2.1` (commit `b39e8c9`)
- Release: https://github.com/autummnotfound-cpu/starry/releases/tag/v1.2.1
- Assets:
  - `Starry-Setup.zip` (Windows, 124,636,296 bytes; Starry.exe + ffmpeg/ffprobe/ffplay + FFMPEG-LICENSE.txt)
  - `Starry-Linux-x86_64.tar.gz` (Linux, 4,687,369 bytes)
- Repository: https://github.com/autummnotfound-cpu/starry

## What changed in v1.2.1

- Linux capture fixed on FFmpeg 9: removed `-thread_queue_size 1024` from the x11grab input arguments. FFmpeg 9 made that option muxer-only and rejects it before `-i` ("cannot be applied to input url"), which broke the wizard capture test and capture start with exit code 234. Older FFmpeg accepted it; omitting it works on both.
- Added a unit test asserting input options stay before `-i`, the input URL follows `-i`, and `-thread_queue_size` is never emitted.

## v1.2.0 changes (previous release)

- Setup wizard fits 1180×760: all five steps show in full, no scrollbar, footer tagline always visible.
- Home fits one screen at 1180×760: shorter clip tiles, compact long-recording card, 3 compact click-to-play Recent captures cards, fixed-pitch status/hotkey rows, tighter padding and gaps.
- Windows display labels fixed: only active displays are counted, matched to their live resolution (`Display 1 · 1920×1080`, or `Display 1 of N · W×H` when several are active).
- Branding: welcome screen "Welcome to Starry" / "A free, open source clipping software."; `Starry ; clipping is life` in sidebar, wizard footer, Settings About.
- Added MIT `LICENSE`, and `cargo test --release --locked` to the Linux CI workflow.

## Verification (v1.2.1)

- `cargo check --target x86_64-unknown-linux-gnu --tests` — clean.
- `cargo test --release` on Windows — 10 passed, 0 failed.
- `build.ps1` — exit 0; `dist\Starry\Starry.exe` 5.5 MB; `dist\Starry-Setup.zip` 118.9 MB.
- `Starry.exe --selftest` — exit 0, `SELFTEST PASS — 0 failure(s)`.
- GitHub Actions: tag-push run `53181966312` success; dispatched run `53182027537` success. Linux unit tests (14) pass in CI; both release assets attached.
- Local Windows FFmpeg 9.1 reproduces the original error (`-thread_queue_size` before `-i` → exit -22) and accepts the fixed argument shape.

## Known notes

- On a Wayland session Starry captures through XWayland (wizard shows an amber banner): native Wayland windows may capture black and global hotkeys only reach Starry while an XWayland window has focus. X11 session is the reliable choice.
- `v1.1.0` release has no Windows zip. `v1.2.0` release has both assets but its Linux tarball still contains the FFmpeg 9 bug — use v1.2.1 on Linux.
- No Windows installer and no code signing; SmartScreen may warn on first run.
- `STATUS.md` is untracked (local only).
