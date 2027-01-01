use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::platform::{qpc_freq, qpc_now};

#[cfg(windows)]
use std::ffi::c_void;
#[cfg(windows)]
use std::ptr::null_mut;
#[cfg(windows)]
use windows::core::GUID;
#[cfg(windows)]
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
};
#[cfg(windows)]
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};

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
}

impl AudioService {
    /// Desktop loopback only (selftest and callers that do not configure a mic).
    pub fn start() -> Self {
        Self::start_with_ring(RING_SECONDS, false)
    }

    /// Start loopback capture with a ring sized for `ring_secs` seconds of audio.
    /// When `record_mic` is true the default capture endpoint is recorded in
    /// parallel into a second ring and mixed in on read.
    pub fn start_with_ring(ring_secs: u64, record_mic: bool) -> Self {
        let freq = qpc_freq();
        let ring = Arc::new(Mutex::new(AudioRing::with_seconds(freq, ring_secs)));
        let mic_ring = Arc::new(Mutex::new(AudioRing::with_seconds(freq, ring_secs)));
        let status = Arc::new(Mutex::new(AudioStatus::Starting));
        let mic_status = Arc::new(Mutex::new(if record_mic {
            AudioStatus::Starting
        } else {
            AudioStatus::Disabled
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let join = {
            let ring = ring.clone();
            let status = status.clone();
            let stop = stop.clone();
            thread::spawn(move || {
                match unsafe { run_loopback(ring, status.clone(), stop, freq) } {
                    Ok(()) => {}
                    Err(e) => {
                        *status.lock().unwrap() = AudioStatus::Error(e);
                    }
                }
            })
        };
        let mut svc = Self {
            ring,
            mic_ring,
            status,
            mic_status,
            stop,
            join: Some(join),
            mic_stop: None,
            mic_join: None,
            freq,
            mic_enabled: false,
        };
        if record_mic {
            svc.start_mic();
        }
        svc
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
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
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

#[cfg(windows)]
unsafe fn run_loopback(
    ring: Arc<Mutex<AudioRing>>,
    status: Arc<Mutex<AudioStatus>>,
    stop: Arc<AtomicBool>,
    freq: i64,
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
    ring.lock().unwrap().seed_anchor(qpc_now());

    {
        let mut st = status.lock().unwrap();
        *st = AudioStatus::Running(format!(
            "{} Hz · {} ch · {}",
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
    let mut scratch: Vec<f32>;
    let _ = freq;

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
}
