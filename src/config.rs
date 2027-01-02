use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

use crate::clips::{validate_filename_format, DEFAULT_FILENAME_FORMAT};
use crate::platform::{self, Hotkey};

pub const CLIP_COUNT: usize = 3;
pub const MIN_CLIP_SECS: u32 = 5;
pub const MAX_CLIP_SECS: u32 = 300;
pub const MIN_KEEP_SECS: usize = 60;
pub const MAX_KEEP_SECS: usize = 300;

/// 30 Mbps CBR is the sharpness sweet spot for 1080p60 AMF captures; 20 Mbps
/// left fast motion visibly softer and 40 Mbps bought little for twice the disk.
pub const DEFAULT_BITRATE_MBPS: u32 = 30;
pub const MIN_BITRATE_MBPS: u32 = 10;
pub const MAX_BITRATE_MBPS: u32 = 60;

/// One quality tier in Settings; `bitrate_mbps` stays the value stored in the
/// config file so existing configs and the migration keep working.
pub struct QualityPreset {
    pub label: &'static str,
    pub mbps: u32,
    pub blurb: &'static str,
}

pub const QUALITY_PRESETS: [QualityPreset; 4] = [
    QualityPreset {
        label: "Low",
        mbps: 10,
        blurb: "Smallest files, good for light scenes",
    },
    QualityPreset {
        label: "Medium",
        mbps: 20,
        blurb: "Balanced size and clarity",
    },
    QualityPreset {
        label: "High",
        mbps: 30,
        blurb: "Sharp in fast motion (default)",
    },
    QualityPreset {
        label: "Ultra",
        mbps: 45,
        blurb: "Closest to lossless, largest files",
    },
];

/// Name of the matching tier, or "Custom" for a hand-edited bitrate that is
/// not one of the presets.
pub fn quality_name(bitrate_mbps: u32) -> &'static str {
    QUALITY_PRESETS
        .iter()
        .find(|p| p.mbps == bitrate_mbps)
        .map(|p| p.label)
        .unwrap_or("Custom")
}
/// Bumped whenever `normalize` must rewrite a value a previous release saved.
pub const CONFIG_VERSION: u32 = 1;

/// Missing `config_version` means the file predates versioning (0). The
/// container-level `#[serde(default)]` would otherwise fill in `Config::default()`
/// and make every old file look current.
fn legacy_config_version() -> u32 {
    0
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipSlot {
    pub duration_secs: u32,
    pub hotkey: String,
}

impl Default for ClipSlot {
    fn default() -> Self {
        Self {
            duration_secs: 15,
            hotkey: "F8".into(),
        }
    }
}

pub fn default_clip_slots() -> [ClipSlot; CLIP_COUNT] {
    [
        ClipSlot {
            duration_secs: 15,
            hotkey: "F8".into(),
        },
        ClipSlot {
            duration_secs: 30,
            hotkey: "F9".into(),
        },
        ClipSlot {
            duration_secs: 60,
            hotkey: "F10".into(),
        },
    ]
}

pub const DEFAULT_LONG_HOTKEY: &str = "Ctrl+Shift+R";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Schema version of the saved file; see `CONFIG_VERSION`.
    #[serde(default = "legacy_config_version")]
    pub config_version: u32,
    pub setup_complete: bool,
    pub clips_dir: String,
    pub monitor: u32,
    pub bitrate_mbps: u32,
    pub keep_segments: usize,
    pub ffmpeg_path: Option<String>,
    pub clips: [ClipSlot; CLIP_COUNT],
    pub long_hotkey: String,
    /// Saved-file name pattern; see `clips::FILENAME_TOKENS`.
    pub filename_format: String,
    /// Closing the window hides Starry in the tray instead of quitting.
    pub minimize_to_tray: bool,
    /// Launch Starry automatically when the user signs in.
    pub start_with_login: bool,
    /// Capture the default microphone and mix it with the system audio.
    pub record_mic: bool,
    /// Capture only the focused game's audio, windowed or fullscreen
    /// (per-process loopback), instead of every sound on the desktop. Falls
    /// back to desktop audio when no game is in focus or the game's audio
    /// cannot be isolated.
    pub game_audio_only: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            config_version: CONFIG_VERSION,
            setup_complete: false,
            clips_dir: default_clips_dir().to_string_lossy().to_string(),
            monitor: 0,
            bitrate_mbps: DEFAULT_BITRATE_MBPS,
            keep_segments: 75,
            ffmpeg_path: None,
            clips: default_clip_slots(),
            long_hotkey: DEFAULT_LONG_HOTKEY.into(),
            filename_format: DEFAULT_FILENAME_FORMAT.into(),
            minimize_to_tray: true,
            start_with_login: false,
            record_mic: true,
            game_audio_only: true,
        }
    }
}

#[cfg(windows)]
pub fn appdata_dir() -> PathBuf {
    match std::env::var_os("APPDATA") {
        Some(v) => PathBuf::from(v).join("Starry"),
        None => home_dir().join("AppData").join("Roaming").join("Starry"),
    }
}

#[cfg(target_os = "linux")]
pub fn appdata_dir() -> PathBuf {
    match std::env::var_os("XDG_CONFIG_HOME") {
        Some(v) if !v.is_empty() => PathBuf::from(v).join("starry"),
        _ => home_dir().join(".config").join("starry"),
    }
}

#[cfg(windows)]
pub fn local_dir() -> PathBuf {
    match std::env::var_os("LOCALAPPDATA") {
        Some(v) => PathBuf::from(v).join("Starry"),
        None => home_dir().join("AppData").join("Local").join("Starry"),
    }
}

#[cfg(target_os = "linux")]
pub fn local_dir() -> PathBuf {
    match std::env::var_os("XDG_DATA_HOME") {
        Some(v) if !v.is_empty() => PathBuf::from(v).join("starry"),
        _ => home_dir().join(".local").join("share").join("starry"),
    }
}

#[cfg(windows)]
fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(target_os = "linux")]
fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn default_clips_dir() -> PathBuf {
    home_dir().join("Videos").join("Starry Clips")
}

pub fn config_path() -> PathBuf {
    appdata_dir().join("config.json")
}

impl Config {
    pub fn load() -> Self {
        let path = config_path();
        let mut cfg: Self = match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
            Err(_) => Self::default(),
        };
        cfg.normalize();
        cfg
    }

    /// Hand-edited or old configs must not put the capture pipeline out of range.
    pub fn normalize(&mut self) {
        // v0 files carry the old default of 20 Mbps even when the user never
        // picked it, so lift that one value to the new 30 Mbps default once.
        // Any other saved choice (and anything re-saved at v1) is kept.
        if self.config_version < 1 && self.bitrate_mbps == 20 {
            self.bitrate_mbps = DEFAULT_BITRATE_MBPS;
        }
        if self.config_version < CONFIG_VERSION {
            self.config_version = CONFIG_VERSION;
        }
        self.bitrate_mbps = self
            .bitrate_mbps
            .clamp(MIN_BITRATE_MBPS, MAX_BITRATE_MBPS);
        let defaults = default_clip_slots();
        for (i, slot) in self.clips.iter_mut().enumerate() {
            slot.duration_secs = slot.duration_secs.clamp(MIN_CLIP_SECS, MAX_CLIP_SECS);
            // An empty hotkey is a deliberate "Not set" — keep it empty instead
            // of quietly binding the default key the user cleared. Only broken
            // non-empty chords fall back to the slot default.
            slot.hotkey = if slot.hotkey.trim().is_empty() {
                String::new()
            } else {
                platform::canonical_chord(&slot.hotkey)
                    .unwrap_or_else(|| defaults[i].hotkey.clone())
            };
        }
        self.long_hotkey = if self.long_hotkey.trim().is_empty() {
            String::new()
        } else {
            platform::canonical_chord(&self.long_hotkey)
                .unwrap_or_else(|| DEFAULT_LONG_HOTKEY.to_string())
        };
        self.filename_format = self.filename_format.trim().to_string();
        if validate_filename_format(&self.filename_format).is_err() {
            self.filename_format = DEFAULT_FILENAME_FORMAT.to_string();
        }

        // Duplicate chords resolve back to the slot default; if that is taken too, clear it
        // so the UI shows "not set" and the user can rebind instead of a silent dead key.
        // Empty ("Not set") entries neither claim a chord nor get replaced.
        let mut seen: HashSet<String> = HashSet::new();
        for i in 0..CLIP_COUNT {
            let current = self.clips[i].hotkey.clone();
            if current.is_empty() {
                continue;
            }
            if !seen.insert(current) {
                let d = defaults[i].hotkey.clone();
                if seen.insert(d.clone()) {
                    self.clips[i].hotkey = d;
                } else {
                    self.clips[i].hotkey.clear();
                }
            }
        }
        if !self.long_hotkey.is_empty() && !seen.insert(self.long_hotkey.clone()) {
            let d = DEFAULT_LONG_HOTKEY.to_string();
            if seen.insert(d.clone()) {
                self.long_hotkey = d;
            } else {
                self.long_hotkey.clear();
            }
        }

        // Every clip slot must have its full duration buffered on disk.
        let need = (self.max_clip_secs() as usize).min(MAX_KEEP_SECS);
        self.keep_segments = self.keep_segments.clamp(MIN_KEEP_SECS, MAX_KEEP_SECS).max(need);
        if self.clips_dir.trim().is_empty() {
            self.clips_dir = default_clips_dir().to_string_lossy().to_string();
        }
    }

    pub fn max_clip_secs(&self) -> u32 {
        self.clips
            .iter()
            .map(|c| c.duration_secs)
            .max()
            .unwrap_or(60)
            .clamp(MIN_CLIP_SECS, MAX_CLIP_SECS)
    }

    /// Audio ring length: longest clip plus headroom for the video/audio clock
    /// difference, kept between 30 s and 315 s.
    pub fn ring_seconds(&self) -> u64 {
        ((self.max_clip_secs() as u64) + 10).clamp(30, 315)
    }

    /// Hotkey action → chord pair for all rebindable actions, in id order.
    pub fn hotkey_pairs(&self) -> Vec<(Hotkey, String)> {
        let mut out: Vec<(Hotkey, String)> = self
            .clips
            .iter()
            .enumerate()
            .map(|(i, s)| (Hotkey::Clip(i), s.hotkey.clone()))
            .collect();
        out.push((Hotkey::ToggleLong, self.long_hotkey.clone()));
        out
    }

    /// First chord that appears on more than one action, if any. Unset
    /// (empty) actions never collide with each other.
    pub fn duplicate_hotkey(&self) -> Option<String> {
        let mut seen: HashSet<String> = HashSet::new();
        for (_, chord) in self.hotkey_pairs() {
            let key = chord.trim().to_ascii_lowercase();
            if key.is_empty() {
                continue;
            }
            if !seen.insert(key) {
                return Some(chord);
            }
        }
        None
    }

    pub fn save(&self) -> Result<(), String> {
        let path = config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create config dir: {e}"))?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| format!("serialize config: {e}"))?;
        fs::write(&path, text).map_err(|e| format!("write config: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_keeps_unset_hotkeys_empty() {
        let mut cfg = Config::default();
        cfg.clips[0].hotkey = "  ".into();
        cfg.clips[1].hotkey = String::new();
        cfg.long_hotkey = String::new();
        cfg.normalize();
        assert_eq!(cfg.clips[0].hotkey, "");
        assert_eq!(cfg.clips[1].hotkey, "");
        assert_eq!(cfg.long_hotkey, "");
        assert_eq!(cfg.clips[2].hotkey, "F10");
    }

    #[test]
    fn duplicate_hotkey_ignores_unset_actions() {
        let mut cfg = Config::default();
        cfg.clips[0].hotkey = String::new();
        cfg.clips[1].hotkey = String::new();
        cfg.long_hotkey = String::new();
        assert_eq!(cfg.duplicate_hotkey(), None);
        cfg.long_hotkey = "Ctrl+Shift+R".into();
        cfg.clips[2].hotkey = "ctrl+shift+r".into();
        // The second action in pair order is the duplicate that gets reported.
        assert_eq!(cfg.duplicate_hotkey().as_deref(), Some("Ctrl+Shift+R"));
    }

    #[test]
    fn normalize_resolves_duplicate_to_default_or_clears() {
        let mut cfg = Config::default();
        cfg.clips[0].hotkey = "F9".into(); // collides with slot 1
        cfg.normalize();
        // Slot 0 keeps F9 (first claim); slot 1 falls back to its default F9
        // which is taken, so it clears instead of staying a dead duplicate.
        assert_eq!(cfg.clips[0].hotkey, "F9");
        assert_eq!(cfg.clips[1].hotkey, "");
        assert_eq!(cfg.clips[2].hotkey, "F10");
        assert_eq!(cfg.duplicate_hotkey(), None);
        assert_eq!(cfg.long_hotkey, "Ctrl+Shift+R");
    }

    #[test]
    fn normalize_canonicalizes_valid_chords() {
        let mut cfg = Config::default();
        cfg.clips[0].hotkey = "ctrl+alt+k".into();
        cfg.normalize();
        assert_eq!(cfg.clips[0].hotkey, "Ctrl+Alt+K");
    }

    #[test]
    fn default_config_uses_30_mbps_at_current_version() {
        let cfg = Config::default();
        assert_eq!(cfg.bitrate_mbps, 30);
        assert_eq!(cfg.config_version, CONFIG_VERSION);
    }

    #[test]
    fn legacy_config_without_version_lifts_old_20_default() {
        let mut cfg: Config = serde_json::from_str(r#"{"bitrate_mbps": 20}"#).unwrap();
        assert_eq!(cfg.config_version, 0);
        cfg.normalize();
        assert_eq!(cfg.bitrate_mbps, 30);
        assert_eq!(cfg.config_version, 1);
    }

    #[test]
    fn legacy_config_keeps_other_chosen_bitrate() {
        let mut cfg: Config = serde_json::from_str(r#"{"bitrate_mbps": 45}"#).unwrap();
        cfg.normalize();
        assert_eq!(cfg.bitrate_mbps, 45);
        assert_eq!(cfg.config_version, 1);
    }

    #[test]
    fn versioned_config_keeps_manual_20() {
        let mut cfg: Config = serde_json::from_str(r#"{"config_version": 1, "bitrate_mbps": 20}"#).unwrap();
        cfg.normalize();
        assert_eq!(cfg.bitrate_mbps, 20);
    }

    #[test]
    fn quality_presets_are_ordered_and_in_range() {
        let mut prev = 0;
        for p in QUALITY_PRESETS.iter() {
            assert!(p.mbps > prev);
            assert!(p.mbps >= MIN_BITRATE_MBPS && p.mbps <= MAX_BITRATE_MBPS);
            assert_eq!(quality_name(p.mbps), p.label);
            prev = p.mbps;
        }
        assert!(QUALITY_PRESETS.iter().any(|p| p.mbps == DEFAULT_BITRATE_MBPS));
        assert_eq!(quality_name(25), "Custom");
    }

    #[test]
    fn normalize_clamps_bitrate_to_10_through_60() {
        let mut low = Config::default();
        low.bitrate_mbps = 1;
        low.normalize();
        assert_eq!(low.bitrate_mbps, MIN_BITRATE_MBPS);
        let mut high = Config::default();
        high.bitrate_mbps = 999;
        high.normalize();
        assert_eq!(high.bitrate_mbps, MAX_BITRATE_MBPS);
    }
}
