use chrono::{Local, SecondsFormat};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::audio::{write_clip_audio, AudioRing};
use crate::capture::{Segment, OUTPUT_FPS, OUTPUT_H, OUTPUT_W};
use crate::platform;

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

/// Default naming pattern: `<Game>_<date>_<time>_<kind>` (e.g. `Valorant_2026-12-31_21-14-08_clip15`).
pub const DEFAULT_FILENAME_FORMAT: &str = "{game}_{date}_{time}_{kind}";

/// Tokens accepted in a file name format, in the order shown in the UI.
pub const FILENAME_TOKENS: [&str; 5] = ["{game}", "{date}", "{time}", "{timestamp}", "{kind}"];

/// Leaves room for a `_999.mp4.meta.json` suffix inside Windows' 255-character name limit.
const MAX_BASE_NAME_CHARS: usize = 120;

const RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Kind labels are internal (`clip15`, `recording`), but never let one put a path
/// separator or reserved character into a file name.
fn sanitize_kind(raw: &str) -> String {
    let out: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    if out.is_empty() {
        "clip".into()
    } else {
        out
    }
}

fn expand_filename_pattern(
    pattern: &str,
    game: &str,
    kind: &str,
    at: &chrono::DateTime<Local>,
) -> String {
    let game = sanitize_game(game);
    let kind = sanitize_kind(kind);
    let date = at.format("%Y-%m-%d").to_string();
    let time = at.format("%H-%M-%S").to_string();
    let mut out = String::with_capacity(pattern.len() + 40);
    let mut rest = pattern;
    while let Some(pos) = rest.find('{') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        let Some(close) = tail.find('}') else {
            out.push_str(tail);
            rest = "";
            break;
        };
        match &tail[..=close] {
            "{game}" => out.push_str(&game),
            "{date}" => out.push_str(&date),
            "{time}" => out.push_str(&time),
            "{timestamp}" => {
                out.push_str(&date);
                out.push('_');
                out.push_str(&time);
            }
            "{kind}" => out.push_str(&kind),
            other => out.push_str(other),
        }
        rest = &tail[close + 1..];
    }
    out.push_str(rest);
    out
}

/// Rules Windows applies to a file name that a pattern alone cannot guarantee:
/// length, trailing dots/spaces (silently stripped by the filesystem), reserved
/// device names, and emptiness.
fn validate_base_name(base: &str) -> Result<(), String> {
    if base.is_empty() {
        return Err("File name is empty.".into());
    }
    if base.chars().count() > MAX_BASE_NAME_CHARS {
        return Err(format!(
            "File name is too long ({} characters, limit {MAX_BASE_NAME_CHARS}).",
            base.chars().count()
        ));
    }
    if base.ends_with('.') || base.ends_with(' ') {
        return Err("File name cannot end with a dot or a space.".into());
    }
    let stem = base.split('.').next().unwrap_or(base).trim().to_ascii_uppercase();
    if RESERVED_NAMES.contains(&stem.as_str()) {
        return Err(format!("'{stem}' is a reserved Windows device name."));
    }
    Ok(())
}

/// Check a filename pattern before it can reach the disk. The message is shown
/// verbatim next to the field in Settings and the setup wizard.
pub fn validate_filename_format(pattern: &str) -> Result<(), String> {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return Err("File name format cannot be empty.".into());
    }
    if pattern.chars().count() > MAX_BASE_NAME_CHARS {
        return Err(format!("Keep the format under {MAX_BASE_NAME_CHARS} characters."));
    }
    let mut rest = pattern;
    while let Some(pos) = rest.find(['{', '}']) {
        let tail = &rest[pos..];
        let ch = tail.chars().next().unwrap_or('}');
        if ch == '}' {
            return Err("Unmatched '}' — tokens look like {game} or {date}.".into());
        }
        let Some(close) = tail.find('}') else {
            return Err("Unclosed '{' — tokens look like {game} or {date}.".into());
        };
        let token = &tail[..=close];
        if !FILENAME_TOKENS.contains(&token) {
            return Err(format!(
                "Unknown token {token}. Use {{game}}, {{date}}, {{time}}, {{timestamp}} or {{kind}}."
            ));
        }
        rest = &tail[close + 1..];
    }
    for ch in pattern.chars() {
        if ch.is_control() || matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            return Err(format!("'{ch}' cannot be used in a Windows file name."));
        }
    }
    let sample_at = Local::now();
    for kind in ["clip15", "recording"] {
        let sample = expand_filename_pattern(pattern, "Desktop", kind, &sample_at);
        validate_base_name(&sample)?;
    }
    Ok(())
}

/// Expand a pattern into the base name used for the MP4 (no extension, no folder).
/// An invalid pattern never reaches the disk: it falls back to the default here
/// as well as in `Config::normalize`.
pub fn format_base_name(
    pattern: &str,
    game: &str,
    kind: &str,
    at: chrono::DateTime<Local>,
) -> String {
    let chosen = if validate_filename_format(pattern).is_ok() {
        pattern.trim()
    } else {
        DEFAULT_FILENAME_FORMAT
    };
    let expanded = expand_filename_pattern(chosen, game, kind, &at);
    let trimmed = expanded.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        expand_filename_pattern(DEFAULT_FILENAME_FORMAT, game, kind, &at)
    } else {
        trimmed.to_string()
    }
}

/// Base name for a save happening right now, using the user's configured pattern.
pub fn base_name_for(pattern: &str, game: &str, kind: &str) -> String {
    format_base_name(pattern, game, kind, Local::now())
}

/// Default-pattern base name. Kept for the self-test and previews that want the
/// stock shape regardless of config.
pub fn build_base_name(game: &str, kind: &str) -> String {
    base_name_for(DEFAULT_FILENAME_FORMAT, game, kind)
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
    platform::hide_console(&mut cmd);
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

/// Landscape thumbnail used by the library and the Home "Recent captures" strip.
pub const THUMB_W: u32 = 256;
pub const THUMB_H: u32 = 144;

/// Decode one frame of `mp4` into raw RGBA (`width` × `height`), letterboxed on
/// the dark panel colour. Returns None when FFmpeg cannot read a frame — the UI
/// then keeps its kind badge. `seek` is tried first; a zero seek is the fallback
/// for clips shorter than the requested offset.
pub fn thumbnail_rgba(
    ffmpeg: &Path,
    mp4: &Path,
    width: u32,
    height: u32,
    seek: f64,
) -> Option<Vec<u8>> {
    let expected = (width as usize) * (height as usize) * 4;
    let mut seeks = vec![seek];
    if seek > 0.0 {
        seeks.push(0.0);
    }
    for ss in seeks {
        let mut cmd = Command::new(ffmpeg);
        platform::hide_console(&mut cmd);
        cmd.args(["-hide_banner", "-loglevel", "error"]);
        if ss > 0.0 {
            cmd.args(["-ss", &format!("{ss:.3}")]);
        }
        cmd.args(["-i"])
            .arg(mp4)
            .args(["-frames:v", "1"])
            .args([
                "-vf",
                &format!(
                    "scale={width}:{height}:force_original_aspect_ratio=decrease:flags=fast_bilinear,\
pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color=0x0b1020,format=rgba"
                ),
            ])
            .args(["-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let Ok(out) = cmd.output() else {
            continue;
        };
        if out.status.success() && out.stdout.len() == expected {
            return Some(out.stdout);
        }
    }
    None
}

/// Approximate number of 48 kHz stereo frames for a duration in seconds.
pub fn audio_frames_for(duration: f64) -> usize {
    (duration * crate::audio::SAMPLE_RATE as f64).round().max(0.0) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn fixed() -> chrono::DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 12, 31, 21, 14, 8)
            .single()
            .expect("fixed local time")
    }

    #[test]
    fn default_pattern_matches_stock_name() {
        let base = format_base_name(DEFAULT_FILENAME_FORMAT, "Valorant", "clip15", fixed());
        assert_eq!(base, "Valorant_2026-12-31_21-14-08_clip15");
    }

    #[test]
    fn tokens_expand_individually() {
        let at = fixed();
        assert_eq!(format_base_name("{game}", "Tom Clancy's: Siege?", "clip15", at), "Tom-Clancy-s-Siege");
        assert_eq!(format_base_name("{date}", "Valorant", "clip15", at), "2026-12-31");
        assert_eq!(format_base_name("{time}", "Valorant", "clip15", at), "21-14-08");
        assert_eq!(format_base_name("{timestamp}", "Valorant", "clip15", at), "2026-12-31_21-14-08");
        assert_eq!(format_base_name("{kind}", "Valorant", "recording", at), "recording");
        assert_eq!(format_base_name("Clips-{date}-{game}-{kind}", "Apex Legends", "clip60", at), "Clips-2026-12-31-Apex-Legends-clip60");
        assert_eq!(format_base_name("  {game}-{kind}  ", "Valorant", "clip15", at), "Valorant-clip15");
        assert_eq!(format_base_name("{game}", "Valorant", "clip15", at), "Valorant");
    }

    #[test]
    fn invalid_patterns_are_rejected_with_reasons() {
        for bad in [
            "",
            "   ",
            "{game}_{foo}",
            "{game",
            "game}",
            "a/b_{kind}",
            "a:b_{kind}",
            "clip_{kind}.",
            "CON",
        ] {
            assert!(validate_filename_format(bad).is_err(), "expected rejection for {bad:?}");
        }
        // {game} alone is fine once the expanded name is nonempty: it starts as "Desktop".
        assert!(validate_filename_format("{game}").is_ok());
        // A plain literal without tokens is allowed too (e.g. "myclip").
        assert!(validate_filename_format("myclip").is_ok());
        assert_eq!(format_base_name("myclip", "Valorant", "clip15", fixed()), "myclip");
        // A valid pattern with surrounding whitespace is accepted and trimmed at save time.
        assert!(validate_filename_format("  {game}_{kind}  ").is_ok());
    }

    #[test]
    fn formats_that_expand_to_empty_or_reserved_are_rejected() {
        // A literal dot at the end is stripped by Windows, so reject it.
        assert!(validate_filename_format("{kind}.").is_err());
        // Too many tokens run past the limit.
        let long = "{timestamp}_".repeat(12);
        assert!(validate_filename_format(&long).is_err());
        // A reserved stem in front of a token is still reserved only when the whole stem matches.
        assert!(validate_filename_format("CON_{kind}").is_ok());
    }

    #[test]
    fn bad_patterns_fall_back_to_default_for_real_saves() {
        let at = fixed();
        assert_eq!(
            format_base_name("{nope}", "Valorant", "clip15", at),
            "Valorant_2026-12-31_21-14-08_clip15"
        );
        let now_name = base_name_for("{game}-{kind}", "Valorant", "clip15");
        assert!(now_name.starts_with("Valorant-clip15"));
    }

    #[test]
    fn default_constant_is_valid() {
        assert!(validate_filename_format(DEFAULT_FILENAME_FORMAT).is_ok());
    }
}
