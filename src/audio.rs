#[cfg(windows)]
use std::ffi::c_void;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::platform::{qpc_freq, qpc_now};

#[cfg(windows)]
use std::mem::ManuallyDrop;
#[cfg(windows)]
use std::ptr::null_mut;
#[cfg(windows)]
use std::sync::mpsc;
#[cfg(windows)]
use windows::core::{w, GUID, Interface, PWSTR};
#[cfg(windows)]
use windows::Win32::Foundation::CloseHandle;
#[cfg(windows)]
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
};
#[cfg(windows)]
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
#[cfg(windows)]
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, BLOB, CLSCTX_ALL, COINIT_MULTITHREADED,
};
#[cfg(windows)]
use windows::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
#[cfg(windows)]
use windows::Win32::System::Variant::VT_BLOB;
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// Default ring length for `AudioService::start()` (selftest / callers that do
/// not size the ring from the configured clip durations).
pub const RING_SECONDS: u64 = 75;
pub const MIN_RING_SECONDS: u64 = 30;
pub const MAX_RING_SECONDS: u64 = 315;
/// KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, declared locally so no extra feature flag is needed.
#[cfg(windows)]
const IEEE_FLOAT_GUID: GUID = GUID::from_u128(0x0000_0003_0000_0010_8000_00aa00389b71);
#[cfg(windows)]
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
#[cfg(windows)]
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

#[derive(Clone, Debug, Default)]
pub enum AudioStatus {
    #[default]
    Starting,
    Running(String),
    Error(String),
    /// Microphone capture is switched off in settings; desktop audio only.
    Disabled,
}

/// A process whose audio is being isolated (the focused game or app).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct GameTarget {
    pub pid: u32,
    pub name: String,
}

/// The process that owns the foreground window.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct ForegroundApp {
    pub pid: u32,
    pub name: String,
}

/// Lowercase executable stems that never count as a game: shell surfaces,
/// browsers, launchers, chat, media players, editors and office/document apps
/// people alt-tab to between rounds or leave open beside a windowed game.
#[cfg_attr(not(windows), allow(dead_code))]
const AUDIO_EXCLUDED_APPS: &[&str] = &[
    "starry",
    "electron",
    "explorer",
    "progman",
    "workerw",
    "shellhost",
    "shellexperiencehost",
    "startmenuexperiencehost",
    "searchhost",
    "searchapp",
    "textinputhost",
    "applicationframehost",
    "lockapp",
    "systemsettings",
    "msedge",
    "chrome",
    "firefox",
    "brave",
    "opera",
    "vivaldi",
    "iexplore",
    "spotify",
    "itunes",
    "music",
    "music.ui",
    "vlc",
    "mpv",
    "foobar2000",
    "wmplayer",
    "potplayermini",
    "potplayermini64",
    "telegram",
    "discord",
    "slack",
    "teams",
    "ms-teams",
    "whatsapp",
    "zoom",
    "skype",
    "steam",
    "steamwebhelper",
    "epicgameslauncher",
    "battle.net",
    "riotclient",
    "riotclientservices",
    "obs64",
    "obs32",
    "code",
    "devenv",
    "notepad",
    "notepad++",
    "notepad3",
    "wordpad",
    "write",
    "windowsterminal",
    "wt",
    "powershell",
    "pwsh",
    "cmd",
    "regedit",
    "photos",
    "mspaint",
    "snippingtool",
    "calculatorapp",
    "taskmgr",
    "control",
    "winword",
    "excel",
    "powerpnt",
    "outlook",
    "onenote",
    "msaccess",
    "mspub",
    "visio",
    "notion",
    "sublime_text",
    "idea64",
    "pycharm64",
    "webstorm64",
    "clion64",
    "rider64",
    "studio64",
    "androidstudio",
    "mintty",
    "wezterm",
    "alacritty",
    "thunderbird",
    "signal",
    "viber",
    "7zfm",
    "winrar",
    "everything",
];

/// True when the executable name is on the never-a-game list.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_excluded_app(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    AUDIO_EXCLUDED_APPS.contains(&stem)
}

/// Decide which process per-process loopback should follow.
///
/// Any foreground app that is not on the excluded list qualifies, so windowed
/// games are isolated the same way fullscreen ones are. Sticky by design: a
/// live target keeps capture until it exits or a different non-excluded app
/// takes the foreground. Alt-tabbing to a chat, browser, media or desktop
/// window never drops the game's audio.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn choose_target(
    current: Option<&GameTarget>,
    fg: Option<&ForegroundApp>,
    alive: impl Fn(u32) -> bool,
) -> Option<GameTarget> {
    let current = current.filter(|t| alive(t.pid));
    if let Some(fg) = fg {
        if !is_excluded_app(&fg.name) {
            if current.as_ref().map(|t| t.pid) == Some(fg.pid) {
                return current.cloned();
            }
            return Some(GameTarget {
                pid: fg.pid,
                name: fg.name.clone(),
            });
        }
    }
    current.cloned()
}

fn round_div(num: i128, den: i128) -> i64 {
    if den == 0 {
        return 0;
    }
    if num >= 0 {
        ((num + den / 2) / den) as i64
    } else {
        ((num - den / 2) / den) as i64
    }
}

#[inline]
fn f32_to_i16(s: f32) -> i16 {
    (s.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

/// Fixed-capacity PCM ring (48 kHz stereo i16, ~192 KB/s) addressed by absolute
/// frame index. Frame 0 is the QPC timestamp of the first captured packet;
/// frame N sits at anchor_qpc + N samples. Gaps between packets read back as
/// silence. Capacity is sized to the longest clip slot by the app via `resize`.
pub struct AudioRing {
    buf: Vec<i16>,
    cap_frames: u64,
    write_frame: u64,
    valid_start: u64,
    anchor_qpc: i64,
    freq: i64,
    has_anchor: bool,
    packets: u64,
}

impl AudioRing {
    pub fn with_seconds(freq: i64, seconds: u64) -> Self {
        let secs = seconds.clamp(MIN_RING_SECONDS, MAX_RING_SECONDS);
        let cap_frames = secs * SAMPLE_RATE as u64;
        Self {
            buf: vec![0i16; (cap_frames as usize) * CHANNELS],
            cap_frames,
            write_frame: 0,
            valid_start: 0,
            anchor_qpc: 0,
            freq: freq.max(1),
            has_anchor: false,
            packets: 0,
        }
    }

    /// Change the ring length while keeping the newest captured history and all
    /// absolute frame indices / the QPC anchor intact.
    pub fn resize(&mut self, seconds: u64) {
        let secs = seconds.clamp(MIN_RING_SECONDS, MAX_RING_SECONDS);
        let new_cap = secs * SAMPLE_RATE as u64;
        if new_cap == self.cap_frames {
            return;
        }
        let old_cap = self.cap_frames as usize;
        let new_cap_usize = new_cap as usize;
        let valid_lo = self
            .valid_start
            .max(self.write_frame.saturating_sub(self.cap_frames));
        let valid_hi = self.write_frame;
        let keep = (valid_hi - valid_lo).min(new_cap) as usize;
        let start = valid_hi - keep as u64;
        let mut next = vec![0i16; new_cap_usize * CHANNELS];
        if keep > 0 {
            let mut pos = (start % self.cap_frames) as usize;
            let mut dst = (start % new_cap) as usize;
            let mut remaining = keep;
            while remaining > 0 {
                let chunk = remaining.min(old_cap - pos);
                let mut off = 0usize;
                while off < chunk {
                    let step = (chunk - off).min(new_cap_usize - dst);
                    let src_from = (pos + off) * CHANNELS;
                    let dst_from = dst * CHANNELS;
                    next[dst_from..dst_from + step * CHANNELS]
                        .copy_from_slice(&self.buf[src_from..src_from + step * CHANNELS]);
                    dst = (dst + step) % new_cap_usize;
                    off += step;
                }
                remaining -= chunk;
                pos = (pos + chunk) % old_cap;
            }
        }
        self.buf = next;
        self.cap_frames = new_cap;
    }

    /// Drop history older than the newest written frame. The anchor and
    /// absolute frame indices stay intact, so spans before the cut read back as
    /// silence (not samples from a previous capture source) while an in-progress
    /// long recording stays aligned. Called whenever the capture source
    /// switches, so a clip made right after switching carries no old-source
    /// audio from the rolling history.
    pub fn flush_history(&mut self) {
        self.valid_start = self.valid_start.max(self.write_frame);
    }

    pub fn qpc_to_frame(&self, qpc: i64) -> Option<i64> {
        if !self.has_anchor {
            return None;
        }
        Some(round_div(
            (qpc - self.anchor_qpc) as i128 * SAMPLE_RATE as i128,
            self.freq as i128,
        ))
    }

    /// Inverse of `qpc_to_frame`: the wall-clock QPC of a frame index on this
    /// ring's timeline. Used to line the microphone ring up with system audio.
    pub fn frame_to_qpc(&self, frame: i64) -> Option<i64> {
        if !self.has_anchor {
            return None;
        }
        Some(
            self.anchor_qpc
                + round_div(
                    frame as i128 * self.freq as i128,
                    SAMPLE_RATE as i128,
                ),
        )
    }

    pub fn written_frame(&self) -> i64 {
        self.write_frame as i64
    }

    pub fn has_audio(&self) -> bool {
        self.has_anchor && self.packets > 1
    }

    /// Start the ring's timeline clock. WASAPI loopback delivers no packets while
    /// the endpoint is silent, so without this an idle desktop would never get
    /// an anchor and clips made during silence would carry no audio track at all.
    pub fn seed_anchor(&mut self, qpc: i64) {
        if !self.has_anchor {
            self.anchor_qpc = qpc;
            self.has_anchor = true;
        }
    }

    /// True once the ring has a timeline (loopback capture is live), whether or
    /// not any non-silent packets have arrived yet.
    pub fn has_timeline(&self) -> bool {
        self.has_anchor
    }

    pub fn packets(&self) -> u64 {
        self.packets
    }

    pub fn capacity_seconds(&self) -> f64 {
        self.cap_frames as f64 / SAMPLE_RATE as f64
    }

    fn zero_fill(&mut self, start: u64, mut count: usize) {
        let cap = self.cap_frames as usize;
        let mut pos = (start % self.cap_frames) as usize;
        while count > 0 {
            let chunk = count.min(cap - pos);
            for v in &mut self.buf[pos * CHANNELS..(pos + chunk) * CHANNELS] {
                *v = 0;
            }
            count -= chunk;
            pos = 0;
        }
    }

    /// Write one device packet (interleaved stereo @ 48 kHz) at its QPC position.
    /// Input is f32 from the device mix; it is stored as i16 in the ring.
    pub fn write_packet(&mut self, qpc: i64, samples: &[f32]) {
        let frames = samples.len() / CHANNELS;
        if frames == 0 {
            return;
        }
        let pcm: Vec<i16> = samples.iter().map(|&s| f32_to_i16(s)).collect();
        if !self.has_anchor {
            self.anchor_qpc = qpc;
            self.has_anchor = true;
        }
        let Some(pos) = self.qpc_to_frame(qpc) else {
            return;
        };
        let mut p = pos;
        let mut src = 0usize;
        if p < 0 {
            let skip = (-p) as u64;
            if skip >= frames as u64 {
                return;
            }
            src = skip as usize;
            p = 0;
        }
        let mut p = p as u64;
        let n = frames - src;
        if p + n as u64 <= self.write_frame {
            self.packets += 1;
            return;
        }
        if p > self.write_frame {
            let gap = p - self.write_frame;
            if gap > self.cap_frames {
                self.write_frame = p;
                self.valid_start = p;
            } else {
                self.zero_fill(self.write_frame, gap as usize);
                self.write_frame = p;
            }
        }
        if p < self.write_frame {
            let d = (self.write_frame - p) as usize;
            if d >= n {
                self.packets += 1;
                return;
            }
            src += d;
            p = self.write_frame;
        }
        let count = frames - src;
        let cap = self.cap_frames as usize;
        let mut pos = (p % self.cap_frames) as usize;
        let mut remaining = count;
        let mut s = src;
        while remaining > 0 {
            let chunk = remaining.min(cap - pos);
            self.buf[pos * CHANNELS..(pos + chunk) * CHANNELS]
                .copy_from_slice(&pcm[s * CHANNELS..(s + chunk) * CHANNELS]);
            remaining -= chunk;
            s += chunk;
            pos = 0;
        }
        self.write_frame = p + count as u64;
        self.packets += 1;
    }

    /// Read `count` stereo frames starting at signed absolute frame `start`.
    /// Anything outside captured history comes back as silence.
    pub fn read_frames(&self, start: i64, count: usize) -> Vec<i16> {
        let mut out = vec![0i16; count * CHANNELS];
        if !self.has_anchor || count == 0 {
            return out;
        }
        let valid_lo = self
            .valid_start
            .max(self.write_frame.saturating_sub(self.cap_frames)) as i64;
        let valid_hi = self.write_frame as i64;
        let lo = start.max(valid_lo);
        let hi = (start + count as i64).min(valid_hi);
        if lo >= hi {
            return out;
        }
        let n = (hi - lo) as usize;
        let cap = self.cap_frames as usize;
        let mut pos = (lo as u64 % self.cap_frames) as usize;
        let mut out_frame = (lo - start) as usize;
        let mut done = 0usize;
        while done < n {
            let chunk = (n - done).min(cap - pos);
            out[out_frame * CHANNELS..(out_frame + chunk) * CHANNELS]
                .copy_from_slice(&self.buf[pos * CHANNELS..(pos + chunk) * CHANNELS]);
            done += chunk;
            out_frame += chunk;
            pos = 0;
        }
        out
    }
}

pub fn write_samples_le(path: &Path, samples: &[i16]) -> std::io::Result<()> {
    let file = File::create(path)?;
    let mut w = BufWriter::with_capacity(1 << 16, file);
    for chunk in samples.chunks(16384) {
        let mut bytes = Vec::with_capacity(chunk.len() * 4);
        for s in chunk {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        w.write_all(&bytes)?;
    }
    w.flush()
}

/// Sums one captured audio buffer into another, clamping on overflow. System
/// loopback and microphone share one output timeline; each stays at full level
/// and the mix only saturates when both are loud at once.
fn mix_into(out: &mut [i16], add: &[i16]) {
    for (o, &a) in out.iter_mut().zip(add.iter()) {
        *o = (*o as i32 + a as i32).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
    }
}

/// Read-side view over the capture rings: desktop loopback plus, when the
/// microphone is enabled, the mic ring aligned frame-for-frame by wall clock
/// (QPC) and summed sample-for-sample. Both ring writers stay independent;
/// mixing happens only on read so one source never overwrites the other.
#[derive(Clone)]
pub struct AudioMix {
    pub system: Arc<Mutex<AudioRing>>,
    pub mic: Option<Arc<Mutex<AudioRing>>>,
}

impl AudioMix {
    pub fn qpc_to_frame(&self, qpc: i64) -> Option<i64> {
        self.system.lock().unwrap().qpc_to_frame(qpc)
    }

    pub fn written_frame(&self) -> i64 {
        self.system.lock().unwrap().written_frame()
    }

    pub fn has_timeline(&self) -> bool {
        self.system.lock().unwrap().has_timeline()
    }

    /// Read `count` stereo frames from `start` (system timeline frame index),
    /// summing in the microphone at the matching wall-clock position.
    pub fn read_frames(&self, start: i64, count: usize) -> Vec<i16> {
        let (mut out, qpc) = {
            let sys = self.system.lock().unwrap();
            (sys.read_frames(start, count), sys.frame_to_qpc(start))
        };
        if let (Some(mic), Some(qpc)) = (&self.mic, qpc) {
            let m = mic.lock().unwrap();
            if let Some(mic_start) = m.qpc_to_frame(qpc) {
                let extra = m.read_frames(mic_start, count);
                mix_into(&mut out, &extra);
            }
        }
        out
    }
}

/// Cut `frames` stereo frames for the video span starting at QPC `start_qpc`.
/// The written track is the mixed desktop + microphone signal.
pub fn write_clip_audio(
    mix: &AudioMix,
    start_qpc: i64,
    frames: usize,
    path: &Path,
) -> bool {
    let (samples, ok) = match mix.qpc_to_frame(start_qpc) {
        // A live timeline with gaps reads back as silence, so the clip keeps
        // a silent AAC track instead of losing audio because the PC was quiet.
        Some(start) => (mix.read_frames(start, frames), mix.has_timeline()),
        None => (Vec::new(), false),
    };
    if !ok || samples.is_empty() {
        return false;
    }
    write_samples_le(path, &samples).is_ok()
}

pub struct AudioService {
    pub ring: Arc<Mutex<AudioRing>>,
    pub mic_ring: Arc<Mutex<AudioRing>>,
    pub status: Arc<Mutex<AudioStatus>>,
    pub mic_status: Arc<Mutex<AudioStatus>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    mic_stop: Option<Arc<AtomicBool>>,
    mic_join: Option<JoinHandle<()>>,
    freq: i64,
    mic_enabled: bool,
    game_audio_only: bool,
}

/// Run one capture session on its own thread; any error lands in `status`.
fn spawn_capture(
    ring: Arc<Mutex<AudioRing>>,
    status: Arc<Mutex<AudioStatus>>,
    stop: Arc<AtomicBool>,
    freq: i64,
    game_audio_only: bool,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let res = unsafe { run_capture(ring, status.clone(), stop, freq, game_audio_only) };
        if let Err(e) = res {
            *status.lock().unwrap() = AudioStatus::Error(e);
        }
    })
}

impl AudioService {
    /// Desktop loopback only (selftest and callers that do not configure a mic).
    pub fn start() -> Self {
        Self::start_with_ring(RING_SECONDS, false, false)
    }

    /// Start loopback capture with a ring sized for `ring_secs` seconds of audio.
    /// When `record_mic` is true the default capture endpoint is recorded in
    /// parallel into a second ring and mixed in on read. When `game_audio_only`
    /// is true the system ring follows the focused game's process tree
    /// (Windows, windowed or fullscreen) and falls back to desktop audio when no
    /// game is in focus.
    pub fn start_with_ring(ring_secs: u64, record_mic: bool, game_audio_only: bool) -> Self {
        let freq = qpc_freq();
        let ring = Arc::new(Mutex::new(AudioRing::with_seconds(freq, ring_secs)));
        let mic_ring = Arc::new(Mutex::new(AudioRing::with_seconds(freq, ring_secs)));
        let status = Arc::new(Mutex::new(AudioStatus::Starting));
        let mic_status = Arc::new(Mutex::new(if record_mic {
            AudioStatus::Starting
        } else {
            AudioStatus::Disabled
        }));
        let mut svc = Self {
            ring,
            mic_ring,
            status,
            mic_status,
            stop: Arc::new(AtomicBool::new(false)),
            join: None,
            mic_stop: None,
            mic_join: None,
            freq,
            mic_enabled: false,
            game_audio_only,
        };
        svc.spawn_system();
        if record_mic {
            svc.start_mic();
        }
        svc
    }

    fn spawn_system(&mut self) {
        *self.status.lock().unwrap() = AudioStatus::Starting;
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = stop.clone();
        self.join = Some(spawn_capture(
            self.ring.clone(),
            self.status.clone(),
            stop,
            self.freq,
            self.game_audio_only,
        ));
    }

    fn stop_system(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }

    /// Switch between game-only audio and full desktop audio at runtime.
    /// The ring anchor is kept so an in-progress long recording stays aligned.
    pub fn set_game_audio_only(&mut self, on: bool) {
        if on == self.game_audio_only {
            return;
        }
        self.game_audio_only = on;
        #[cfg(windows)]
        {
            self.stop_system();
            self.spawn_system();
        }
    }

    pub fn status(&self) -> AudioStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn mic_status(&self) -> AudioStatus {
        self.mic_status.lock().unwrap().clone()
    }

    /// Snapshot of the rings for clip staging / long-recording dumping.
    pub fn mix(&self) -> AudioMix {
        AudioMix {
            system: self.ring.clone(),
            mic: if self.mic_enabled {
                Some(self.mic_ring.clone())
            } else {
                None
            },
        }
    }

    fn start_mic(&mut self) {
        if self.mic_enabled {
            return;
        }
        *self.mic_status.lock().unwrap() = AudioStatus::Starting;
        let stop = Arc::new(AtomicBool::new(false));
        let ring = self.mic_ring.clone();
        let status = self.mic_status.clone();
        let freq = self.freq;
        let stop_thread = stop.clone();
        let join = thread::spawn(move || {
            match unsafe { run_mic(ring, status.clone(), stop_thread, freq) } {
                Ok(()) => {}
                Err(e) => {
                    *status.lock().unwrap() = AudioStatus::Error(e);
                }
            }
        });
        self.mic_stop = Some(stop);
        self.mic_join = Some(join);
        self.mic_enabled = true;
    }

    fn stop_mic(&mut self) {
        if let Some(s) = self.mic_stop.take() {
            s.store(true, Ordering::SeqCst);
        }
        if let Some(j) = self.mic_join.take() {
            let _ = j.join();
        }
        self.mic_enabled = false;
        // Drop captured mic history so a later re-enable cannot mix stale frames.
        let secs = self
            .ring
            .lock()
            .map(|r| r.capacity_seconds().round() as u64)
            .unwrap_or(RING_SECONDS);
        if let Ok(mut m) = self.mic_ring.lock() {
            *m = AudioRing::with_seconds(self.freq, secs);
        }
        *self.mic_status.lock().unwrap() = AudioStatus::Disabled;
    }

    /// Turn microphone capture on or off at runtime (settings / wizard save).
    pub fn set_mic_enabled(&mut self, on: bool) {
        if on == self.mic_enabled {
            return;
        }
        if on {
            self.start_mic();
        } else {
            self.stop_mic();
        }
    }

    /// Resize both rings after the longest clip slot changed.
    pub fn resize_rings(&self, secs: u64) {
        if let Ok(mut r) = self.ring.lock() {
            r.resize(secs);
        }
        if let Ok(mut m) = self.mic_ring.lock() {
            m.resize(secs);
        }
    }

    pub fn stop(&mut self) {
        self.stop_system();
        self.stop_mic();
    }
}

impl Drop for AudioService {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------- Windows (WASAPI loopback)

#[cfg(windows)]
struct Resampler {
    step: f64,
    pos: f64,
    pending: Vec<f32>,
    passthrough: bool,
}

#[cfg(windows)]
impl Resampler {
    fn new(in_rate: u32) -> Self {
        Self {
            step: in_rate as f64 / SAMPLE_RATE as f64,
            pos: 0.0,
            pending: Vec::new(),
            passthrough: in_rate == SAMPLE_RATE,
        }
    }

    fn process(&mut self, input: &[f32]) -> Vec<f32> {
        if self.passthrough {
            return input.to_vec();
        }
        if input.is_empty() {
            return Vec::new();
        }
        self.pending.extend_from_slice(input);
        let mut out = Vec::new();
        let frames = self.pending.len() / CHANNELS;
        loop {
            let i = self.pos as usize;
            if i + 1 >= frames {
                break;
            }
            let frac = (self.pos - i as f64) as f32;
            let l0 = self.pending[i * 2];
            let r0 = self.pending[i * 2 + 1];
            let l1 = self.pending[i * 2 + 2];
            let r1 = self.pending[i * 2 + 3];
            out.push(l0 + (l1 - l0) * frac);
            out.push(r0 + (r1 - r0) * frac);
            self.pos += self.step;
        }
        let drop_frames = (self.pos.floor() as usize).min(frames.saturating_sub(1));
        if drop_frames > 0 {
            self.pending.drain(..drop_frames * CHANNELS);
            self.pos -= drop_frames as f64;
        }
        out
    }
}

#[cfg(windows)]
fn sample24(b: &[u8], frame: usize, ch: usize, channels: usize) -> f32 {
    let o = (frame * channels + ch) * 3;
    if o + 2 >= b.len() {
        return 0.0;
    }
    let v = (b[o] as i32) | ((b[o + 1] as i32) << 8) | ((b[o + 2] as i8 as i32) << 16);
    v as f32 / 8_388_608.0
}

/// Convert one raw WASAPI packet to interleaved stereo f32. Multichannel mixes keep
/// the first two channels; mono is duplicated.
#[cfg(windows)]
unsafe fn convert_packet(
    data: *const u8,
    frames: usize,
    channels: usize,
    bits: u16,
    is_float: bool,
    silent: bool,
) -> Vec<f32> {
    let mut out = vec![0.0f32; frames * CHANNELS];
    if silent || data.is_null() || frames == 0 || channels == 0 {
        return out;
    }
    match (is_float, bits) {
        (true, 32) => {
            let src = std::slice::from_raw_parts(data as *const f32, frames * channels);
            for i in 0..frames {
                let l = src[i * channels];
                let r = if channels > 1 { src[i * channels + 1] } else { l };
                out[i * 2] = l;
                out[i * 2 + 1] = r;
            }
        }
        (false, 16) => {
            let src = std::slice::from_raw_parts(data as *const i16, frames * channels);
            for i in 0..frames {
                let l = src[i * channels] as f32 / 32_768.0;
                let r = if channels > 1 {
                    src[i * channels + 1] as f32 / 32_768.0
                } else {
                    l
                };
                out[i * 2] = l;
                out[i * 2 + 1] = r;
            }
        }
        (false, 32) => {
            let src = std::slice::from_raw_parts(data as *const i32, frames * channels);
            for i in 0..frames {
                let l = src[i * channels] as f32 / 2_147_483_648.0;
                let r = if channels > 1 {
                    src[i * channels + 1] as f32 / 2_147_483_648.0
                } else {
                    l
                };
                out[i * 2] = l;
                out[i * 2 + 1] = r;
            }
        }
        (false, 24) => {
            let bytes = std::slice::from_raw_parts(data, frames * channels * 3);
            for i in 0..frames {
                let l = sample24(bytes, i, 0, channels);
                let r = if channels > 1 {
                    sample24(bytes, i, 1, channels)
                } else {
                    l
                };
                out[i * 2] = l;
                out[i * 2 + 1] = r;
            }
        }
        _ => {}
    }
    out
}

/// Default render-endpoint loopback (all desktop audio). `note` adds a short
/// status qualifier after "Desktop audio ready" — the game-audio supervisor
/// uses it to say no game is in focus or that a game could not be isolated.
/// `keep` is polled every 250 ms; returning false ends this capture cleanly so
/// the supervisor can switch to another target.
#[cfg(windows)]
unsafe fn run_loopback(
    ring: Arc<Mutex<AudioRing>>,
    status: Arc<Mutex<AudioStatus>>,
    stop: Arc<AtomicBool>,
    freq: i64,
    keep: &dyn Fn() -> bool,
    note: Option<&str>,
) -> Result<(), String> {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("audio device enumerator unavailable: {e}"))?;
    let device = enumerator
        .GetDefaultAudioEndpoint(eRender, eConsole)
        .map_err(|e| format!("no default playback device: {e}"))?;
    let client: IAudioClient = device
        .Activate(CLSCTX_ALL, None)
        .map_err(|e| format!("activate audio client: {e}"))?;

    let fmt_ptr = client
        .GetMixFormat()
        .map_err(|e| format!("get mix format: {e}"))?;
    if fmt_ptr.is_null() {
        return Err("audio mix format was null".into());
    }
    let wfx = std::ptr::read(fmt_ptr as *const windows::Win32::Media::Audio::WAVEFORMATEX);
    let bits = wfx.wBitsPerSample;
    let channels = wfx.nChannels as usize;
    let rate = wfx.nSamplesPerSec;
    let mut is_float = wfx.wFormatTag == WAVE_FORMAT_IEEE_FLOAT;
    if wfx.wFormatTag == WAVE_FORMAT_EXTENSIBLE {
        // WAVEFORMATEXTENSIBLE: SubFormat GUID sits at byte offset 24.
        let sub = std::ptr::read_unaligned((fmt_ptr as *const u8).add(24) as *const GUID);
        is_float = sub == IEEE_FLOAT_GUID;
    }

    let init = client.Initialize(
        AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_LOOPBACK,
        2_000_000,
        0,
        fmt_ptr,
        None,
    );
    CoTaskMemFree(Some(fmt_ptr as *const c_void));
    init.map_err(|e| format!("init loopback client: {e}"))?;

    let capture: IAudioCaptureClient = client
        .GetService()
        .map_err(|e| format!("audio capture service: {e}"))?;
    client
        .Start()
        .map_err(|e| format!("start loopback capture: {e}"))?;
    {
        let mut r = ring.lock().unwrap();
        r.seed_anchor(qpc_now());
        // New source (game -> desktop or runtime toggle): drop the old
        // source's buffered audio so the next clip cannot mix the two.
        r.flush_history();
    }

    {
        let mut st = status.lock().unwrap();
        let fmt = if is_float {
            "f32".to_string()
        } else {
            format!("{bits}-bit PCM")
        };
        let line = match note {
            Some(n) => format!("Desktop audio ready · {n} · {rate} Hz · {channels} ch · {fmt}"),
            None => format!("Desktop audio ready · {rate} Hz · {channels} ch · {fmt}"),
        };
        *st = AudioStatus::Running(line);
    }

    let mut resampler = Resampler::new(rate);
    let mut scratch: Vec<f32>;
    let mut last_keep = std::time::Instant::now();
    let _ = freq;

    while !stop.load(Ordering::Relaxed) {
        if last_keep.elapsed() >= Duration::from_millis(250) {
            last_keep = std::time::Instant::now();
            if !keep() {
                break;
            }
        }
        let mut drained = 0u32;
        loop {
            let packet_frames = match capture.GetNextPacketSize() {
                Ok(n) => n,
                Err(_) => break,
            };
            if packet_frames == 0 {
                break;
            }
            let mut data: *mut u8 = null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut devpos = 0u64;
            let mut qpcpos = 0u64;
            if capture
                .GetBuffer(&mut data, &mut frames, &mut flags, Some(&mut devpos), Some(&mut qpcpos))
                .is_err()
            {
                break;
            }
            if frames > 0 {
                let silent = (flags & 2) != 0; // AUDCLNT_BUFFERFLAGS_SILENT
                scratch = convert_packet(
                    data as *const u8,
                    frames as usize,
                    channels,
                    bits,
                    is_float,
                    silent,
                );
                let resampled = resampler.process(&scratch);
                let qpc = if qpcpos == 0 { qpc_now() } else { qpcpos as i64 };
                ring.lock().unwrap().write_packet(qpc, &resampled);
                drained += 1;
            }
            let _ = capture.ReleaseBuffer(frames);
            if drained >= 64 {
                break;
            }
        }
        // Idle polling sleeps a little longer so a silent desktop costs no CPU;
        // draining wakes fast enough not to overflow the loopback packet queue.
        thread::sleep(Duration::from_millis(if drained > 0 { 2 } else { 8 }));
    }

    let _ = client.Stop();
    Ok(())
}

// ---------------------------------------------------------------- Windows (per-process game audio)

/// Completed activation result handed from WASAPI's callback thread to ours.
#[cfg(windows)]
struct SendIface(windows::core::IUnknown);
// The interface comes from an MTA activation; the supervisor thread is MTA too.
#[cfg(windows)]
unsafe impl Send for SendIface {}

/// Callback object for `ActivateAudioInterfaceAsync`.
#[cfg(windows)]
#[windows::core::implement(IActivateAudioInterfaceCompletionHandler)]
struct ActivationHandler {
    tx: mpsc::Sender<Result<SendIface, String>>,
}

#[cfg(windows)]
impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        activateoperation: windows::core::Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let mut hr = windows::core::HRESULT(0);
        let mut iface: Option<windows::core::IUnknown> = None;
        let res = match activateoperation
            .ok()
            .and_then(|op| unsafe { op.GetActivateResult(&mut hr, &mut iface) })
        {
            Ok(()) if hr.is_ok() => match iface {
                Some(i) => Ok(SendIface(i)),
                None => Err("process audio activation returned no interface".to_string()),
            },
            Ok(()) => Err(format!("process audio activation failed: {hr:?}")),
            Err(e) => Err(format!("process audio activation result: {e}")),
        };
        let _ = self.tx.send(res);
        Ok(())
    }
}

/// Open the Windows process-loopback virtual device for `pid` (including all
/// child processes, so launcher-spawned games are captured whole). Must be
/// called from an MTA thread; the returned client is used on that same thread.
#[cfg(windows)]
fn activate_process_client(pid: u32) -> Result<IAudioClient, String> {
    unsafe {
        let (tx, rx) = mpsc::channel::<Result<SendIface, String>>();
        let handler: IActivateAudioInterfaceCompletionHandler = ActivationHandler { tx }.into();
        // AUDIOCLIENT_ACTIVATION_PARAMS { ActivationType = PROCESS_LOOPBACK (1),
        // ProcessLoopbackParams { TargetProcessId, ProcessLoopbackMode =
        // INCLUDE_TARGET_PROCESS_TREE (0) } } — three consecutive DWORDs.
        let mut params: [u32; 3] = [1, pid, 0];
        // PROPVARIANT's Drop runs PropVariantClear, which CoTaskMemFree's a
        // VT_BLOB pBlobData pointer. Our blob lives on the stack, so the
        // PROPVARIANT itself must never be dropped.
        let pv = ManuallyDrop::new(PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_BLOB,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: PROPVARIANT_0_0_0 {
                        blob: BLOB {
                            cbSize: std::mem::size_of_val(&params) as u32,
                            pBlobData: params.as_mut_ptr() as *mut u8,
                        },
                    },
                }),
            },
        });
        let op = ActivateAudioInterfaceAsync(
            w!("VAD\\Process_Loopback"),
            &IAudioClient::IID,
            Some(&*pv),
            &handler,
        );
        let op = op.map_err(|e| format!("process audio activation: {e}"))?;
        let result = rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| "process audio activation timed out".to_string())?;
        drop(op);
        let iface = result?;
        let client = iface
            .0
            .cast::<IAudioClient>()
            .map_err(|e| format!("process audio client: {e}"))?;
        Ok(client)
    }
}

/// Is `pid` still running? `OpenProcess` with query rights works across
/// integrity levels for normal user processes; a process we cannot open is
/// treated as gone so the supervisor falls back instead of capturing forever.
#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code).is_ok();
        let _ = CloseHandle(h);
        // STILL_ACTIVE is the one exit code GetExitCodeProcess reports for a
        // live process; anything else means it has exited.
        ok && code == 259
    }
}

/// Executable stem for `pid` (e.g. "EldenRing"), or None if it cannot be read.
#[cfg(windows)]
fn process_name(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 260];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            h,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(h);
        if !ok || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        let file = full.rsplit(['\\', '/']).next().unwrap_or(&full);
        let lower = file.to_ascii_lowercase();
        let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
        Some(stem.to_string())
    }
}

/// Foreground window's owning process. Window size is deliberately not part of
/// the decision: windowed games isolate exactly like fullscreen ones, while the
/// excluded-app list filters out the desktop, browsers, chat and media players.
#[cfg(windows)]
fn foreground_app() -> Option<ForegroundApp> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let name = process_name(pid)?;
        Some(ForegroundApp { pid, name })
    }
}

/// Stream 48 kHz stereo s16 from a process-loopback client into the ring.
/// Process loopback often stamps packets with QPC 0, so timestamps are
/// synthesized from the wall clock and re-anchored whenever the stream stalls.
#[cfg(windows)]
unsafe fn run_game_loopback(
    client: IAudioClient,
    name: &str,
    ring: Arc<Mutex<AudioRing>>,
    status: Arc<Mutex<AudioStatus>>,
    stop: &AtomicBool,
    keep: &dyn Fn() -> bool,
    freq: i64,
) -> Result<(), String> {
    let wfx = windows::Win32::Media::Audio::WAVEFORMATEX {
        wFormatTag: 1, // WAVE_FORMAT_PCM
        nChannels: CHANNELS as u16,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * (CHANNELS as u32) * 2,
        nBlockAlign: (CHANNELS as u16) * 2,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    // The process-loopback device rejects a zero buffer duration (0x88890002);
    // 200 ms matches the official ApplicationLoopback sample.
    client
        .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &wfx, None)
        .map_err(|e| format!("init process loopback: {e}"))?;
    let capture: IAudioCaptureClient = client
        .GetService()
        .map_err(|e| format!("process capture service: {e}"))?;
    client
        .Start()
        .map_err(|e| format!("start process loopback: {e}"))?;
    {
        // Switching from desktop (or another game) to this process: drop the
        // old source's history so the first clip after the switch is game-only.
        ring.lock().unwrap().flush_history();
    }

    {
        let mut st = status.lock().unwrap();
        *st = AudioStatus::Running(format!("Game audio ready · {name} · 48 kHz stereo"));
    }

    let mut synth_qpc: i64 = 0;
    let mut last_keep = std::time::Instant::now();
    let mut scratch: Vec<f32>;

    while !stop.load(Ordering::Relaxed) {
        if last_keep.elapsed() >= Duration::from_millis(250) {
            last_keep = std::time::Instant::now();
            if !keep() {
                break;
            }
        }
        let mut drained = 0u32;
        loop {
            let packet_frames = match capture.GetNextPacketSize() {
                Ok(n) => n,
                Err(_) => break,
            };
            if packet_frames == 0 {
                break;
            }
            let mut data: *mut u8 = null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut devpos = 0u64;
            let mut qpcpos = 0u64;
            if capture
                .GetBuffer(&mut data, &mut frames, &mut flags, Some(&mut devpos), Some(&mut qpcpos))
                .is_err()
            {
                break;
            }
            if frames > 0 {
                let silent = (flags & 2) != 0; // AUDCLNT_BUFFERFLAGS_SILENT
                scratch = convert_packet(data as *const u8, frames as usize, CHANNELS, 16, false, silent);
                let now = qpc_now();
                let dur = round_div(frames as i128 * freq as i128, SAMPLE_RATE as i128);
                let device_qpc = qpcpos as i64;
                let qpc = if device_qpc > 0 && (now - device_qpc).abs() <= freq.saturating_mul(5) {
                    synth_qpc = device_qpc + dur;
                    device_qpc
                } else {
                    if synth_qpc == 0
                        || (now - synth_qpc) > freq / 10
                        || (synth_qpc - now) > freq / 10
                    {
                        synth_qpc = now - dur;
                    }
                    let q = synth_qpc;
                    synth_qpc += dur;
                    q
                };
                ring.lock().unwrap().write_packet(qpc, &scratch);
                drained += 1;
            }
            let _ = capture.ReleaseBuffer(frames);
            if drained >= 64 {
                break;
            }
        }
        thread::sleep(Duration::from_millis(if drained > 0 { 2 } else { 8 }));
    }

    let _ = client.Stop();
    Ok(())
}

/// System-audio entry point. Desktop mode runs one loopback for the session.
/// Game mode supervises the target: sticky to the focused game (windowed or
/// fullscreen) while it lives, desktop fallback with a status note when no
/// game is in focus or the game's process audio could not be isolated.
#[cfg(windows)]
unsafe fn run_capture(
    ring: Arc<Mutex<AudioRing>>,
    status: Arc<Mutex<AudioStatus>>,
    stop: Arc<AtomicBool>,
    freq: i64,
    game_audio_only: bool,
) -> Result<(), String> {
    if !game_audio_only {
        return run_loopback(ring, status, stop, freq, &|| true, None);
    }
    // ActivateAudioInterfaceAsync refuses to run on a thread with no COM
    // apartment; the supervisor thread is fresh, so join the MTA here.
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    let mut target: Option<GameTarget> = None;
    let mut failed: Option<u32> = None;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let fg = foreground_app();
        let next = choose_target(target.as_ref(), fg.as_ref(), process_alive);
        let next_pid = next.as_ref().map(|t| t.pid);
        if failed.is_some() && failed != next_pid {
            failed = None;
        }
        target = next;
        match &target {
            Some(t) if failed != Some(t.pid) => {
                let pid = t.pid;
                match activate_process_client(pid) {
                    Ok(client) => {
                        // Re-evaluate the target while streaming: another
                        // non-excluded app taking the foreground ends this
                        // capture so the supervisor switches to it, while
                        // alt-tabbing to an excluded app keeps the game sticky.
                        let t_keep = t.clone();
                        let keep = move || {
                            choose_target(Some(&t_keep), foreground_app().as_ref(), process_alive)
                                .map(|n| n.pid)
                                == Some(pid)
                        };
                        let res = run_game_loopback(
                            client,
                            &t.name,
                            ring.clone(),
                            status.clone(),
                            &stop,
                            &keep,
                            freq,
                        );
                        if res.is_err() {
                            failed = Some(pid);
                        }
                    }
                    Err(_) => {
                        failed = Some(pid);
                    }
                }
            }
            Some(t) => {
                // This process could not be isolated: play the desktop mix and
                // say so until the target changes or exits. run_loopback
                // flushes old captured history on entry.
                let pid = t.pid;
                let t_keep = t.clone();
                let keep = move || {
                    choose_target(Some(&t_keep), foreground_app().as_ref(), process_alive)
                        .map(|n| n.pid)
                        == Some(pid)
                };
                let note = format!("{} couldn't be isolated · all desktop audio", t.name);
                run_loopback(ring.clone(), status.clone(), stop.clone(), freq, &keep, Some(&note))?;
            }
            None => {
                // Keep the desktop mix while nothing is in focus; hand off as
                // soon as a game or other non-excluded app takes the foreground.
                let keep = || {
                    choose_target(None, foreground_app().as_ref(), process_alive).is_none()
                };
                run_loopback(
                    ring.clone(),
                    status.clone(),
                    stop.clone(),
                    freq,
                    &keep,
                    Some("no game in focus"),
                )?;
            }
        }
    }
}

/// Default capture endpoint (microphone) through WASAPI shared mode. Same
/// packet→convert→resample pipeline as loopback, written to the mic ring with
/// the device's own QPC stamps so the mix can align it to desktop audio.
#[cfg(windows)]
unsafe fn run_mic(
    ring: Arc<Mutex<AudioRing>>,
    status: Arc<Mutex<AudioStatus>>,
    stop: Arc<AtomicBool>,
    _freq: i64,
) -> Result<(), String> {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("audio device enumerator unavailable: {e}"))?;
    let device = enumerator
        .GetDefaultAudioEndpoint(eCapture, eConsole)
        .map_err(|e| format!("no default microphone: {e}"))?;
    let client: IAudioClient = device
        .Activate(CLSCTX_ALL, None)
        .map_err(|e| format!("activate microphone client: {e}"))?;

    let fmt_ptr = client
        .GetMixFormat()
        .map_err(|e| format!("get microphone mix format: {e}"))?;
    if fmt_ptr.is_null() {
        return Err("microphone mix format was null".into());
    }
    let wfx = std::ptr::read(fmt_ptr as *const windows::Win32::Media::Audio::WAVEFORMATEX);
    let bits = wfx.wBitsPerSample;
    let channels = wfx.nChannels as usize;
    let rate = wfx.nSamplesPerSec;
    let mut is_float = wfx.wFormatTag == WAVE_FORMAT_IEEE_FLOAT;
    if wfx.wFormatTag == WAVE_FORMAT_EXTENSIBLE {
        let sub = std::ptr::read_unaligned((fmt_ptr as *const u8).add(24) as *const GUID);
        is_float = sub == IEEE_FLOAT_GUID;
    }

    let init = client.Initialize(
        AUDCLNT_SHAREMODE_SHARED,
        0,
        2_000_000,
        0,
        fmt_ptr,
        None,
    );
    CoTaskMemFree(Some(fmt_ptr as *const c_void));
    init.map_err(|e| format!("init microphone client: {e}"))?;

    let capture: IAudioCaptureClient = client
        .GetService()
        .map_err(|e| format!("microphone capture service: {e}"))?;
    client
        .Start()
        .map_err(|e| format!("start microphone capture: {e}"))?;
    ring.lock().unwrap().seed_anchor(qpc_now());

    {
        let mut st = status.lock().unwrap();
        *st = AudioStatus::Running(format!(
            "{} Hz · {} ch · {} (microphone)",
            rate,
            channels,
            if is_float {
                "f32".to_string()
            } else {
                format!("{bits}-bit PCM")
            }
        ));
    }

    let mut resampler = Resampler::new(rate);
    while !stop.load(Ordering::Relaxed) {
        let mut drained = 0u32;
        loop {
            let packet_frames = match capture.GetNextPacketSize() {
                Ok(n) => n,
                Err(_) => break,
            };
            if packet_frames == 0 {
                break;
            }
            let mut data: *mut u8 = null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut devpos = 0u64;
            let mut qpcpos = 0u64;
            if capture
                .GetBuffer(&mut data, &mut frames, &mut flags, Some(&mut devpos), Some(&mut qpcpos))
                .is_err()
            {
                break;
            }
            if frames > 0 {
                let silent = (flags & 2) != 0; // AUDCLNT_BUFFERFLAGS_SILENT
                let scratch = convert_packet(
                    data as *const u8,
                    frames as usize,
                    channels,
                    bits,
                    is_float,
                    silent,
                );
                let resampled = resampler.process(&scratch);
                let qpc = if qpcpos == 0 { qpc_now() } else { qpcpos as i64 };
                ring.lock().unwrap().write_packet(qpc, &resampled);
                drained += 1;
            }
            let _ = capture.ReleaseBuffer(frames);
            if drained >= 64 {
                break;
            }
        }
        thread::sleep(Duration::from_millis(if drained > 0 { 2 } else { 8 }));
    }

    let _ = client.Stop();
    Ok(())
}

// ---------------------------------------------------------------- Linux (PipeWire native monitor, parec fallback)

/// Linux entry: capture the default sink's monitor natively over PipeWire
/// (`stream.capture.sink` on the default sink), and fall back to `parec` when
/// PipeWire capture is not available (plain PulseAudio, no PipeWire socket).
#[cfg(target_os = "linux")]
unsafe fn run_loopback(
    ring: Arc<Mutex<AudioRing>>,
    status: Arc<Mutex<AudioStatus>>,
    stop: Arc<AtomicBool>,
    freq: i64,
) -> Result<(), String> {
    match run_loopback_pipewire(ring.clone(), status.clone(), stop.clone(), freq) {
        Ok(()) => Ok(()),
        Err(native_err) => {
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            run_loopback_parec(ring, status, stop, freq)
                .map_err(|parec_err| format!("{native_err}; parec fallback: {parec_err}"))
        }
    }
}

/// Linux has no per-process loopback; the game-audio preference is a Windows
/// feature and the default sink monitor is captured either way.
#[cfg(target_os = "linux")]
unsafe fn run_capture(
    ring: Arc<Mutex<AudioRing>>,
    status: Arc<Mutex<AudioStatus>>,
    stop: Arc<AtomicBool>,
    freq: i64,
    _game_audio_only: bool,
) -> Result<(), String> {
    run_loopback(ring, status, stop, freq)
}

/// Native PipeWire monitor capture through `lamco-pipewire`'s audio engine:
/// the stream is created with `stream.capture.sink=true` and no target node,
/// so PipeWire links it to the default output sink's monitor — no `parec`
/// binary, no PulseAudio compatibility layer. Samples arrive as 48 kHz stereo
/// s16 and are stamped on the same frame-counter timeline the other backends
/// use, so dropped/quiet periods stay gap-free in the ring.
#[cfg(target_os = "linux")]
fn run_loopback_pipewire(
    ring: Arc<Mutex<AudioRing>>,
    status: Arc<Mutex<AudioStatus>>,
    stop: Arc<AtomicBool>,
    freq: i64,
) -> Result<(), String> {
    use lamco_pipewire::{spawn_audio_capture, AudioFormat, AudioSamples, CaptureConfig};

    let config = CaptureConfig {
        sample_rate: SAMPLE_RATE,
        channels: CHANNELS as u32,
        format: AudioFormat::I16,
        buffer_frames: 1024,
    };
    let mut handle = spawn_audio_capture(config, None, 64)
        .map_err(|e| format!("start PipeWire monitor capture: {e:#}"))?;
    let anchor = qpc_now();
    ring.lock().unwrap().seed_anchor(anchor);
    {
        let mut st = status.lock().unwrap();
        *st = AudioStatus::Running(format!(
            "{} Hz · {} ch · s16le (PipeWire monitor)",
            SAMPLE_RATE, CHANNELS
        ));
    }

    let mut frames_written: u64 = 0;
    let result: Result<(), String> = loop {
        if stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        // The audio engine pushes samples into a tokio mpsc receiver, which
        // has no blocking timeout; poll it and sleep briefly when idle so the
        // stop flag is honoured within a few milliseconds.
        let chunk = match handle.receiver.try_recv() {
            Ok(c) => c,
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                thread::sleep(Duration::from_millis(4));
                continue;
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                break Err("PipeWire audio stream ended (no default output sink to monitor)".into());
            }
        };
        let samples: Vec<f32> = match chunk {
            AudioSamples::I16(v) => v.iter().map(|&s| s as f32 / 32_768.0).collect(),
            AudioSamples::F32(v) => v,
        };
        let frames = samples.len() / CHANNELS;
        if frames == 0 {
            continue;
        }
        let qpc = anchor + ((frames_written as i128 * freq as i128) / SAMPLE_RATE as i128) as i64;
        ring.lock().unwrap().write_packet(qpc, &samples[..frames * CHANNELS]);
        frames_written += frames as u64;
    };
    handle.stop();
    result
}

/// Record the default sink's monitor with `parec` (ships with pulseaudio-utils
/// and PipeWire's pulse compatibility layer). The monitor stream is continuous
/// even while the desktop is silent, so every chunk maps to a wall-clock span
/// of the ring; `qpc` stamps are derived from a running frame counter anchored
/// once at start, which keeps the timeline gap-free.
#[cfg(target_os = "linux")]
fn run_loopback_parec(
    ring: Arc<Mutex<AudioRing>>,
    status: Arc<Mutex<AudioStatus>>,
    stop: Arc<AtomicBool>,
    _freq: i64,
) -> Result<(), String> {
    run_parec(Some("@DEFAULT_MONITOR@"), "PulseAudio monitor", ring, status, stop)
}

/// Default capture source (microphone) over `parec`; on PipeWire systems this
/// goes through pipewire-pulse. Native `lamco-pipewire` capture only follows
/// output sinks, so the mic path is the PulseAudio compatibility layer.
#[cfg(target_os = "linux")]
unsafe fn run_mic(
    ring: Arc<Mutex<AudioRing>>,
    status: Arc<Mutex<AudioStatus>>,
    stop: Arc<AtomicBool>,
    _freq: i64,
) -> Result<(), String> {
    let res = run_parec(None, "microphone", ring, status.clone(), stop);
    if let Err(e) = &res {
        *status.lock().unwrap() = AudioStatus::Error(e.clone());
    }
    res
}

/// Shared `parec` capture loop: `device = Some("@DEFAULT_MONITOR@")` records
/// desktop audio; `None` records the default source (microphone).
#[cfg(target_os = "linux")]
fn run_parec(
    device: Option<&str>,
    label: &str,
    ring: Arc<Mutex<AudioRing>>,
    status: Arc<Mutex<AudioStatus>>,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let mut args: Vec<String> = Vec::new();
    if let Some(d) = device {
        args.push(format!("--device={d}"));
    }
    for a in [
        "--format=s16le",
        "--rate=48000",
        "--channels=2",
        "--raw",
        "--latency-msec=40",
    ] {
        args.push(a.to_string());
    }

    let mut child = Command::new("parec")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            format!(
                "could not start parec (install pulseaudio-utils or pipewire-pulse): {e}"
            )
        })?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("parec stdout unavailable".into());
    };

    let freq = qpc_freq();
    let anchor = qpc_now();
    ring.lock().unwrap().seed_anchor(anchor);
    {
        let mut st = status.lock().unwrap();
        *st = AudioStatus::Running(format!(
            "{} Hz · {} ch · s16le ({label})",
            SAMPLE_RATE, CHANNELS
        ));
    }

    let mut pending: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut raw = [0u8; 16 * 1024];
    let mut frames_written: u64 = 0;
    let result: Result<(), String> = loop {
        if stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        let n = match stdout.read(&mut raw) {
            Ok(0) => {
                break Err(format!(
                    "parec ended — no PulseAudio/PipeWire {label} source available"
                ));
            }
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => break Err(format!("read from parec: {e}")),
        };
        pending.extend_from_slice(&raw[..n]);
        let frames = pending.len() / (CHANNELS * 2);
        if frames == 0 {
            continue;
        }
        let used = frames * CHANNELS * 2;
        let mut samples = Vec::with_capacity(frames * CHANNELS);
        for chunk in pending[..used].chunks_exact(4) {
            let l = i16::from_le_bytes([chunk[0], chunk[1]]);
            let r = i16::from_le_bytes([chunk[2], chunk[3]]);
            samples.push(l as f32 / 32_768.0);
            samples.push(r as f32 / 32_768.0);
        }
        let qpc = anchor + ((frames_written as i128 * freq as i128) / SAMPLE_RATE as i128) as i64;
        ring.lock().unwrap().write_packet(qpc, &samples);
        frames_written += frames as u64;
        pending.drain(..used);
    };

    let _ = child.kill();
    let _ = child.wait();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const FREQ: i64 = 10_000_000;

    fn dc(frames: usize, value: f32) -> Vec<f32> {
        vec![value; frames * CHANNELS]
    }

    fn shared_ring(anchor_qpc: i64) -> Arc<Mutex<AudioRing>> {
        let mut ring = AudioRing::with_seconds(FREQ, MIN_RING_SECONDS);
        ring.seed_anchor(anchor_qpc);
        Arc::new(Mutex::new(ring))
    }

    #[test]
    fn frame_to_qpc_inverts_qpc_to_frame() {
        let mut ring = AudioRing::with_seconds(FREQ, MIN_RING_SECONDS);
        assert!(ring.frame_to_qpc(0).is_none());
        assert!(ring.qpc_to_frame(123).is_none());

        ring.seed_anchor(123_456_789);
        for frame in (0i64..48_000).step_by(97) {
            let qpc = ring.frame_to_qpc(frame).expect("anchored");
            let back = ring.qpc_to_frame(qpc).expect("anchored");
            assert_eq!(back, frame, "frame {frame} round-tripped to {back}");
        }
        // 10 s at 48 kHz is exactly 10^8 QPC ticks on a 10 MHz counter.
        assert_eq!(ring.frame_to_qpc(480_000), Some(123_456_789 + 100_000_000));
    }

    #[test]
    fn audio_mix_aligns_mic_by_qpc() {
        let sys_anchor = 1_000_000i64;
        let sync = shared_ring(sys_anchor);
        sync.lock()
            .unwrap()
            .write_packet(sys_anchor, &dc(480, 0.25));
        // The mic starts 480 frames (10 ms) after desktop audio.
        let mic_anchor = sys_anchor + 100_000;
        let mic = shared_ring(mic_anchor);
        mic.lock().unwrap().write_packet(mic_anchor, &dc(480, 0.5));

        let mix = AudioMix {
            system: sync,
            mic: Some(mic),
        };
        let out = mix.read_frames(0, 960);
        let sys_val = f32_to_i16(0.25);
        let mic_val = f32_to_i16(0.5);
        assert!(out[..480 * CHANNELS].iter().all(|&s| s == sys_val));
        assert!(out[480 * CHANNELS..].iter().all(|&s| s == mic_val));
    }

    #[test]
    fn audio_mix_sums_overlapping_sources_and_clamps() {
        let anchor = 4_000_000i64;
        let sync = shared_ring(anchor);
        sync.lock().unwrap().write_packet(anchor, &dc(240, 0.75));
        let mic = shared_ring(anchor);
        mic.lock().unwrap().write_packet(anchor, &dc(240, 0.75));

        let mix = AudioMix {
            system: sync.clone(),
            mic: Some(mic),
        };
        let out = mix.read_frames(0, 240);
        assert!(out.iter().all(|&s| s == i16::MAX));

        // Without the microphone the mix is exactly the desktop ring.
        let solo = AudioMix {
            system: sync,
            mic: None,
        };
        let desktop = solo.read_frames(0, 240);
        assert!(desktop.iter().all(|&s| s == f32_to_i16(0.75)));
    }

    fn fg(pid: u32, name: &str) -> ForegroundApp {
        ForegroundApp {
            pid,
            name: name.to_string(),
        }
    }

    fn target(pid: u32, name: &str) -> GameTarget {
        GameTarget {
            pid,
            name: name.to_string(),
        }
    }

    #[test]
    fn excluded_apps_match_case_and_exe_suffix() {
        assert!(is_excluded_app("discord"));
        assert!(is_excluded_app("Discord.exe"));
        assert!(is_excluded_app("chrome.EXE"));
        assert!(is_excluded_app("msedge"));
        assert!(is_excluded_app("Starry"));
        assert!(!is_excluded_app("eldenring"));
        assert!(!is_excluded_app("cs2.exe"));
        assert!(!is_excluded_app(""));
    }

    #[test]
    fn choose_target_picks_foreground_app_except_excluded() {
        let alive = |_pid: u32| true;
        // Windowed game: selected (no fullscreen requirement).
        assert_eq!(
            choose_target(None, Some(&fg(42, "minecraft")), alive),
            Some(target(42, "minecraft"))
        );
        // Excluded apps are never targets, windowed or fullscreen.
        assert_eq!(choose_target(None, Some(&fg(10, "code")), alive), None);
        assert_eq!(choose_target(None, Some(&fg(10, "discord")), alive), None);
        assert_eq!(choose_target(None, Some(&fg(10, "chrome")), alive), None);
        assert_eq!(choose_target(None, Some(&fg(10, "explorer")), alive), None);
        assert_eq!(choose_target(None, Some(&fg(10, "winword")), alive), None);
        assert_eq!(choose_target(None, Some(&fg(10, "electron")), alive), None);
        // Fullscreen game: selected.
        assert_eq!(
            choose_target(None, Some(&fg(42, "eldenring")), alive),
            Some(target(42, "eldenring"))
        );
        // No foreground window at all.
        assert_eq!(choose_target(None, None, alive), None);
    }

    #[test]
    fn choose_target_is_sticky_while_target_alive() {
        let alive = |pid: u32| pid == 42;
        let current = target(42, "eldenring");
        // Alt-tab to a browser, chat, media player or desktop keeps the game.
        assert_eq!(
            choose_target(Some(&current), Some(&fg(7, "chrome")), alive),
            Some(current.clone())
        );
        assert_eq!(
            choose_target(Some(&current), Some(&fg(8, "discord")), alive),
            Some(current.clone())
        );
        assert_eq!(
            choose_target(Some(&current), Some(&fg(7, "spotify")), alive),
            Some(current.clone())
        );
        assert_eq!(choose_target(Some(&current), None, alive), Some(current.clone()));
        // Same game in focus stays selected.
        assert_eq!(
            choose_target(Some(&current), Some(&fg(42, "eldenring")), alive),
            Some(current.clone())
        );
        // Another non-excluded app takes over, windowed or fullscreen.
        assert_eq!(
            choose_target(Some(&current), Some(&fg(55, "cs2")), alive),
            Some(target(55, "cs2"))
        );
        // Excluded apps never take over.
        assert_eq!(
            choose_target(Some(&current), Some(&fg(7, "steam")), alive),
            Some(current)
        );
    }

    #[test]
    fn choose_target_drops_dead_target_and_picks_replacement() {
        let dead = |_pid: u32| false;
        let current = target(42, "eldenring");
        assert_eq!(choose_target(Some(&current), None, dead), None);
        assert_eq!(
            choose_target(Some(&current), Some(&fg(9, "notepad")), dead),
            None
        );
        assert_eq!(
            choose_target(Some(&current), Some(&fg(55, "cs2")), dead),
            Some(target(55, "cs2"))
        );
        // A windowed replacement is picked when the old target dies.
        assert_eq!(
            choose_target(Some(&current), Some(&fg(77, "minecraft")), dead),
            Some(target(77, "minecraft"))
        );
    }

    #[test]
    fn flush_history_drops_old_audio_but_keeps_timeline() {
        let anchor = 2_000_000i64;
        let mut ring = AudioRing::with_seconds(FREQ, MIN_RING_SECONDS);
        ring.seed_anchor(anchor);
        ring.write_packet(anchor, &dc(480, 0.25)); // frames 0..480
        ring.flush_history();
        // Old 480 frames read back as silence, but the anchor is unchanged.
        let old = ring.read_frames(0, 480);
        assert!(old.iter().all(|&s| s == 0));
        assert_eq!(ring.written_frame(), 480);
        assert_eq!(ring.qpc_to_frame(anchor), Some(0));
        // New audio written after the cut still lands on the same timeline.
        let next_qpc = anchor + 100_000; // 480 frames later
        ring.write_packet(next_qpc, &dc(480, -0.5));
        let out = ring.read_frames(0, 960);
        assert!(out[..480 * CHANNELS].iter().all(|&s| s == 0));
        let val = f32_to_i16(-0.5);
        assert!(out[480 * CHANNELS..].iter().all(|&s| s == val));
        // Flushing before any anchor/write is harmless.
        let mut fresh = AudioRing::with_seconds(FREQ, MIN_RING_SECONDS);
        fresh.flush_history();
        assert_eq!(fresh.written_frame(), 0);
    }
}
