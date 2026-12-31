use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::os::windows::process::CommandExt;

use crate::winutil::{primary_resolution, qpc_freq, qpc_now, NO_WINDOW};

pub const OUTPUT_W: u32 = 1920;
pub const OUTPUT_H: u32 = 1080;
pub const OUTPUT_FPS: u32 = 60;

#[derive(Clone, Debug)]
pub enum ProbeState {
    Pending,
    Done(String),
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct Segment {
    pub name: String,
    pub path: PathBuf,
    pub start: f64,
    pub end: f64,
}

impl Segment {
    pub fn duration(&self) -> f64 {
        (self.end - self.start).max(0.0)
    }
}

/// True when the AMF GPU scaler (`vpp_amf`) can replace the CPU swscale chain.
/// It only runs on AMD hardware encoders and it stretches rather than
/// letterboxes, so it is used only for the primary monitor when that display
/// already has the 16:9 shape of the 1920x1080 output. Anything else keeps
/// the letterboxing swscale chain. Without the explicit full→studio range and
/// bt709 profile the GPU path crushes darks and shifts colour.
pub fn gpu_scale_chain(encoder: &str, monitor: u32) -> bool {
    if encoder != "h264_amf" || monitor != 0 {
        return false;
    }
    let (w, h) = primary_resolution();
    if w <= 0 || h <= 0 {
        return false;
    }
    let src = w as f64 / h as f64;
    let dst = OUTPUT_W as f64 / OUTPUT_H as f64;
    (src - dst).abs() <= 0.01
}

/// The capture filter chain. Desktop Duplication (GPU) → either the AMF video
/// processor (16:9 AMF) or system memory → 1080p60 letterboxed scale → nv12.
pub fn filter_chain(monitor: u32, encoder: &str) -> String {
    if gpu_scale_chain(encoder, monitor) {
        return format!(
            "ddagrab=output_idx={monitor}:framerate={OUTPUT_FPS}:draw_mouse=1,\
vpp_amf=w={OUTPUT_W}:h={OUTPUT_H}:format=nv12:in_color_range=full:\
out_color_range=studio:color_profile=bt709,hwdownload,format=nv12"
        );
    }
    format!(
        "ddagrab=output_idx={monitor}:framerate={OUTPUT_FPS}:draw_mouse=1,hwdownload,format=bgra,\
scale={OUTPUT_W}:{OUTPUT_H}:flags=fast_bilinear:force_original_aspect_ratio=decrease,\
pad={OUTPUT_W}:{OUTPUT_H}:(ow-iw)/2:(oh-ih)/2:color=black,format=nv12"
    )
}

pub fn encoder_args(encoder: &str, bitrate_mbps: u32) -> Vec<String> {
    let b = format!("{bitrate_mbps}M");
    let s = |v: &str| v.split_whitespace().map(|x| x.to_string()).collect::<Vec<_>>();
    match encoder {
        "h264_amf" => {
            // Lean AMF session: no pre-analysis/pre-encode lookahead buffers and a
            // shallow async queue cut ffmpeg's working set roughly in half while the
            // fixed-GOP CBR stream keeps frame pacing steady.
            let mut v = s("-c:v h264_amf -usage high_quality -quality quality -rc cbr -g 60 -keyint_min 60 -bf 0 -async_depth 2 -preencode 0 -smart_access_video 0 -high_motion_quality_boost_enable 0 -preanalysis 0");
            v.push("-b:v".into());
            v.push(b);
            v
        }
        "h264_nvenc" => {
            let mut v = s("-c:v h264_nvenc -preset p4 -tune hq -rc cbr -g 60 -bf 0");
            v.push("-b:v".into());
            v.push(b);
            v
        }
        "h264_qsv" => {
            let mut v = s("-c:v h264_qsv -preset medium -g 60 -bf 0 -look_ahead 0");
            v.push("-b:v".into());
            v.push(b);
            v
        }
        _ => {
            let mut v = s("-c:v libx264 -preset veryfast -tune zerolatency -g 60 -bf 0 -pix_fmt nv12");
            let bufsize = format!("{}M", bitrate_mbps * 2);
            v.push("-b:v".into());
            v.push(b.clone());
            v.push("-maxrate".into());
            v.push(b);
            v.push("-bufsize".into());
            v.push(bufsize);
            v
        }
    }
}

/// Probe encoders in preference order with a short real encode. AMF/NVENC/QSV
/// all offload the encode; libx264 is the last-resort CPU path.
pub fn probe_encoder(ffmpeg: &Path) -> Result<String, String> {
    let candidates = ["h264_amf", "h264_nvenc", "h264_qsv", "libx264"];
    for name in candidates {
        let mut cmd = Command::new(ffmpeg);
        cmd.creation_flags(NO_WINDOW);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=1280x720:rate=60,format=nv12",
            "-t",
            "1",
        ]);
        for a in encoder_args(name, 10) {
            cmd.arg(a);
        }
        cmd.args(["-f", "null", "-"]);
        if let Ok(out) = cmd.output() {
            if out.status.success() {
                return Ok(name.to_string());
            }
        }
    }
    Err("no working H.264 encoder (tried h264_amf, h264_nvenc, h264_qsv, libx264)".into())
}

/// Runs the probe on a background thread; the UI polls the shared state.
pub fn spawn_probe(ffmpeg: Option<PathBuf>) -> Arc<Mutex<ProbeState>> {
    let state = Arc::new(Mutex::new(ProbeState::Pending));
    let st = state.clone();
    thread::spawn(move || {
        let result = match ffmpeg {
            Some(ff) => probe_encoder(&ff),
            None => Err("ffmpeg.exe not found".into()),
        };
        let mut guard = st.lock().unwrap();
        *guard = match result {
            Ok(name) => ProbeState::Done(name),
            Err(e) => ProbeState::Failed(e),
        };
    });
    state
}

#[allow(dead_code)]
pub fn ffprobe_path(ffmpeg: &Path) -> Option<PathBuf> {
    let dir = ffmpeg.parent()?;
    let p = dir.join("ffprobe.exe");
    if p.is_file() {
        Some(p)
    } else {
        None
    }
}

fn filter_log(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .filter(|l| !l.contains("consist of logical processors"))
        .filter(|l| !l.contains("onnxruntime"))
        .map(|l| l.to_string())
        .collect()
}

pub fn read_log_tail(path: &Path, lines: usize) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let kept = filter_log(&text);
    let tail = kept
        .iter()
        .rev()
        .take(lines)
        .rev()
        .cloned()
        .collect::<Vec<_>>()
        .join(" | ");
    if tail.len() > 600 {
        format!("…{}", &tail[tail.len() - 600..])
    } else {
        tail
    }
}

fn segment_idx(name: &str) -> Option<u64> {
    name.strip_prefix("seg_")?.strip_suffix(".ts")?.parse().ok()
}

pub struct Capture {
    child: Child,
    pub pid: u32,
    pub dir: PathBuf,
    index_path: PathBuf,
    log_path: PathBuf,
    pub segments: Vec<Segment>,
    pub epoch_qpc: Arc<AtomicI64>,
    pub freq: i64,
    stop_watcher: Arc<AtomicBool>,
    watcher: Option<JoinHandle<()>>,
    /// While true, completed segments are never pruned (long recording active).
    pub hold_segments: bool,
    pub keep_segments: usize,
    pub encoder: String,
    pub error: Option<String>,
    pub exit_code: Option<i32>,
    next_idx: u64,
    #[allow(dead_code)]
    pub started_at: Instant,
}

impl Capture {
    pub fn start(
        ffmpeg: &Path,
        session_dir: &Path,
        encoder: &str,
        monitor: u32,
        bitrate_mbps: u32,
        keep_segments: usize,
    ) -> Result<Capture, String> {
        if session_dir.exists() {
            let _ = fs::remove_dir_all(session_dir);
        }
        fs::create_dir_all(session_dir).map_err(|e| format!("create session dir: {e}"))?;
        let index_path = session_dir.join("segment_index.csv");
        let log_path = session_dir.join("ffmpeg.log");
        let log = File::create(&log_path).map_err(|e| format!("create ffmpeg log: {e}"))?;
        let out_pattern = session_dir.join("seg_%06d.ts");

        let mut cmd = Command::new(ffmpeg);
        cmd.creation_flags(NO_WINDOW);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log));
        cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
            .arg(filter_chain(monitor, encoder));
        cmd.arg("-an");
        for a in encoder_args(encoder, bitrate_mbps) {
            cmd.arg(a);
        }
        cmd.args([
            "-f",
            "segment",
            "-segment_time",
            "1",
            "-reset_timestamps",
            "1",
            "-segment_format",
            "mpegts",
            "-segment_list",
        ])
        .arg(&index_path)
        .args(["-segment_list_type", "csv"])
        .arg(&out_pattern);

        let child = cmd
            .spawn()
            .map_err(|e| format!("failed to launch ffmpeg ({}): {e}", ffmpeg.display()))?;
        let pid = child.id();
        let freq = qpc_freq();
        let epoch_qpc = Arc::new(AtomicI64::new(qpc_now()));
        let stop_watcher = Arc::new(AtomicBool::new(false));
        let watcher = spawn_epoch_watcher(
            index_path.clone(),
            epoch_qpc.clone(),
            stop_watcher.clone(),
            freq,
        );

        let mut cap = Capture {
            child,
            pid,
            dir: session_dir.to_path_buf(),
            index_path,
            log_path,
            segments: Vec::new(),
            epoch_qpc,
            freq,
            stop_watcher,
            watcher: Some(watcher),
            hold_segments: false,
            keep_segments: keep_segments.max(2),
            encoder: encoder.to_string(),
            error: None,
            exit_code: None,
            next_idx: 0,
            started_at: Instant::now(),
        };

        // Surface an immediate crash (bad monitor index, encoder failure) as a start error.
        thread::sleep(Duration::from_millis(400));
        match cap.child.try_wait() {
            Ok(Some(status)) => {
                let tail = read_log_tail(&cap.log_path, 6);
                cap.exit_code = status.code();
                cap.error = Some(format!(
                    "ffmpeg exited during start (code {}): {tail}",
                    status
                        .code()
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "?".into())
                ));
                Err(cap.error.clone().unwrap_or_default())
            }
            _ => {
                cap.poll();
                Ok(cap)
            }
        }
    }

    pub fn is_running(&self) -> bool {
        self.error.is_none() && self.exit_code.is_none()
    }

    pub fn poll(&mut self) {
        if let Ok(content) = fs::read_to_string(&self.index_path) {
            for line in content.lines() {
                let parts: Vec<&str> = line.split(',').collect();
                if parts.len() != 3 {
                    continue;
                }
                let name = parts[0].trim();
                let (Ok(start), Ok(end)) = (
                    parts[1].trim().parse::<f64>(),
                    parts[2].trim().parse::<f64>(),
                ) else {
                    continue;
                };
                let Some(idx) = segment_idx(name) else {
                    continue;
                };
                if idx < self.next_idx {
                    continue;
                }
                self.next_idx = idx + 1;
                self.segments.push(Segment {
                    name: name.to_string(),
                    path: self.dir.join(name),
                    start,
                    end,
                });
            }
        }

        if self.exit_code.is_none() && self.error.is_none() {
            if let Ok(Some(status)) = self.child.try_wait() {
                self.exit_code = status.code();
                let tail = read_log_tail(&self.log_path, 6);
                self.error = Some(format!(
                    "capture stopped (ffmpeg exit {}): {tail}",
                    status
                        .code()
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "?".into())
                ));
            }
        }

        if !self.hold_segments && self.segments.len() > self.keep_segments + 2 {
            let extra = self.segments.len() - self.keep_segments;
            let removed: Vec<Segment> = self.segments.drain(..extra).collect();
            for seg in removed {
                let _ = fs::remove_file(&seg.path);
            }
        }
    }

    /// QPC timestamp corresponding to video time `t` (seconds since ffmpeg capture start).
    pub fn video_time_to_qpc(&self, t: f64) -> i64 {
        self.epoch_qpc.load(Ordering::SeqCst) + (t * self.freq as f64) as i64
    }

    /// Wall-clock seconds since capture start, as ffmpeg's segment clock sees it.
    pub fn video_time_now(&self) -> f64 {
        (qpc_now() - self.epoch_qpc.load(Ordering::SeqCst)) as f64 / self.freq as f64
    }

    pub fn last_end(&self) -> f64 {
        self.segments.last().map(|s| s.end).unwrap_or(0.0)
    }

    #[allow(dead_code)]
    pub fn buffered_seconds(&self) -> f64 {
        self.segments.iter().map(|s| s.duration()).sum()
    }

    /// Tail of completed segments covering at least `duration` seconds. Returns the
    /// starting index into `segments` and the actual span, or None while warming up.
    pub fn tail_for(&self, duration: f64) -> Option<(usize, f64)> {
        let mut acc = 0.0;
        let mut first = None;
        for (i, seg) in self.segments.iter().enumerate().rev() {
            acc += seg.duration();
            first = Some(i);
            if acc >= duration - 0.02 {
                break;
            }
        }
        let first = first?;
        if acc < duration - 0.05 {
            return None;
        }
        Some((first, acc))
    }

    /// Completed segments fully inside [start, end).
    pub fn segments_between(&self, start: f64, end: f64) -> Vec<Segment> {
        self.segments
            .iter()
            .filter(|s| s.start >= start - 1e-3 && s.start < end - 1e-3)
            .cloned()
            .collect()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop_watcher.store(true, Ordering::SeqCst);
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(h) = self.watcher.take() {
            let _ = h.join();
        }
    }
}

fn spawn_epoch_watcher(
    index_path: PathBuf,
    epoch: Arc<AtomicI64>,
    stop: Arc<AtomicBool>,
    freq: i64,
) -> JoinHandle<()> {
    thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            if let Ok(content) = fs::read_to_string(&index_path) {
                if let Some(line) = content.lines().last() {
                    let parts: Vec<&str> = line.split(',').collect();
                    if parts.len() == 3 {
                        if let Ok(end) = parts[2].trim().parse::<f64>() {
                            if end > 0.0 {
                                // A segment just closed at video time `end`; anchor the
                                // video clock to the wall clock right now.
                                let ep = qpc_now() - (end * freq as f64) as i64;
                                epoch.store(ep, Ordering::SeqCst);
                                return;
                            }
                        }
                    }
                }
            }
            thread::sleep(Duration::from_millis(12));
        }
    })
}
