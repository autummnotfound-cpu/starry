use chrono::{Local, SecondsFormat};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::os::windows::process::CommandExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::audio::{write_clip_audio, AudioRing};
use crate::capture::{Segment, OUTPUT_FPS, OUTPUT_H, OUTPUT_W};
use crate::winutil::NO_WINDOW;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClipMeta {
    pub file_name: String,
    pub kind: String,
    pub created: String,
    pub duration_secs: f64,
    pub game: String,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub has_audio: bool,
}

#[derive(Clone, Debug)]
pub struct ClipEntry {
    pub path: PathBuf,
    pub meta: ClipMeta,
}

pub fn sanitize_game(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
            last_dash = false;
        } else if ch.is_whitespace() || ch == '.' {
            if !last_dash && !out.is_empty() {
                out.push('-');
                last_dash = true;
            }
        } else if ch.is_ascii() {
            if !last_dash && !out.is_empty() {
                out.push('-');
                last_dash = true;
            }
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out.truncate(28);
    if out.is_empty() {
        "Desktop".into()
    } else {
        out
    }
}

pub fn now_iso() -> String {
    Local::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn build_base_name(game: &str, kind: &str) -> String {
    format!(
        "{}_{}_{}",
        sanitize_game(game),
        Local::now().format("%Y-%m-%d_%H-%M-%S"),
        kind
    )
}

/// Clip duration encoded in a saved kind: `clip<N>` → Some(N).
pub fn kind_secs(kind: &str) -> Option<u32> {
    kind.strip_prefix("clip")?.parse::<u32>().ok().filter(|n| *n > 0)
}

pub fn kind_label(kind: &str) -> String {
    match kind {
        "recording" => "Long recording".into(),
        other => match kind_secs(other) {
            Some(secs) => format!("{secs} s clip"),
            None => other.to_string(),
        },
    }
}

pub fn format_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    }
}

pub fn format_duration(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

pub fn meta_path_for(mp4: &Path) -> PathBuf {
    let mut os = mp4.as_os_str().to_os_string();
    os.push(".meta.json");
    PathBuf::from(os)
}

pub fn unique_final_path(clips_dir: &Path, base: &str) -> PathBuf {
    let first = clips_dir.join(format!("{base}.mp4"));
    if !first.exists() {
        return first;
    }
    for n in 2..10_000 {
        let p = clips_dir.join(format!("{base}_{n}.mp4"));
        if !p.exists() {
            return p;
        }
    }
    clips_dir.join(format!("{base}_{}.mp4", std::process::id()))
}

/// Scan `<clips_dir>/*.mp4.meta.json`, keep entries whose mp4 still exists, newest first.
pub fn scan_library(clips_dir: &Path) -> Vec<ClipEntry> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(clips_dir) else {
        return out;
    };
    for ent in rd.flatten() {
        let path = ent.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".mp4.meta.json") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<ClipMeta>(&text) else {
            continue;
        };
        let mp4 = clips_dir.join(&meta.file_name);
        if !mp4.is_file() {
            continue;
        }
        out.push(ClipEntry { path: mp4, meta });
    }
    out.sort_by(|a, b| {
        b.meta
            .created
            .cmp(&a.meta.created)
            .then_with(|| b.meta.file_name.cmp(&a.meta.file_name))
    });
    out
}

pub fn delete_clip(entry: &ClipEntry) -> Result<(), String> {
    fs::remove_file(&entry.path).map_err(|e| format!("delete clip: {e}"))?;
    let sidecar = meta_path_for(&entry.path);
    if sidecar.exists() {
        let _ = fs::remove_file(&sidecar);
    }
    Ok(())
}

static STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub struct Staged {
    pub staging_dir: PathBuf,
    pub list_path: PathBuf,
    pub audio_path: Option<PathBuf>,
}

/// Create a private staging folder under `<clips_dir>/.staging`. Same volume
/// as the clips folder, so the finished MP4 can be renamed into place.
pub fn create_staging(clips_dir: &Path) -> Result<PathBuf, String> {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let n = STAGE_COUNTER.fetch_add(1, Ordering::SeqCst);
    let staging_dir = clips_dir.join(".staging").join(format!("{millis}_{n}"));
    fs::create_dir_all(&staging_dir).map_err(|e| format!("create staging dir: {e}"))?;
    Ok(staging_dir)
}

/// Hardlink (or copy, as a fallback) the chosen segments into `staging_dir`
/// and write the concat list. Hardlinks keep the data alive after the ring
/// prunes its own filenames, so retention can resume immediately.
pub fn stage_into(staging_dir: &Path, segs: &[Segment]) -> Result<PathBuf, String> {
    if segs.is_empty() {
        return Err("no segments to save".into());
    }
    let mut list = String::new();
    for seg in segs {
        let dst = staging_dir.join(&seg.name);
        if !dst.exists() {
            if fs::hard_link(&seg.path, &dst).is_err() {
                fs::copy(&seg.path, &dst).map_err(|e| format!("stage {}: {e}", seg.name))?;
            }
        }
        let link_path = dst
            .to_string_lossy()
            .replace('\\', "/")
            .replace('\'', "'\\''");
        list.push_str(&format!("file '{link_path}'\n"));
    }
    let list_path = staging_dir.join("list.txt");
    fs::write(&list_path, list).map_err(|e| format!("write concat list: {e}"))?;
    Ok(list_path)
}

/// Stage segments and slice matching audio from the ring for a clip save.
pub fn stage_segments(
    clips_dir: &Path,
    segs: &[Segment],
    audio: Option<(&Arc<Mutex<AudioRing>>, i64, usize)>,
) -> Result<Staged, String> {
    if segs.is_empty() {
        return Err("no segments to save".into());
    }
    let staging_dir = create_staging(clips_dir)?;
    let result = (|| -> Result<Staged, String> {
        let list_path = stage_into(&staging_dir, segs)?;
        let mut audio_path = None;
        if let Some((ring, start_qpc, frames)) = audio {
            let p = staging_dir.join("audio.pcm");
            if write_clip_audio(ring, start_qpc, frames, &p) {
                audio_path = Some(p);
            }
        }
        Ok(Staged {
            staging_dir: staging_dir.clone(),
            list_path,
            audio_path,
        })
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(&staging_dir);
    }
    result
}

pub struct RemuxJob {
    pub ffmpeg: PathBuf,
    pub staging: Staged,
    pub duration: f64,
    pub clips_dir: PathBuf,
    pub base_name: String,
    pub kind: String,
    pub game: String,
    pub created: String,
    /// Optional worker (long-recording audio dumper) that must finish writing
    /// `audio.pcm` before remux.
    pub wait: Option<JoinHandle<()>>,
}

/// Copy the video streams of the staged TS segments, encode AAC audio when
/// present, write a faststart MP4, and move it into the clips folder next to
/// its metadata sidecar.
pub fn run_remux(job: RemuxJob) -> Result<ClipMeta, String> {
    let staging_dir = job.staging.staging_dir.clone();
    let res = run_remux_inner(job);
    let _ = fs::remove_dir_all(&staging_dir);
    res
}

fn run_remux_inner(job: RemuxJob) -> Result<ClipMeta, String> {
    if let Some(h) = job.wait {
        let _ = h.join();
    }
    let audio_path = job
        .staging
        .audio_path
        .clone()
        .filter(|p| fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false));
    let out_path = job.staging.staging_dir.join("out.mp4");

    let mut cmd = Command::new(&job.ffmpeg);
    cmd.creation_flags(NO_WINDOW);
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i"])
        .arg(&job.staging.list_path);
    if let Some(a) = &audio_path {
        cmd.args(["-f", "s16le", "-ar", "48000", "-ac", "2", "-i"]).arg(a);
    }
    cmd.args(["-map", "0:v:0"]);
    if audio_path.is_some() {
        cmd.args(["-map", "1:a:0"]);
    }
    cmd.args(["-c:v", "copy"]);
    if audio_path.is_some() {
        cmd.args(["-c:a", "aac", "-b:a", "160k", "-ar", "48000", "-ac", "2"]);
    }
    cmd.args(["-t", &format!("{:.3}", job.duration.max(0.1))]);
    cmd.args(["-movflags", "+faststart", "-metadata", &format!("title={}", job.base_name)])
        .arg(&out_path);

    let out = cmd.output().map_err(|e| format!("launch ffmpeg remux: {e}"))?;
    if !out.status.success() || !out_path.is_file() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = stderr
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.contains("consist of logical processors"))
            .collect();
        let tail = tail
            .iter()
            .rev()
            .take(5)
            .rev()
            .cloned()
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(format!(
            "ffmpeg remux failed ({}): {}",
            out.status.code().map(|c| c.to_string()).unwrap_or_else(|| "?".into()),
            tail
        ));
    }

    fs::create_dir_all(&job.clips_dir).map_err(|e| format!("create clips dir: {e}"))?;
    let final_path = unique_final_path(&job.clips_dir, &job.base_name);
    if fs::rename(&out_path, &final_path).is_err() {
        fs::copy(&out_path, &final_path).map_err(|e| format!("move clip into clips dir: {e}"))?;
    }
    let size_bytes = fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
    let file_name = final_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| format!("{}.mp4", job.base_name));

    let meta = ClipMeta {
        file_name,
        kind: job.kind,
        created: job.created,
        duration_secs: (job.duration * 100.0).round() / 100.0,
        game: job.game,
        size_bytes,
        width: OUTPUT_W,
        height: OUTPUT_H,
        fps: OUTPUT_FPS,
        has_audio: audio_path.is_some(),
    };
    let text = serde_json::to_string_pretty(&meta).map_err(|e| format!("serialize meta: {e}"))?;
    fs::write(meta_path_for(&final_path), text).map_err(|e| format!("write meta sidecar: {e}"))?;
    Ok(meta)
}

/// Approximate number of 48 kHz stereo frames for a duration in seconds.
pub fn audio_frames_for(duration: f64) -> usize {
    (duration * crate::audio::SAMPLE_RATE as f64).round().max(0.0) as usize
}
