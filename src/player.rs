//! Built-in clip player: a modal preview inside Starry's own window.
//!
//! Video is decoded by ffmpeg to raw RGBA frames on a worker thread and
//! presented against a wall-clock timeline (so playback is paced by time, not
//! by whatever rate the decoder happens to produce frames). Audio is decoded
//! by a second ffmpeg process and pushed straight to the default output
//! device: WASAPI shared-mode render on Windows, PipeWire/PulseAudio CLI on
//! Linux. A clip with no audio, or a machine with no output device, still
//! plays video silently.

use std::collections::VecDeque;
use std::io::Read;
#[cfg(target_os = "linux")]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, ColorImage, CornerRadius, FontId, Frame, Id, Margin, Pos2, Rect,
    RichText, Sense, Stroke, TextureHandle, TextureOptions, Vec2,
};

use crate::platform;

const PW: usize = 960;
const PH: usize = 540;
const FRAME_BYTES: usize = PW * PH * 4;
const PFPS: f64 = 60.0;
const AUDIO_RATE: u32 = 48_000;
const AUDIO_CHANNELS: usize = 2;
const AUDIO_BYTES_PER_FRAME: usize = AUDIO_CHANNELS * 2;
/// About two seconds of decoded audio queued ahead of the render thread.
const AUDIO_QUEUE_CAP_SAMPLES: usize = AUDIO_RATE as usize * AUDIO_CHANNELS * 2;

const PANEL: Color32 = Color32::from_rgb(11, 16, 33);
const CARD_HI: Color32 = Color32::from_rgb(23, 33, 64);
const BORDER: Color32 = Color32::from_rgb(33, 46, 82);
const TEXT: Color32 = Color32::from_rgb(234, 240, 255);
const MUTED: Color32 = Color32::from_rgb(138, 153, 194);
const ACCENT: Color32 = Color32::from_rgb(99, 140, 255);
const RED: Color32 = Color32::from_rgb(248, 113, 113);

enum VideoMsg {
    Frame { gen: u64, idx: u64, buf: Vec<u8> },
    Error(String),
}

/// One pending decode request: generation tag plus start time in seconds.
struct JobSlot {
    pending: Mutex<Option<(u64, f64)>>,
    cv: Condvar,
}

impl JobSlot {
    fn new() -> Self {
        Self {
            pending: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    fn post(&self, job: (u64, f64)) {
        *self.pending.lock().unwrap() = Some(job);
        self.cv.notify_all();
    }

    /// Blocks until a job is posted or the player is stopped.
    fn take(&self, stop: &AtomicBool) -> Option<(u64, f64)> {
        let mut guard = self.pending.lock().unwrap();
        loop {
            if let Some(j) = guard.take() {
                return Some(j);
            }
            if stop.load(Ordering::SeqCst) {
                return None;
            }
            let (g, _) = self
                .cv
                .wait_timeout(guard, Duration::from_millis(100))
                .unwrap();
            guard = g;
        }
    }
}

struct AudioQueue {
    gen: u64,
    samples: VecDeque<i16>,
}

struct Ctrl {
    gen: AtomicU64,
    stop: Arc<AtomicBool>,
    video_child: Mutex<Option<(u64, Child)>>,
    audio_child: Mutex<Option<(u64, Child)>>,
}

/// Kill and reap whatever decoder child is in `slot`, if any.
fn take_child(slot: &Mutex<Option<(u64, Child)>>) {
    if let Some((_, mut c)) = slot.lock().unwrap().take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

// ------------------------------------------------------------------ ffmpeg args

fn ffmpeg_video_cmd(ffmpeg: &Path, path: &Path, start: f64) -> Command {
    let mut cmd = Command::new(ffmpeg);
    platform::hide_console(&mut cmd);
    cmd.args(["-hide_banner", "-loglevel", "error"]);
    if start > 0.0 {
        cmd.args(["-ss", &format!("{start:.6}")]);
    }
    cmd.arg("-i").arg(path);
    cmd.args([
        "-an",
        "-sn",
        "-dn",
        "-vf",
        "scale=960:540:flags=fast_bilinear",
        "-pix_fmt",
        "rgba",
        "-r",
        "60",
        "-f",
        "rawvideo",
        "pipe:1",
    ]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    cmd
}

fn ffmpeg_audio_cmd(ffmpeg: &Path, path: &Path, start: f64) -> Command {
    let mut cmd = Command::new(ffmpeg);
    platform::hide_console(&mut cmd);
    cmd.args(["-hide_banner", "-loglevel", "error"]);
    if start > 0.0 {
        cmd.args(["-ss", &format!("{start:.6}")]);
    }
    cmd.arg("-i").arg(path);
    cmd.args([
        "-vn",
        "-sn",
        "-dn",
        "-f",
        "s16le",
        "-ar",
        "48000",
        "-ac",
        "2",
        "pipe:1",
    ]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    cmd
}

/// Fill `buf` with one whole frame. `Ok(false)` on EOF (including a partial
/// trailing frame, which is discarded).
fn read_frame(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<bool> {
    let mut off = 0;
    while off < buf.len() {
        match r.read(&mut buf[off..]) {
            Ok(0) => return Ok(false),
            Ok(n) => off += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn next_buf(free_rx: &Receiver<Vec<u8>>) -> Vec<u8> {
    match free_rx.try_recv() {
        Ok(mut b) if b.len() == FRAME_BYTES => {
            b.fill(0);
            b
        }
        _ => vec![0u8; FRAME_BYTES],
    }
}

// ------------------------------------------------------------------ workers

fn video_worker(
    ffmpeg: PathBuf,
    path: PathBuf,
    ctrl: Arc<Ctrl>,
    slot: Arc<JobSlot>,
    tx: SyncSender<VideoMsg>,
    free_rx: Receiver<Vec<u8>>,
) {
    loop {
        let Some((my_gen, start)) = slot.take(&ctrl.stop) else {
            return;
        };
        let mut cmd = ffmpeg_video_cmd(&ffmpeg, &path, start);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(_) => {
                let _ = tx.send(VideoMsg::Error(
                    "Couldn't start ffmpeg to decode this clip".into(),
                ));
                continue;
            }
        };
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            let _ = tx.send(VideoMsg::Error("ffmpeg returned no video pipe".into()));
            continue;
        };
        // Publish the child so a seek can kill it while we are blocked on a
        // full frame channel or an empty pipe.
        {
            let mut g = ctrl.video_child.lock().unwrap();
            if ctrl.gen.load(Ordering::SeqCst) != my_gen || ctrl.stop.load(Ordering::SeqCst) {
                drop(g);
                let _ = child.kill();
                let _ = child.wait();
                continue;
            }
            *g = Some((my_gen, child));
        }

        let mut idx = 0u64;
        let mut buf = next_buf(&free_rx);
        loop {
            if ctrl.stop.load(Ordering::SeqCst) || ctrl.gen.load(Ordering::SeqCst) != my_gen {
                break;
            }
            match read_frame(&mut stdout, &mut buf) {
                Ok(true) => {
                    if tx
                        .send(VideoMsg::Frame {
                            gen: my_gen,
                            idx,
                            buf,
                        })
                        .is_err()
                    {
                        break;
                    }
                    idx += 1;
                    buf = next_buf(&free_rx);
                }
                Ok(false) | Err(_) => break,
            }
        }
        take_child(&ctrl.video_child);
        if idx == 0
            && ctrl.gen.load(Ordering::SeqCst) == my_gen
            && !ctrl.stop.load(Ordering::SeqCst)
        {
            let _ = tx.send(VideoMsg::Error("Couldn't decode video from this clip".into()));
        }
    }
}

fn audio_worker(
    ffmpeg: PathBuf,
    path: PathBuf,
    ctrl: Arc<Ctrl>,
    slot: Arc<JobSlot>,
    q: Arc<Mutex<AudioQueue>>,
) {
    loop {
        let Some((my_gen, start)) = slot.take(&ctrl.stop) else {
            return;
        };
        let mut cmd = ffmpeg_audio_cmd(&ffmpeg, &path, start);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(_) => continue,
        };
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            continue;
        };
        {
            let mut g = ctrl.audio_child.lock().unwrap();
            if ctrl.gen.load(Ordering::SeqCst) != my_gen || ctrl.stop.load(Ordering::SeqCst) {
                drop(g);
                let _ = child.kill();
                let _ = child.wait();
                continue;
            }
            *g = Some((my_gen, child));
        }

        let mut raw = [0u8; 8192];
        let mut carry: Option<u8> = None;
        'decode: loop {
            if ctrl.stop.load(Ordering::SeqCst) || ctrl.gen.load(Ordering::SeqCst) != my_gen {
                break;
            }
            // Backpressure: wait for the render thread to drain the queue so
            // decoder memory stays bounded while paused or seeked.
            loop {
                if ctrl.stop.load(Ordering::SeqCst) || ctrl.gen.load(Ordering::SeqCst) != my_gen {
                    break 'decode;
                }
                let ql = q.lock().unwrap();
                if ql.samples.len() < AUDIO_QUEUE_CAP_SAMPLES {
                    break;
                }
                drop(ql);
                thread::sleep(Duration::from_millis(4));
            }
            let n = match stdout.read(&mut raw) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let mut samples: Vec<i16> = Vec::with_capacity((n + 1) / 2);
            let mut i = 0;
            if let Some(prev) = carry.take() {
                samples.push(i16::from_le_bytes([prev, raw[0]]));
                i = 1;
            }
            while i + 1 < n {
                samples.push(i16::from_le_bytes([raw[i], raw[i + 1]]));
                i += 2;
            }
            if i < n {
                carry = Some(raw[i]);
            }
            let mut ql = q.lock().unwrap();
            if ql.gen == my_gen {
                ql.samples.extend(samples);
            }
        }
        take_child(&ctrl.audio_child);
    }
}

// ------------------------------------------------------------------ audio output

#[cfg(windows)]
fn audio_render_worker(
    q: Arc<Mutex<AudioQueue>>,
    playing: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    volume: Arc<AtomicU32>,
) {
    use windows::Win32::Media::Audio::{
        eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
    };
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return;
        };
        let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) else {
            return;
        };
        let Ok(client): Result<IAudioClient, _> = device.Activate(CLSCTX_ALL, None) else {
            return;
        };
        let wfx = WAVEFORMATEX {
            wFormatTag: 1, // WAVE_FORMAT_PCM
            nChannels: AUDIO_CHANNELS as u16,
            nSamplesPerSec: AUDIO_RATE,
            nAvgBytesPerSec: AUDIO_RATE * AUDIO_BYTES_PER_FRAME as u32,
            nBlockAlign: AUDIO_BYTES_PER_FRAME as u16,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let flags =
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        // 100 ms shared-mode buffer; writing whatever is free every few ms
        // keeps the device fed without needing an event handle.
        if client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, &wfx, None)
            .is_err()
        {
            return;
        }
        let Ok(render): Result<IAudioRenderClient, _> = client.GetService() else {
            return;
        };
        let Ok(buffer_frames) = client.GetBufferSize() else {
            return;
        };
        if buffer_frames == 0 || client.Start().is_err() {
            return;
        }

        let mut scratch: Vec<i16> = Vec::new();
        while !stop.load(Ordering::Relaxed) {
            let Ok(padding) = client.GetCurrentPadding() else {
                break;
            };
            let avail = buffer_frames.saturating_sub(padding);
            if avail > 0 {
                let Ok(ptr) = render.GetBuffer(avail) else {
                    break;
                };
                let frames = avail as usize;
                let dst = std::slice::from_raw_parts_mut(ptr as *mut i16, frames * AUDIO_CHANNELS);
                let mut filled_frames = 0usize;
                if playing.load(Ordering::Relaxed) {
                    let gain = f32::from_bits(volume.load(Ordering::Relaxed)).clamp(0.0, 1.0);
                    let mut ql = q.lock().unwrap();
                    let want = (frames * AUDIO_CHANNELS).min(ql.samples.len() & !1);
                    scratch.clear();
                    scratch.extend(ql.samples.drain(..want));
                    drop(ql);
                    filled_frames = scratch.len() / AUDIO_CHANNELS;
                    if gain >= 0.999 {
                        dst[..scratch.len()].copy_from_slice(&scratch);
                    } else {
                        for (d, s) in dst.iter_mut().zip(scratch.iter()) {
                            *d = (*s as f32 * gain) as i16;
                        }
                    }
                }
                let rest = filled_frames * AUDIO_CHANNELS;
                dst[rest..].fill(0);
                let _ = render.ReleaseBuffer(avail, 0);
            }
            thread::sleep(Duration::from_millis(4));
        }
        let _ = client.Stop();
    }
}

/// Linux render backends, in preference order. PipeWire first (modern desktop
/// default), ALSA `aplay` second (bare boxes and PulseAudio-only setups where
/// `pw-play` is absent or cannot connect).
#[cfg(target_os = "linux")]
const LINUX_RENDER_BACKENDS: &[(&str, &[&str])] = &[
    (
        "pw-play",
        &["--format=s16", "--rate=48000", "--channels=2", "-"],
    ),
    (
        "aplay",
        &[
            "-q", "-t", "raw", "-f", "S16_LE", "-r", "48000", "-c", "2", "-",
        ],
    ),
];

#[cfg(target_os = "linux")]
fn audio_render_worker(
    q: Arc<Mutex<AudioQueue>>,
    playing: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    volume: Arc<AtomicU32>,
) {
    run_linux_render_with_backends(LINUX_RENDER_BACKENDS, &q, &playing, &stop, &volume);
}

/// Pump queued PCM into the first render backend that stays alive. A backend
/// that cannot spawn, or dies before proving it accepts a stream, falls through
/// to the next one; a backend that had been streaming for a while (device
/// hotplug, audio server restart) gets a 200 ms pause and one fresh start before
/// the next backend is tried. Returns when stop is set or every backend failed.
#[cfg(target_os = "linux")]
fn run_linux_render_with_backends(
    backends: &[(&str, &[&str])],
    q: &Mutex<AudioQueue>,
    playing: &AtomicBool,
    stop: &AtomicBool,
    volume: &AtomicU32,
) {
    // 20 ms chunks; the audio server's pipe backpressure provides the pacing.
    const CHUNK_FRAMES: usize = 960;
    // A stream that accepted this many 20 ms chunks (600 ms) was healthy;
    // dying after that is treated as a transient backend reset, not a bad
    // backend. A 64 KiB pipe buffers ~17 chunks, so a binary that exits without
    // reading its stdin fails the write well before this threshold.
    const HEALTHY_CHUNKS: u32 = 30;
    let mut chunk: Vec<i16> = vec![0; CHUNK_FRAMES * AUDIO_CHANNELS];
    let mut bytes: Vec<u8> = Vec::with_capacity(CHUNK_FRAMES * AUDIO_BYTES_PER_FRAME);
    let mut idx = 0usize;
    while idx < backends.len() && !stop.load(Ordering::Relaxed) {
        let (prog, args) = backends[idx];
        let mut cmd = Command::new(prog);
        cmd.args(args);
        platform::hide_console(&mut cmd);
        let child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(_) => {
                idx += 1;
                continue;
            }
        };
        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            idx += 1;
            continue;
        };
        let mut chunks_written: u32 = 0;
        while !stop.load(Ordering::Relaxed) {
            chunk.fill(0);
            if playing.load(Ordering::Relaxed) {
                let gain = f32::from_bits(volume.load(Ordering::Relaxed)).clamp(0.0, 1.0);
                let mut ql = q.lock().unwrap();
                let want = chunk.len().min(ql.samples.len() & !1);
                for (i, s) in ql.samples.drain(..want).enumerate() {
                    chunk[i] = (s as f32 * gain) as i16;
                }
            }
            bytes.clear();
            for s in &chunk {
                bytes.extend_from_slice(&s.to_le_bytes());
            }
            if stdin.write_all(&bytes).is_err() {
                break;
            }
            chunks_written = chunks_written.saturating_add(1);
            thread::sleep(Duration::from_millis(10));
        }
        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if chunks_written >= HEALTHY_CHUNKS {
            // Backend was streaming and then went away (server restart, device
            // change): give it a moment, retry the same backend; a failed retry
            // writes fewer chunks and advances to the next backend below.
            thread::sleep(Duration::from_millis(200));
        } else {
            idx += 1;
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn linux_renderer_falls_back_to_next_backend() {
        let dir = std::env::temp_dir().join(format!(
            "starry-player-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("bad-play");
        let good = dir.join("good-play");
        let out = dir.join("out.raw");
        std::fs::write(&bad, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::write(&good, "#!/bin/sh\nexec cat > \"$1\"\n").unwrap();
        for p in [&bad, &good] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let bad_s = bad.to_str().unwrap().to_string();
        let good_s = good.to_str().unwrap().to_string();
        let out_s = out.to_str().unwrap().to_string();
        let backends: [(&str, &[&str]); 2] = [(&bad_s, &[]), (&good_s, &[&out_s])];

        let q = Mutex::new(AudioQueue {
            gen: 1,
            samples: VecDeque::new(),
        });
        let playing = AtomicBool::new(true);
        let stop = AtomicBool::new(false);
        let volume = AtomicU32::new(1.0f32.to_bits());
        thread::scope(|s| {
            s.spawn(|| run_linux_render_with_backends(&backends, &q, &playing, &stop, &volume));
            // Keep the queue fed: the dying first backend may swallow the
            // first chunk before its pipe breaks, so the fallback must still
            // receive real samples once it takes over.
            for _ in 0..40 {
                {
                    let mut ql = q.lock().unwrap();
                    ql.samples
                        .extend(std::iter::repeat(1000i16).take(960 * AUDIO_CHANNELS));
                }
                thread::sleep(Duration::from_millis(10));
            }
            stop.store(true, Ordering::Relaxed);
        });
        let raw = std::fs::read(&out).unwrap_or_default();
        assert!(
            raw.len() >= 960 * AUDIO_BYTES_PER_FRAME,
            "fallback backend wrote {} bytes",
            raw.len()
        );
        assert!(
            raw.chunks_exact(2)
                .any(|b| i16::from_le_bytes([b[0], b[1]]) == 1000),
            "queued samples never reached the fallback backend"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn audio_render_worker(
    _q: Arc<Mutex<AudioQueue>>,
    _playing: Arc<AtomicBool>,
    _stop: Arc<AtomicBool>,
    _volume: Arc<AtomicU32>,
) {
}

// ------------------------------------------------------------------ player

pub struct Player {
    title: String,
    duration: f64,
    playing: bool,
    base_pos: f64,
    anchor: Instant,
    base_frame: u64,
    scrubbing: bool,
    scrub_pos: f64,
    volume_ui: f32,
    volume: Arc<AtomicU32>,
    playing_flag: Arc<AtomicBool>,
    ctrl: Arc<Ctrl>,
    vjob: Arc<JobSlot>,
    ajob: Arc<JobSlot>,
    video_rx: Receiver<VideoMsg>,
    free_tx: Sender<Vec<u8>>,
    queue: Arc<Mutex<AudioQueue>>,
    frames: VecDeque<(u64, Vec<u8>)>,
    shown: Option<u64>,
    last_gen: u64,
    tex: Option<TextureHandle>,
    error: Option<String>,
    video_thread: Option<JoinHandle<()>>,
    audio_thread: Option<JoinHandle<()>>,
    render_thread: Option<JoinHandle<()>>,
}

impl Player {
    pub fn open(ffmpeg: &Path, path: &Path, title: String, duration: f64) -> Self {
        let duration = if duration.is_finite() && duration > 0.0 {
            duration
        } else {
            0.0
        };
        let (tx, video_rx) = mpsc::sync_channel::<VideoMsg>(2);
        let (free_tx, free_rx) = mpsc::channel::<Vec<u8>>();
        let ctrl = Arc::new(Ctrl {
            gen: AtomicU64::new(0),
            stop: Arc::new(AtomicBool::new(false)),
            video_child: Mutex::new(None),
            audio_child: Mutex::new(None),
        });
        let vjob = Arc::new(JobSlot::new());
        let ajob = Arc::new(JobSlot::new());
        let queue = Arc::new(Mutex::new(AudioQueue {
            gen: 0,
            samples: VecDeque::new(),
        }));
        let playing_flag = Arc::new(AtomicBool::new(false));
        let volume_ui = 85.0f32;
        let volume = Arc::new(AtomicU32::new((volume_ui / 100.0).to_bits()));

        let video_thread = {
            let (ffmpeg, path) = (ffmpeg.to_path_buf(), path.to_path_buf());
            let (ctrl, slot) = (ctrl.clone(), vjob.clone());
            thread::spawn(move || video_worker(ffmpeg, path, ctrl, slot, tx, free_rx))
        };
        let audio_thread = {
            let (ffmpeg, path) = (ffmpeg.to_path_buf(), path.to_path_buf());
            let (ctrl, slot, q) = (ctrl.clone(), ajob.clone(), queue.clone());
            thread::spawn(move || audio_worker(ffmpeg, path, ctrl, slot, q))
        };
        let render_thread = {
            let (q, pf, stop, vol) = (
                queue.clone(),
                playing_flag.clone(),
                ctrl.stop.clone(),
                volume.clone(),
            );
            thread::spawn(move || audio_render_worker(q, pf, stop, vol))
        };
        let mut p = Self {
            title,
            duration,
            playing: false,
            base_pos: 0.0,
            anchor: Instant::now(),
            base_frame: 0,
            scrubbing: false,
            scrub_pos: 0.0,
            volume_ui,
            volume,
            playing_flag,
            ctrl,
            vjob,
            ajob,
            video_rx,
            free_tx,
            queue,
            frames: VecDeque::new(),
            shown: None,
            last_gen: 0,
            tex: None,
            error: None,
            video_thread: Some(video_thread),
            audio_thread: Some(audio_thread),
            render_thread: Some(render_thread),
        };
        p.seek(0.0);
        p.playing = true;
        p.playing_flag.store(true, Ordering::Relaxed);
        p
    }

    fn current_pos(&self) -> f64 {
        if self.playing {
            (self.base_pos + self.anchor.elapsed().as_secs_f64()).min(self.duration)
        } else if self.scrubbing {
            self.scrub_pos
        } else {
            self.base_pos
        }
    }

    fn seek(&mut self, pos: f64) {
        let pos = pos.clamp(0.0, self.duration.max(0.0));
        // Start the decoder on the frame grid point at or before `pos` so the
        // first decoded frame is the frame that belongs on screen there.
        let frame = (pos * PFPS).floor().max(0.0) as u64;
        let start = frame as f64 / PFPS;
        self.base_frame = frame;
        self.base_pos = start;
        self.anchor = Instant::now();
        self.scrubbing = false;
        self.scrub_pos = start;
        self.shown = None;
        let new_gen = self.ctrl.gen.fetch_add(1, Ordering::SeqCst) + 1;
        self.last_gen = new_gen;
        {
            let mut q = self.queue.lock().unwrap();
            q.gen = new_gen;
            q.samples.clear();
        }
        // Kill the decoder children so any blocked pipe read returns at once;
        // the worker threads notice the generation change and pick up the job.
        take_child(&self.ctrl.video_child);
        take_child(&self.ctrl.audio_child);
        while let Ok(msg) = self.video_rx.try_recv() {
            if let VideoMsg::Frame { buf, .. } = msg {
                let _ = self.free_tx.send(buf);
            }
        }
        while let Some((_, buf)) = self.frames.pop_front() {
            let _ = self.free_tx.send(buf);
        }
        self.error = None;
        self.vjob.post((new_gen, start));
        self.ajob.post((new_gen, start));
    }

    fn toggle_play(&mut self) {
        if self.playing {
            self.base_pos = self.current_pos();
            self.playing = false;
            self.playing_flag.store(false, Ordering::Relaxed);
        } else if self.duration > 0.0 {
            if self.base_pos >= self.duration - 0.03 {
                self.seek(0.0);
                self.anchor = Instant::now();
            } else {
                self.anchor = Instant::now();
                self.scrubbing = false;
            }
            self.playing = true;
            self.playing_flag.store(true, Ordering::Relaxed);
        }
    }

    /// Pull newly decoded frames and present the newest one the playback
    /// clock has reached. Returns the index of the frame now on screen.
    fn pump(&mut self, ctx: &egui::Context, pos: f64) {
        while let Ok(msg) = self.video_rx.try_recv() {
            match msg {
                VideoMsg::Frame { gen, idx, buf } => {
                    if gen == self.last_gen {
                        self.frames.push_back((idx, buf));
                    } else {
                        let _ = self.free_tx.send(buf);
                    }
                }
                VideoMsg::Error(e) => {
                    if self.error.is_none() {
                        self.error = Some(e);
                    }
                }
            }
        }
        let target = ((pos * PFPS).floor().max(0.0) as u64).saturating_sub(self.base_frame);
        let mut chosen: Option<(u64, Vec<u8>)> = None;
        while let Some(&(idx, _)) = self.frames.front() {
            if idx > target {
                break;
            }
            let (idx, buf) = self.frames.pop_front().unwrap();
            if let Some((_, old)) = chosen.replace((idx, buf)) {
                let _ = self.free_tx.send(old);
            }
        }
        if let Some((idx, buf)) = chosen {
            if buf.len() == FRAME_BYTES {
                let img = ColorImage::from_rgba_unmultiplied([PW, PH], &buf);
                match self.tex.as_mut() {
                    Some(tex) => tex.set(img, TextureOptions::LINEAR),
                    None => {
                        self.tex = Some(ctx.load_texture(
                            "starry-player-frame",
                            img,
                            TextureOptions::LINEAR,
                        ));
                    }
                }
                self.shown = Some(idx);
            }
            let _ = self.free_tx.send(buf);
        }
        while self.frames.len() > 8 {
            if let Some((_, b)) = self.frames.pop_front() {
                let _ = self.free_tx.send(b);
            }
        }
    }

    /// Draw the modal. Returns `false` when the player should be dismissed.
    pub fn show(&mut self, ctx: &egui::Context) -> bool {
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        if minimized && self.playing {
            self.base_pos = self.current_pos();
            self.playing = false;
            self.playing_flag.store(false, Ordering::Relaxed);
        }

        if self.playing && self.duration > 0.0 {
            let now = self.base_pos + self.anchor.elapsed().as_secs_f64();
            if now >= self.duration {
                self.base_pos = self.duration;
                self.playing = false;
                self.playing_flag.store(false, Ordering::Relaxed);
            }
        }

        let cur = self.current_pos();
        let mut toggle = false;
        let mut jump: Option<f64> = None;
        ctx.input_mut(|i| {
            if i.consume_key(egui::Modifiers::NONE, egui::Key::Space) {
                toggle = true;
            }
            if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft) {
                jump = Some((cur - 5.0).max(0.0));
            }
            if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight) {
                jump = Some((cur + 5.0).min(self.duration));
            }
        });
        if let Some(t) = jump {
            self.seek(t);
        }

        let pos_now = self.current_pos();
        self.pump(ctx, pos_now);

        // Everything the modal closure reads is snapshotted here so the
        // closure borrows locals only; UI intents are applied afterwards.
        let playing = self.playing;
        let scrubbing = self.scrubbing;
        let dur = self.duration;
        let title = self.title.clone();
        let error = self.error.clone();
        let tex_id = self.tex.as_ref().map(|t| t.id());
        let have_frame = self.shown.is_some();
        let frac = if dur > 0.0 {
            (pos_now / dur).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        let mut vol_ui = self.volume_ui;

        let mut close = false;
        let mut clicked_video = false;
        let mut timeline_seek: Option<f64> = None;
        let mut timeline_scrub: Option<f64> = None;
        let mut timeline_release = false;
        let mut vol_changed = false;

        let modal = egui::Modal::new(Id::new("starry_player"))
            .backdrop_color(Color32::from_black_alpha(190))
            .frame(
                Frame::new()
                    .fill(PANEL)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(CornerRadius::same(16))
                    .inner_margin(Margin::same(14)),
            );
        let resp = modal.show(ctx, |ui| {
            ui.set_width(PW as f32);
            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(RichText::new(&title).size(14.5).strong().color(TEXT))
                        .truncate(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if close_button(ui) {
                        close = true;
                    }
                });
            });
            ui.add_space(8.0);

            // ---- video surface
            let (rect, vresp) =
                ui.allocate_exact_size(Vec2::new(PW as f32, PH as f32), Sense::click());
            let p = ui.painter_at(rect);
            p.rect_filled(rect, CornerRadius::same(10), Color32::from_rgb(3, 5, 12));
            if let Some(id) = tex_id {
                p.image(
                    id,
                    rect,
                    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            } else if error.is_none() {
                p.text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    "Loading…",
                    FontId::proportional(14.0),
                    MUTED,
                );
            }
            if !playing && have_frame && error.is_none() && dur > 0.0 {
                let badge = Rect::from_min_size(
                    Pos2::new(rect.left() + 14.0, rect.top() + 14.0),
                    Vec2::new(34.0, 26.0),
                );
                p.rect_filled(
                    badge,
                    CornerRadius::same(8),
                    Color32::from_rgba_unmultiplied(6, 9, 20, 200),
                );
                let c = badge.center();
                p.rect_filled(
                    Rect::from_min_size(Pos2::new(c.x - 5.5, c.y - 6.0), Vec2::new(4.0, 12.0)),
                    CornerRadius::same(1),
                    TEXT,
                );
                p.rect_filled(
                    Rect::from_min_size(Pos2::new(c.x + 1.5, c.y - 6.0), Vec2::new(4.0, 12.0)),
                    CornerRadius::same(1),
                    TEXT,
                );
            }
            if let Some(err) = &error {
                let er = Rect::from_center_size(rect.center(), Vec2::new(rect.width() - 80.0, 64.0));
                p.rect_filled(
                    er,
                    CornerRadius::same(10),
                    Color32::from_rgba_unmultiplied(6, 9, 20, 225),
                );
                p.text(
                    er.center(),
                    Align2::CENTER_CENTER,
                    err,
                    FontId::proportional(13.5),
                    RED,
                );
            }
            if vresp.clicked() {
                clicked_video = true;
            }
            if vresp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }

            // ---- timeline
            ui.add_space(6.0);
            let (trect, tresp) =
                ui.allocate_exact_size(Vec2::new(PW as f32, 18.0), Sense::click_and_drag());
            let bar = Rect::from_min_size(
                Pos2::new(trect.left(), trect.center().y - 3.0),
                Vec2::new(trect.width(), 6.0),
            );
            let hovered = tresp.hovered() || tresp.dragged();
            let tp = ui.painter_at(trect);
            tp.rect_filled(bar, CornerRadius::same(3), BORDER);
            let filled = Rect::from_min_size(bar.min, Vec2::new(bar.width() * frac, bar.height()));
            tp.rect_filled(filled, CornerRadius::same(3), ACCENT);
            let knob_x = bar.left() + bar.width() * frac;
            let knob_r = if hovered || scrubbing { 7.0 } else { 5.5 };
            tp.circle_filled(Pos2::new(knob_x, trect.center().y), knob_r, TEXT);
            if dur > 0.0 {
                if let Some(ptr) = tresp.interact_pointer_pos() {
                    let f = ((ptr.x - bar.left()) / bar.width()).clamp(0.0, 1.0) as f64;
                    if tresp.dragged() {
                        timeline_scrub = Some(f * dur);
                    } else if tresp.clicked() {
                        timeline_seek = Some(f * dur);
                    }
                }
                if tresp.drag_stopped() {
                    timeline_release = true;
                }
            }
            if hovered {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }

            // ---- controls
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let (brect, bresp) = ui.allocate_exact_size(Vec2::splat(38.0), Sense::click());
                let bh = bresp.hovered();
                let bp = ui.painter_at(brect);
                bp.circle_filled(
                    brect.center(),
                    19.0,
                    if bh { ACCENT } else { CARD_HI },
                );
                if bh {
                    bp.circle_stroke(brect.center(), 18.5, Stroke::new(1.0_f32, ACCENT));
                }
                let c = brect.center();
                if playing {
                    bp.rect_filled(
                        Rect::from_min_size(Pos2::new(c.x - 6.0, c.y - 7.0), Vec2::new(4.5, 14.0)),
                        CornerRadius::same(1),
                        TEXT,
                    );
                    bp.rect_filled(
                        Rect::from_min_size(Pos2::new(c.x + 1.5, c.y - 7.0), Vec2::new(4.5, 14.0)),
                        CornerRadius::same(1),
                        TEXT,
                    );
                } else {
                    let t = c + Vec2::new(1.5, 0.0);
                    bp.add(egui::Shape::convex_polygon(
                        vec![
                            t + Vec2::new(-5.5, -8.0),
                            t + Vec2::new(8.5, 0.0),
                            t + Vec2::new(-5.5, 8.0),
                        ],
                        TEXT,
                        Stroke::NONE,
                    ));
                }
                if bresp.clicked() {
                    toggle = true;
                }
                if bh {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }

                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!("{} / {}", fmt_time(pos_now), fmt_time(dur)))
                        .size(13.0)
                        .color(TEXT),
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if flat_button(ui, "Close") {
                        close = true;
                    }
                    ui.add_space(6.0);
                    ui.spacing_mut().slider_width = 110.0;
                    if ui
                        .add(
                            egui::Slider::new(&mut vol_ui, 0.0..=100.0)
                                .show_value(false)
                                .trailing_fill(true),
                        )
                        .changed()
                    {
                        vol_changed = true;
                    }
                    ui.label(RichText::new("Volume").size(12.0).color(MUTED));
                });
            });
            ui.add_space(2.0);
        });

        let should_close = resp.should_close();

        if let Some(sp) = timeline_scrub {
            self.scrubbing = true;
            self.scrub_pos = sp;
        }
        if let Some(t) = timeline_seek {
            self.seek(t);
        }
        if timeline_release && self.scrubbing {
            let p = self.scrub_pos;
            self.seek(p);
        }
        if toggle || clicked_video {
            self.toggle_play();
        }
        if vol_changed {
            self.volume_ui = vol_ui;
            let gain = (vol_ui / 100.0).clamp(0.0, 1.0);
            self.volume.store(gain.to_bits(), Ordering::Relaxed);
        }

        if self.playing {
            // 8 ms cadence: fast enough for smooth 60 fps presentation
            // without spinning the UI thread at display refresh.
            ctx.request_repaint_after(Duration::from_millis(8));
        }
        !(close || should_close)
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.ctrl.stop.store(true, Ordering::SeqCst);
        self.ctrl.gen.fetch_add(1, Ordering::SeqCst);
        self.vjob.cv.notify_all();
        self.ajob.cv.notify_all();
        take_child(&self.ctrl.video_child);
        take_child(&self.ctrl.audio_child);
        // Unblock a video worker parked on a full frame channel.
        while self.video_rx.try_recv().is_ok() {}
        if let Some(h) = self.video_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.audio_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.render_thread.take() {
            let _ = h.join();
        }
    }
}

// ------------------------------------------------------------------ widgets

fn fmt_time(secs: f64) -> String {
    let total = secs.max(0.0).floor() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

fn close_button(ui: &mut egui::Ui) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::click());
    let hov = resp.hovered();
    let p = ui.painter_at(rect);
    if hov {
        p.circle_filled(rect.center(), 15.0, CARD_HI);
    }
    let c = rect.center();
    let col = if hov { TEXT } else { MUTED };
    p.line_segment(
        [c + Vec2::new(-5.0, -5.0), c + Vec2::new(5.0, 5.0)],
        Stroke::new(1.6_f32, col),
    );
    p.line_segment(
        [c + Vec2::new(-5.0, 5.0), c + Vec2::new(5.0, -5.0)],
        Stroke::new(1.6_f32, col),
    );
    if hov {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn flat_button(ui: &mut egui::Ui, text: &str) -> bool {
    let font = FontId::proportional(13.0);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), font, MUTED);
    let size = Vec2::new(galley.size().x + 22.0, 28.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let hov = resp.hovered();
    if hov {
        ui.painter().rect_filled(rect, CornerRadius::same(8), CARD_HI);
    }
    let pos = Pos2::new(
        rect.left() + 11.0,
        rect.center().y - galley.size().y / 2.0,
    );
    ui.painter().galley(pos, galley, if hov { TEXT } else { MUTED });
    if hov {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}
