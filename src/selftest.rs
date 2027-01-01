//! Headless end-to-end check: starts capture + loopback audio, samples CPU/RAM,
//! saves a short replay clip and a short long-form recording, then verifies both
//! files with ffprobe (or FFmpeg's own stream report when ffprobe is absent, as
//! in the slim Windows package). Run with `Starry.exe --selftest`; log lands in
//! `%TEMP%\starry-selftest.log` (and stdout when a console is attached).

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::audio::{AudioService, AudioStatus};
use crate::capture::{probe_encoder, Capture, OUTPUT_FPS, OUTPUT_H, OUTPUT_W};
use crate::clips::{
    audio_frames_for, base_name_for, build_base_name, create_staging, now_iso, run_remux,
    scan_library, stage_into, stage_segments, RemuxJob, Staged,
};
use crate::recording::AudioDumper;
use crate::platform::{self, find_ffmpeg, ResourceSampler};

const CLIP_SECS: f64 = 4.0;
const RECORD_SECS: f64 = 4.3;

struct ProbeInfo {
    width: u32,
    height: u32,
    fps: String,
    video_codec: String,
    audio_codec: Option<String>,
    audio_channels: Option<u32>,
    duration: f64,
    size: u64,
}

fn parse_probe(text: &str) -> ProbeInfo {
    let mut info = ProbeInfo {
        width: 0,
        height: 0,
        fps: String::new(),
        video_codec: String::new(),
        audio_codec: None,
        audio_channels: None,
        duration: 0.0,
        size: 0,
    };
    let mut cur_type = String::new();
    let mut pending_codec = String::new();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            // ffprobe emits codec_name before codec_type for each stream.
            "codec_name" => pending_codec = v.to_string(),
            "codec_type" => {
                cur_type = v.to_string();
                match cur_type.as_str() {
                    "video" => info.video_codec = pending_codec.clone(),
                    "audio" => info.audio_codec = Some(pending_codec.clone()),
                    _ => {}
                }
            }
            "width" if cur_type == "video" => info.width = v.parse().unwrap_or(0),
            "height" if cur_type == "video" => info.height = v.parse().unwrap_or(0),
            "r_frame_rate" if cur_type == "video" => info.fps = v.to_string(),
            "channels" if cur_type == "audio" => info.audio_channels = v.parse().ok(),
            // Format section is printed last, so its values win over per-stream ones.
            "duration" => info.duration = v.parse().unwrap_or(0.0),
            "size" => info.size = v.parse().unwrap_or(0),
            _ => {}
        }
    }
    info
}

fn run_ffprobe(ffprobe: &Path, file: &Path) -> Result<ProbeInfo, String> {
    let mut cmd = Command::new(ffprobe);
    platform::hide_console(&mut cmd);
    let out = cmd
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration,size:stream=codec_type,codec_name,width,height,r_frame_rate,channels,sample_rate",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(file)
        .output()
        .map_err(|e| format!("launch ffprobe: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ffprobe exited {}: {}",
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(parse_probe(&String::from_utf8_lossy(&out.stdout)))
}

fn parse_hms(tok: &str) -> Option<f64> {
    let mut parts = tok.trim().split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let s: f64 = parts.next()?.parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + s)
}

fn parse_resolution(tok: &str) -> Option<(u32, u32)> {
    let first = tok.trim().split([' ', '[']).next()?;
    let (w, h) = first.split_once('x')?;
    if !w.chars().all(|c| c.is_ascii_digit()) || !h.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((w.parse().ok()?, h.parse().ok()?))
}

fn layout_channels(tok: &str) -> Option<u32> {
    match tok {
        "mono" => Some(1),
        "stereo" | "downmix" => Some(2),
        "2.1" => Some(3),
        "3.0" | "3.0(back)" => Some(3),
        "4.0" | "quad" | "quad(side)" => Some(4),
        "5.0" => Some(5),
        "5.1" | "5.1(side)" => Some(6),
        "6.1" => Some(7),
        "7.1" | "7.1(wide)" => Some(8),
        _ => None,
    }
}

/// Stream summary parsed from `ffmpeg -i` stderr. Used when ffprobe is not
/// shipped with the package, so verification needs only the bundled ffmpeg.
fn parse_ffmpeg_probe(stderr: &str, size: u64) -> ProbeInfo {
    let mut info = ProbeInfo {
        width: 0,
        height: 0,
        fps: String::new(),
        video_codec: String::new(),
        audio_codec: None,
        audio_channels: None,
        duration: 0.0,
        size,
    };
    for line in stderr.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Duration:") {
            if let Some(tok) = rest.split(',').next().and_then(|t| parse_hms(t.trim())) {
                info.duration = tok;
            }
        }
        if let Some(pos) = line.find("Video: ") {
            let rest = &line[pos + 7..];
            if info.video_codec.is_empty() {
                info.video_codec = rest
                    .split([' ', '('])
                    .next()
                    .unwrap_or("")
                    .to_string();
            }
            for tok in rest.split(',') {
                let t = tok.trim();
                if let Some((w, h)) = parse_resolution(t) {
                    if info.width == 0 {
                        info.width = w;
                        info.height = h;
                    }
                }
                if info.fps.is_empty() {
                    if let Some(n) = t.strip_suffix(" fps") {
                        let n = n.trim();
                        if !n.is_empty() {
                            info.fps = n.to_string();
                        }
                    }
                }
            }
        }
        if let Some(pos) = line.find("Audio: ") {
            let rest = &line[pos + 7..];
            if info.audio_codec.is_none() {
                info.audio_codec = rest
                    .split([' ', '('])
                    .next()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            for tok in rest.split(',') {
                let t = tok.trim();
                if info.audio_channels.is_none() {
                    info.audio_channels = layout_channels(t);
                }
            }
        }
    }
    info
}

fn run_ffmpeg_probe(ffmpeg: &Path, file: &Path) -> Result<ProbeInfo, String> {
    let mut cmd = Command::new(ffmpeg);
    platform::hide_console(&mut cmd);
    let out = cmd
        .args(["-hide_banner", "-i"])
        .arg(file)
        .args(["-f", "null", "-"])
        .output()
        .map_err(|e| format!("launch ffmpeg probe: {e}"))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        return Err(format!(
            "ffmpeg probe exited {}: {}",
            out.status.code().unwrap_or(-1),
            stderr.trim()
        ));
    }
    let size = fs::metadata(file).map(|m| m.len()).unwrap_or(0);
    Ok(parse_ffmpeg_probe(&stderr, size))
}

pub fn run() -> i32 {
    let log_path = std::env::temp_dir().join("starry-selftest.log");
    let mut log = String::new();
    let mut failures: Vec<String> = Vec::new();
    macro_rules! line {
        ($($t:tt)*) => {{
            let s = format!($($t)*);
            log.push_str(&s);
            log.push('\n');
            println!("{s}");
        }};
    }
    macro_rules! check {
        ($cond:expr, $ok:expr, $fail:expr) => {{
            if $cond {
                line!("CHECK PASS: {}", $ok);
            } else {
                line!("CHECK FAIL: {}", $fail);
                failures.push(format!("{}", $fail));
            }
        }};
    }

    line!(
        "Starry selftest · {} · {}",
        platform::EDITION_NAME,
        now_iso()
    );
    line!("OS: {} {}", std::env::consts::OS, std::env::consts::ARCH);

    // ---------------------------------------------------------- ffmpeg + encoder
    let Some(ffmpeg) = find_ffmpeg(None) else {
        line!(
            "FAIL: {} not found (STARRY_FFMPEG / beside exe / PATH)",
            platform::FFMPEG_EXE
        );
        let _ = fs::write(&log_path, &log);
        return 1;
    };
    line!("ffmpeg: {}", ffmpeg.display());
    let encoder = match probe_encoder(&ffmpeg) {
        Ok(e) => e,
        Err(e) => {
            line!("FAIL: encoder probe: {e}");
            let _ = fs::write(&log_path, &log);
            return 1;
        }
    };
    line!("encoder: {encoder}");
    let ffprobe = ffmpeg
        .parent()
        .map(|d| d.join(platform::FFPROBE_EXE))
        .filter(|p| p.is_file());
    line!(
        "ffprobe: {}",
        ffprobe
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "not found (using ffmpeg stream probe)".into())
    );

    // ---------------------------------------------------------- audio + tone
    let mut audio = AudioService::start();
    let audio_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match audio.status() {
            AudioStatus::Starting if Instant::now() < audio_deadline => {
                thread::sleep(Duration::from_millis(50));
            }
            st => {
                line!("audio service: {:?}", st);
                break;
            }
        }
    }
    let mut tone: Option<Child> = ffmpeg
        .parent()
        .map(|d| d.join(platform::FFPLAY_EXE))
        .filter(|p| p.is_file())
        .and_then(|ffplay| {
            let mut cmd = Command::new(ffplay);
            platform::hide_console(&mut cmd);
            cmd.args([
                "-nodisp",
                "-autoexit",
                "-loglevel",
                "quiet",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "30",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()
        });
    let tone_started = tone.is_some();
    line!(
        "tone via ffplay: {}",
        if tone_started { "440 Hz started" } else { "ffplay unavailable · silence only" }
    );

    // ---------------------------------------------------------- sandbox dirs
    let base = std::env::temp_dir().join("starry-selftest");
    let clips_dir = base.join("clips");
    let ring_root = base.join("ring");
    let session_dir = ring_root.join("session_selftest");
    let _ = fs::remove_dir_all(&base);
    if let Err(e) = fs::create_dir_all(&clips_dir) {
        line!("FAIL: create {}: {e}", clips_dir.display());
        stop_tone(&mut tone);
        return 1;
    }
    line!("sandbox: {}", base.display());

    // ---------------------------------------------------------- capture
    let mut cap = match Capture::start(&ffmpeg, &session_dir, &encoder, 0, 20, 75) {
        Ok(c) => c,
        Err(e) => {
            line!("FAIL: capture start: {e}");
            stop_tone(&mut tone);
            return 1;
        }
    };
    line!("capture pid {} started", cap.pid);

    // Warm up: wait for ~10 s of completed 1 s segments.
    let warm_deadline = Instant::now() + Duration::from_secs(40);
    let mut last_logged = 0.0;
    loop {
        cap.poll();
        if !cap.is_running() {
            line!(
                "FAIL: capture died during warmup: {}",
                cap.error.clone().unwrap_or_default()
            );
            line!("ffmpeg log: {}", crate::capture::read_log_tail(&session_dir.join("ffmpeg.log"), 8));
            break;
        }
        let end = cap.last_end();
        if end - last_logged >= 1.0 {
            line!("warmup: {end:.1} s buffered ({} segments)", cap.segments.len());
            last_logged = end;
        }
        if end >= 10.0 {
            break;
        }
        if Instant::now() >= warm_deadline {
            line!("FAIL: warmup timed out at {end:.1} s buffered");
            failures.push("warmup timed out".into());
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }

    // ---------------------------------------------------------- CPU / RAM sample
    let mut sampler = ResourceSampler::new();
    let _ = sampler.sample(Some(cap.pid));
    let mut cpu_sum = 0.0f32;
    let mut cpu_max = 0.0f32;
    let mut ram_sum = 0.0f32;
    let mut cpu_n = 0usize;
    let mut own_ram_sum = 0.0f32;
    let mut ff_ram_sum = 0.0f32;
    let sample_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < sample_deadline {
        thread::sleep(Duration::from_millis(500));
        cap.poll();
        let m = sampler.sample(Some(cap.pid));
        cpu_sum += m.cpu_pct;
        cpu_max = cpu_max.max(m.cpu_pct);
        ram_sum += m.total_ram_mb();
        own_ram_sum += m.own_ram_mb;
        ff_ram_sum += m.ffmpeg_ram_mb;
        cpu_n += 1;
        line!(
            "sample {cpu_n}: cpu {:.2}% · starry {:.1} MB · ffmpeg {:.1} MB · total {:.1} MB",
            m.cpu_pct,
            m.own_ram_mb,
            m.ffmpeg_ram_mb,
            m.total_ram_mb()
        );
    }
    let (cpu_avg, ram_avg, own_avg, ff_avg) = if cpu_n > 0 {
        (
            cpu_sum / cpu_n as f32,
            ram_sum / cpu_n as f32,
            own_ram_sum / cpu_n as f32,
            ff_ram_sum / cpu_n as f32,
        )
    } else {
        (0.0, 0.0, 0.0, 0.0)
    };
    line!(
        "steady state ({cpu_n} samples): cpu avg {cpu_avg:.2}% max {cpu_max:.2}% · ram avg {ram_avg:.1} MB (starry {own_avg:.1} + ffmpeg {ff_avg:.1})"
    );

    // Ring stats
    if let Ok(r) = audio.ring.lock() {
        line!(
            "audio ring: packets {} · has_audio {} · written {} frames · cap {:.0} s",
            r.packets(),
            r.has_audio(),
            r.written_frame(),
            r.capacity_seconds()
        );
    }

    // ---------------------------------------------------------- 4 s clip
    line!("--- save {} s clip ---", CLIP_SECS as u32);
    let clip_meta = match cap.tail_for(CLIP_SECS) {
        Some((first, span)) => {
            let segs = cap.segments[first..].to_vec();
            let start_time = segs[0].start;
            let start_qpc = cap.video_time_to_qpc(start_time);
            line!(
                "tail: {} segments from t={start_time:.3} to {:.3} (span {span:.3} s), audio start qpc delta {:.3} s",
                segs.len(),
                cap.last_end(),
                (start_qpc - cap.epoch_qpc.load(std::sync::atomic::Ordering::SeqCst)) as f64
                    / cap.freq as f64
            );
            let frames = audio_frames_for(CLIP_SECS);
            let mix = audio.mix();
            match stage_segments(
                &clips_dir,
                &segs,
                Some((&mix, start_qpc, frames)),
            ) {
                Ok(staged) => {
                    line!(
                        "staged clip: {} (audio.pcm: {})",
                        staged.staging_dir.display(),
                        staged.audio_path.is_some()
                    );
                    let base = build_base_name("Selftest", "clip15");
                    let job = RemuxJob {
                        ffmpeg: ffmpeg.clone(),
                        staging: staged,
                        duration: CLIP_SECS,
                        clips_dir: clips_dir.clone(),
                        base_name: base,
                        kind: "clip15".into(),
                        game: "Selftest".into(),
                        created: now_iso(),
                        wait: None,
                    };
                    match run_remux(job) {
                        Ok(m) => {
                            line!(
                                "clip saved: {} · {:.2} s · {} bytes · audio {}",
                                m.file_name,
                                m.duration_secs,
                                m.size_bytes,
                                m.has_audio
                            );
                            Some(m)
                        }
                        Err(e) => {
                            line!("FAIL: clip remux: {e}");
                            failures.push("clip remux".into());
                            None
                        }
                    }
                }
                Err(e) => {
                    line!("FAIL: stage clip: {e}");
                    failures.push("stage clip".into());
                    None
                }
            }
        }
        None => {
            line!("FAIL: tail_for({CLIP_SECS}) returned None at last_end {:.2}", cap.last_end());
            failures.push("clip tail unavailable".into());
            None
        }
    };

    // ---------------------------------------------------------- long recording
    line!("--- long recording (~{RECORD_SECS} s) ---");
    cap.poll();
    let rec_start_time = cap.last_end();
    let rec_start_qpc = cap.video_time_to_qpc(rec_start_time);
    let rec_meta = match create_staging(&clips_dir) {
        Ok(stage_dir) => {
            cap.hold_segments = true;
            let dumper = AudioDumper::start(
                audio.mix(),
                stage_dir.join("audio.pcm"),
                rec_start_qpc,
            );
            // Let it run past RECORD_SECS and land on a segment boundary.
            let want_end = rec_start_time + RECORD_SECS;
            let rec_deadline = Instant::now() + Duration::from_secs(20);
            loop {
                cap.poll();
                if cap.last_end() >= want_end || Instant::now() >= rec_deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            let stop_time = cap.last_end();
            let segs = cap.segments_between(rec_start_time, stop_time);
            line!(
                "recording span t={rec_start_time:.3}..{stop_time:.3} ({:.3} s), {} segments",
                stop_time - rec_start_time,
                segs.len()
            );
            cap.hold_segments = false;
            let list = stage_into(&stage_dir, &segs);
            let end_qpc = cap.video_time_to_qpc(stop_time);
            let wait = dumper.stop(end_qpc);
            match list {
                Ok(list_path) => {
                    let staged = Staged {
                        staging_dir: stage_dir.clone(),
                        list_path,
                        audio_path: Some(stage_dir.join("audio.pcm")),
                    };
                    // Exercise a non-default pattern through the whole remux path.
                    let base = base_name_for("{date}_{game}_{kind}", "Selftest", "recording");
                    line!("custom pattern base name: {base}");
                    let job = RemuxJob {
                        ffmpeg: ffmpeg.clone(),
                        staging: staged,
                        duration: stop_time - rec_start_time,
                        clips_dir: clips_dir.clone(),
                        base_name: base,
                        kind: "recording".into(),
                        game: "Selftest".into(),
                        created: now_iso(),
                        wait,
                    };
                    match run_remux(job) {
                        Ok(m) => {
                            line!(
                                "recording saved: {} · {:.2} s · {} bytes · audio {}",
                                m.file_name,
                                m.duration_secs,
                                m.size_bytes,
                                m.has_audio
                            );
                            Some(m)
                        }
                        Err(e) => {
                            line!("FAIL: recording remux: {e}");
                            failures.push("recording remux".into());
                            None
                        }
                    }
                }
                Err(e) => {
                    line!("FAIL: stage recording: {e}");
                    failures.push("stage recording".into());
                    None
                }
            }
        }
        Err(e) => {
            line!("FAIL: create recording staging: {e}");
            failures.push("recording staging".into());
            None
        }
    };

    // Capture is no longer needed.
    let ffmpeg_log = crate::capture::read_log_tail(&session_dir.join("ffmpeg.log"), 5);
    drop(cap);
    stop_tone(&mut tone);
    audio.stop();

    // ---------------------------------------------------------- verify files
    for (label, meta) in [
        ("clip", clip_meta.as_ref()),
        ("recording", rec_meta.as_ref()),
    ] {
        let Some(meta) = meta else {
            continue;
        };
        let path = clips_dir.join(&meta.file_name);
        let probed = match &ffprobe {
            Some(p) => run_ffprobe(p, &path).map(|p| (p, "ffprobe")),
            None => run_ffmpeg_probe(&ffmpeg, &path).map(|p| (p, "ffmpeg")),
        };
        match probed {
            Ok((p, tool)) => {
                line!(
                    "{label} probe ({tool}): video {} {}x{} fps {} · audio {:?} channels {:?} · duration {:.3} s · size {} bytes",
                    p.video_codec,
                    p.width,
                    p.height,
                    p.fps,
                    p.audio_codec,
                    p.audio_channels,
                    p.duration,
                    p.size
                );
                check!(
                    p.video_codec == "h264",
                    format!("{label} video codec h264"),
                    format!("{label} video codec is {:?}, expected h264", p.video_codec)
                );
                check!(
                    p.width == OUTPUT_W && p.height == OUTPUT_H,
                    format!("{label} is {OUTPUT_W}x{OUTPUT_H}"),
                    format!("{label} is {}x{}, expected {OUTPUT_W}x{OUTPUT_H}", p.width, p.height)
                );
                let fps_ok = p.fps == format!("{OUTPUT_FPS}/1") || p.fps == OUTPUT_FPS.to_string();
                check!(
                    fps_ok,
                    format!("{label} is {OUTPUT_FPS} fps"),
                    format!("{label} fps is {:?}, expected {OUTPUT_FPS}/1", p.fps)
                );
                let dur_ok = p.duration >= CLIP_SECS - 0.45 && p.duration <= RECORD_SECS + 0.75;
                check!(
                    dur_ok,
                    format!("{label} duration {:.2} s in range", p.duration),
                    format!("{label} duration {:.2} s out of range {CLIP_SECS}..{:.2}", p.duration, RECORD_SECS + 0.75)
                );
                if tone_started {
                    check!(
                        p.audio_codec.as_deref() == Some("aac"),
                        format!("{label} has AAC audio ({:?}, {} ch)", p.audio_codec, p.audio_channels.unwrap_or(0)),
                        format!("{label} missing AAC audio (got {:?})", p.audio_codec)
                    );
                } else {
                    line!("note: no tone source · audio track not required for {label}");
                }
            }
            Err(e) => {
                line!("FAIL: {label} probe: {e}");
                failures.push(format!("{label} probe"));
            }
        }
    }

    // Library view
    let lib = scan_library(&clips_dir);
    line!("library scan: {} entries", lib.len());
    for e in &lib {
        line!(
            "  {} · {} · {:.2} s · audio {}",
            e.meta.file_name,
            e.meta.kind,
            e.meta.duration_secs,
            e.meta.has_audio
        );
    }
    check!(
        lib.len() == 2,
        "library lists both saved files",
        format!("library lists {} entries, expected 2", lib.len())
    );
    if let Some(m) = &clip_meta {
        let on_disk = clips_dir.join(&m.file_name).is_file();
        let sidecar = crate::clips::meta_path_for(&clips_dir.join(&m.file_name)).is_file();
        check!(on_disk && sidecar, "clip MP4 + metadata sidecar on disk", "clip files missing");
    }
    if let Some(m) = &rec_meta {
        let on_disk = clips_dir.join(&m.file_name).is_file();
        let sidecar = crate::clips::meta_path_for(&clips_dir.join(&m.file_name)).is_file();
        check!(on_disk && sidecar, "recording MP4 + metadata sidecar on disk", "recording files missing");
    }

    if !ffmpeg_log.is_empty() {
        line!("ffmpeg log tail: {ffmpeg_log}");
    }

    let ok = failures.is_empty();
    line!(
        "SELFTEST {} · {} failure(s)",
        if ok { "PASS" } else { "FAIL" },
        failures.len()
    );
    for f in &failures {
        line!("  - {f}");
    }
    let _ = fs::write(&log_path, &log);
    println!("log: {}", log_path.display());
    if ok {
        0
    } else {
        1
    }
}

fn stop_tone(tone: &mut Option<Child>) {
    if let Some(mut c) = tone.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_STDERR: &str = "Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'clip.mp4':\n  Duration: 00:00:04.02, start: 0.000000, bitrate: 18000 kb/s\n  Stream #0:0[0x1](und): Video: h264 (High) (avc1 / 0x31637661), yuv420p(tv, bt709, progressive), 1920x1080 [SAR 1:1 DAR 16:9], 60 fps, 60 tbr, 15360 tbn (default)\n  Stream #0:1[0x2](und): Audio: aac (LC) (mp4a / 0x6134706D), 48000 Hz, stereo, fltp, 160 kb/s (default)\n";

    #[test]
    fn ffmpeg_probe_reads_video_audio_and_duration() {
        let info = parse_ffmpeg_probe(SAMPLE_STDERR, 4096);
        assert_eq!(info.video_codec, "h264");
        assert_eq!((info.width, info.height), (1920, 1080));
        assert_eq!(info.fps, "60");
        assert_eq!(info.audio_codec.as_deref(), Some("aac"));
        assert_eq!(info.audio_channels, Some(2));
        assert!((info.duration - 4.02).abs() < 1e-6);
        assert_eq!(info.size, 4096);
    }

    #[test]
    fn ffmpeg_probe_handles_silent_file() {
        let text = "  Duration: 00:01:02.50, start: 0.000000, bitrate: 9000 kb/s\n  Stream #0:0[0x1](und): Video: h264 (High), yuv420p(progressive), 1280x720, 30 fps, 30 tbr, 15360 tbn\n";
        let info = parse_ffmpeg_probe(text, 0);
        assert_eq!((info.width, info.height), (1280, 720));
        assert_eq!(info.fps, "30");
        assert_eq!(info.audio_codec, None);
        assert!(info.duration > 62.0 && info.duration < 63.0);
    }
}
