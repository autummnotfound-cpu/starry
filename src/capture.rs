use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use crate::platform::{self, qpc_freq, qpc_now};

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

pub fn encoder_args(encoder: &str, bitrate_mbps: u32) -> Vec<String> {
    let b = format!("{bitrate_mbps}M");
    let s = |v: &str| v.split_whitespace().map(|x| x.to_string()).collect::<Vec<_>>();
    let mut v = match encoder {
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
    };
    // Desktop capture (ddagrab) delivers frames only when the screen changes,
    // which leaves gaps in the PTS timeline and makes clips stutter on playback.
    // Pinning the output to constant 60 fps fills those gaps with duplicate
    // frames so every clip has a uniform 1/60 s frame timeline.
    v.extend(["-r", "60", "-fps_mode", "cfr"].map(String::from));
    v
}

/// Probe encoders in preference order with a short real encode. AMF/NVENC/QSV
/// all offload the encode; libx264 is the last-resort CPU path.
pub fn probe_encoder(ffmpeg: &Path) -> Result<String, String> {
    let candidates = platform::ENCODER_CANDIDATES;
    for name in candidates {
        let mut cmd = Command::new(ffmpeg);
        platform::hide_console(&mut cmd);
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
    Err(format!(
        "no working H.264 encoder (tried {})",
        candidates.join(", ")
    ))
}

/// Runs the probe on a background thread; the UI polls the shared state.
pub fn spawn_probe(ffmpeg: Option<PathBuf>) -> Arc<Mutex<ProbeState>> {
    let state = Arc::new(Mutex::new(ProbeState::Pending));
    let st = state.clone();
    thread::spawn(move || {
        let result = match ffmpeg {
            Some(ff) => probe_encoder(&ff),
            None => Err(format!("{} not found", platform::FFMPEG_EXE)),
        };
        let mut guard = st.lock().unwrap();
        *guard = match result {
            Ok(name) => ProbeState::Done(name),
            Err(e) => ProbeState::Failed(e),
        };
    });
    state
}

/// Result of the wizard's live capture test: a real short encode through the
/// chosen monitor and encoder, plus one decoded frame for the preview.
#[derive(Clone, Debug)]
pub struct CaptureTest {
    pub preview_rgba: Vec<u8>,
    pub preview_w: u32,
    pub preview_h: u32,
    pub elapsed_ms: u64,
    pub bytes: u64,
    pub encoder: String,
}

/// Preview frame size for the wizard's capture test.
pub const TEST_PREVIEW_W: u32 = 480;
pub const TEST_PREVIEW_H: u32 = 270;
/// Wall-clock length of the test encode.
const TEST_SECS: f64 = 1.6;
/// Hard ceiling for the whole test encode before ffmpeg is killed.
const TEST_TIMEOUT: Duration = Duration::from_secs(9);

/// Record a short clip through the real capture pipeline (monitor grab +
/// encoder + MP4 mux, no audio) and decode one frame from it. Blocks for a
/// couple of seconds, so callers run it on a worker thread. Temp files live
/// under `temp_root/captest` and are removed before returning.
pub fn test_capture(
    ffmpeg: &Path,
    encoder: &str,
    monitor: u32,
    bitrate_mbps: u32,
    temp_root: &Path,
) -> Result<CaptureTest, String> {
    let dir = temp_root.join("captest");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| format!("create test folder: {e}"))?;
    let out = dir.join("test.mp4");
    let log_path = dir.join("test.log");
    let result = (|| -> Result<CaptureTest, String> {
        let log = File::create(&log_path).map_err(|e| format!("create test log: {e}"))?;
        let mut input = platform::capture_input_test(monitor, encoder)?;
        let mut cmd = Command::new(ffmpeg);
        platform::hide_console(&mut cmd);
        cmd.stdin(if input.feeder.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));
        cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
        for a in input.args.drain(..) {
            cmd.arg(a);
        }
        cmd.arg("-an");
        for a in encoder_args(encoder, bitrate_mbps) {
            cmd.arg(a);
        }
        cmd.args(["-t", &format!("{TEST_SECS}")]);
        cmd.arg(&out);

        let started = Instant::now();
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                if let Some(f) = input.feeder.as_mut() {
                    f.stop();
                }
                return Err(format!("failed to launch ffmpeg: {e}"));
            }
        };
        if let Err(e) = attach_feeder(&mut input.feeder, &mut child) {
            return Err(e);
        }
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Ok(st),
                Ok(None) => {
                    if started.elapsed() >= TEST_TIMEOUT {
                        // Kill first so the feeder's writes fail fast instead of
                        // stalling on a full pipe nobody drains.
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err(format!(
                            "capture test timed out after {} s",
                            TEST_TIMEOUT.as_secs()
                        ));
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!("wait for ffmpeg: {e}"));
                }
            }
        };
        // The child has exited or been killed; stop the portal feeder now so
        // its writer thread and PipeWire connection close before we inspect
        // the output file.
        if let Some(f) = input.feeder.as_mut() {
            f.stop();
        }
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let status = status?;
        if !status.success() {
            let tail = read_log_tail(&log_path, 4);
            let code = status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "?".into());
            return Err(format!("ffmpeg exited with code {code}: {tail}"));
        }
        let bytes = fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
        if bytes == 0 {
            let tail = read_log_tail(&log_path, 4);
            return Err(format!("ffmpeg wrote an empty file: {tail}"));
        }
        let seek = (TEST_SECS * 0.35).min(0.5);
        let preview_rgba = crate::clips::thumbnail_rgba(
            ffmpeg,
            &out,
            TEST_PREVIEW_W,
            TEST_PREVIEW_H,
            seek,
        )
        .ok_or_else(|| "the test clip recorded, but its preview frame could not be decoded".to_string())?;
        Ok(CaptureTest {
            preview_rgba,
            preview_w: TEST_PREVIEW_W,
            preview_h: TEST_PREVIEW_H,
            elapsed_ms,
            bytes,
            encoder: encoder.to_string(),
        })
    })();
    let _ = fs::remove_file(&out);
    let _ = fs::remove_file(&log_path);
    let _ = fs::remove_dir(&dir);
    result
}

#[allow(dead_code)]
pub fn ffprobe_path(ffmpeg: &Path) -> Option<PathBuf> {
    let dir = ffmpeg.parent()?;
    let p = dir.join(platform::FFPROBE_EXE);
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

/// Hand FFmpeg's stdin to the frame feeder, if this input has one. On any
/// failure the child is killed and reaped and the feeder is stopped, so the
/// caller can return the error without leaving a portal session or a stalled
/// ffmpeg behind.
fn attach_feeder(
    feeder: &mut Option<Box<dyn platform::FrameFeeder>>,
    child: &mut Child,
) -> Result<(), String> {
    let Some(f) = feeder.as_mut() else {
        return Ok(());
    };
    let res = match child.stdin.take() {
        Some(stdin) => f.attach(stdin),
        None => Err("ffmpeg stdin was not piped".to_string()),
    };
    if let Err(e) = res {
        let _ = child.kill();
        let _ = child.wait();
        f.stop();
        return Err(format!("frame feeder failed to start: {e}"));
    }
    Ok(())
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
    /// Frames pumped into ffmpeg's stdin on Wayland portal capture; `None` on
    /// Windows and Linux X11.
    feeder: Option<Box<dyn platform::FrameFeeder>>,
    /// While true, completed segments are never pruned (long recording active).
    pub hold_segments: bool,
    pub keep_segments: usize,
    pub encoder: String,
    pub error: Option<String>,
    pub exit_code: Option<i32>,
    next_idx: u64,
    /// Last time `segment_index.csv` was read; reads are throttled so the UI
    /// tick doesn't hit the filesystem every frame while idle.
    last_csv: Option<Instant>,
    #[allow(dead_code)]
    pub started_at: Instant,
}

/// How often `Capture::poll` re-reads the segment list written by ffmpeg.
const CSV_POLL_INTERVAL: Duration = Duration::from_millis(80);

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

        let mut input = platform::capture_input(monitor, encoder)?;
        let mut cmd = Command::new(ffmpeg);
        platform::hide_console(&mut cmd);
        cmd.stdin(if input.feeder.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));
        cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
        for a in input.args.drain(..) {
            cmd.arg(a);
        }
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

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                if let Some(f) = input.feeder.as_mut() {
                    f.stop();
                }
                return Err(format!("failed to launch ffmpeg ({}): {e}", ffmpeg.display()));
            }
        };
        if let Err(e) = attach_feeder(&mut input.feeder, &mut child) {
            return Err(e);
        }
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
            feeder: input.feeder,
            hold_segments: false,
            keep_segments: keep_segments.max(2),
            encoder: encoder.to_string(),
            error: None,
            exit_code: None,
            next_idx: 0,
            last_csv: None,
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
        // The segment list only advances once a second; reading it every
        // frame was pure syscall noise. Child liveness is still checked on
        // every call.
        let now = Instant::now();
        let csv_due = self
            .last_csv
            .map(|t| now.duration_since(t) >= CSV_POLL_INTERVAL)
            .unwrap_or(true);
        if csv_due {
            self.last_csv = Some(now);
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
        if let Some(mut f) = self.feeder.take() {
            f.stop();
        }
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
