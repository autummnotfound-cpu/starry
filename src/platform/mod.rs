//! Platform layer. Everything OS-specific lives behind this module:
//! hotkeys, tray, audio/capture glue, metrics, shell helpers, paths for tools.
//! The Windows and Linux backends export the same names so the rest of the
//! app stays free of `cfg` noise.

use std::process::ChildStdin;
use std::sync::mpsc::Sender;
use std::sync::Arc;

/// Repaint callback handed to background threads (hotkey listener, tray) so a
/// key press or tray click redraws the UI immediately instead of waiting for
/// the idle repaint cadence.
pub type WakeFn = Arc<dyn Fn() + Send + Sync>;

/// Release edition name shown in the title bar, welcome screen, About card
/// and selftest banner. The Windows build ships as Star Edition and the Linux
/// build as Jeremy Version.
pub const EDITION_NAME: &str = if cfg!(windows) {
    "Star Edition"
} else {
    "Jeremy Version"
};

/// Frame source pumped into FFmpeg's stdin (Wayland portal capture). Workers
/// start on `attach` and stop on `stop`, which must run once the ffmpeg child
/// has exited or been killed.
pub trait FrameFeeder: Send {
    /// Start the worker that feeds `stdin`. Fails when the worker thread
    /// cannot be spawned so the caller can tear the child down cleanly.
    fn attach(&mut self, stdin: ChildStdin) -> Result<(), String>;
    fn stop(&mut self);
}

/// FFmpeg input arguments plus an optional feeder for frames that arrive over
/// a portal PipeWire stream instead of a device grab. `None` on Windows and
/// on Linux X11, where FFmpeg opens the capture device itself.
pub struct CaptureInput {
    pub args: Vec<String>,
    pub feeder: Option<Box<dyn FrameFeeder>>,
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod linux_wayland;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

// ---------------------------------------------------------------- chords
// Chord parsing and formatting is shared. A chord's `key` id is an abstract
// code (letters = ASCII uppercase, F1–F24 = 0x70.., named keys below); each
// backend maps it to its own native key code (virtual-key on Windows, X11
// keysym on Linux). The old field name `vk` is kept so saved configs and the
// UI key-capture path stay unchanged.

/// Named keys a chord may end with, with their stable key id.
pub const KEY_TABLE: &[(&str, u32)] = &[
    ("PRINTSCREEN", 0x2C),
    ("INSERT", 0x2D),
    ("DELETE", 0x2E),
    ("HOME", 0x24),
    ("END", 0x23),
    ("PAGEUP", 0x21),
    ("PAGEDOWN", 0x22),
    ("PAUSE", 0x13),
    ("SCROLLLOCK", 0x91),
    ("SPACE", 0x20),
    ("TAB", 0x09),
    ("BACKSPACE", 0x08),
    ("ENTER", 0x0D),
    ("UP", 0x26),
    ("DOWN", 0x28),
    ("LEFT", 0x25),
    ("RIGHT", 0x27),
    ("NUMLOCK", 0x90),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    pub vk: u32,
}

impl Chord {
    pub fn has_modifier(&self) -> bool {
        self.ctrl || self.alt || self.shift || self.win
    }

    pub fn is_function_key(&self) -> bool {
        (0x70..=0x87).contains(&self.vk)
    }
}

pub fn key_id_from_name(name: &str) -> Option<u32> {
    let up = name.trim().to_ascii_uppercase();
    if up.len() == 1 {
        let b = up.as_bytes()[0];
        if b.is_ascii_uppercase() || b.is_ascii_digit() {
            return Some(b as u32);
        }
    }
    if let Some(rest) = up.strip_prefix('F') {
        if let Ok(n) = rest.parse::<u32>() {
            if (1..=24).contains(&n) {
                return Some(0x70 + n - 1);
            }
        }
    }
    KEY_TABLE
        .iter()
        .find(|(n, _)| *n == up)
        .map(|(_, id)| *id)
}

pub fn key_name_from_id(id: u32) -> String {
    if (0x70..=0x87).contains(&id) {
        return format!("F{}", id - 0x70 + 1);
    }
    if (b'A' as u32..=b'Z' as u32).contains(&id) {
        return ((id as u8) as char).to_string();
    }
    if (b'0' as u32..=b'9' as u32).contains(&id) {
        return ((id as u8) as char).to_string();
    }
    for (name, code) in KEY_TABLE {
        if *code == id {
            return match *name {
                "PRINTSCREEN" => "PrintScreen".into(),
                "INSERT" => "Insert".into(),
                "DELETE" => "Delete".into(),
                "HOME" => "Home".into(),
                "END" => "End".into(),
                "PAGEUP" => "PageUp".into(),
                "PAGEDOWN" => "PageDown".into(),
                "PAUSE" => "Pause".into(),
                "SCROLLLOCK" => "ScrollLock".into(),
                "SPACE" => "Space".into(),
                "TAB" => "Tab".into(),
                "BACKSPACE" => "Backspace".into(),
                "ENTER" => "Enter".into(),
                "UP" => "Up".into(),
                "DOWN" => "Down".into(),
                "LEFT" => "Left".into(),
                "RIGHT" => "Right".into(),
                "NUMLOCK" => "NumLock".into(),
                other => other.to_string(),
            };
        }
    }
    format!("KEY{id:02X}")
}

/// Canonical spelling of the Super/Windows modifier in chord strings.
#[cfg(windows)]
pub const SUPER_LABEL: &str = "Win";
#[cfg(target_os = "linux")]
pub const SUPER_LABEL: &str = "Super";

/// Parse `[Ctrl+][Alt+][Shift+][Win/Super+]KEY`. Modifiers may come in any
/// order; the key must be the last token. A chord without any modifier is
/// accepted only for F1–F24 so ordinary typing never gets swallowed
/// system-wide.
pub fn parse_chord(text: &str) -> Result<Chord, String> {
    let raw = text.trim();
    if raw.is_empty() {
        return Err("Press a key".into());
    }
    let parts: Vec<&str> = raw.split('+').map(|p| p.trim()).collect();
    if parts.iter().any(|p| p.is_empty()) {
        return Err("Press a key".into());
    }
    let Some((key_part, mod_parts)) = parts.split_last() else {
        return Err("Press a key".into());
    };
    let mut chord = Chord {
        ctrl: false,
        alt: false,
        shift: false,
        win: false,
        vk: 0,
    };
    for m in mod_parts {
        match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => chord.ctrl = true,
            "alt" => chord.alt = true,
            "shift" => chord.shift = true,
            "win" | "windows" | "super" | "meta" => chord.win = true,
            _ => return Err(format!("Unknown modifier \"{m}\"")),
        }
    }
    let id = key_id_from_name(key_part).ok_or_else(|| format!("Unknown key \"{key_part}\""))?;
    chord.vk = id;
    if !chord.has_modifier() && !chord.is_function_key() {
        return Err("Add Ctrl, Alt, or Shift (or use F1–F24)".into());
    }
    Ok(chord)
}

pub fn format_chord(c: &Chord) -> String {
    let mut out = String::new();
    if c.ctrl {
        out.push_str("Ctrl+");
    }
    if c.alt {
        out.push_str("Alt+");
    }
    if c.shift {
        out.push_str("Shift+");
    }
    if c.win {
        out.push_str(SUPER_LABEL);
        out.push('+');
    }
    out.push_str(&key_name_from_id(c.vk));
    out
}

/// Canonical spelling of a chord, or None if it does not parse.
pub fn canonical_chord(text: &str) -> Option<String> {
    parse_chord(text).ok().map(|c| format_chord(&c))
}

pub fn validate_chord(text: &str) -> Result<(), String> {
    parse_chord(text).map(|_| ())
}

/// Build a canonical chord string from raw parts (used by the key-capture UI).
pub fn chord_from_parts(
    ctrl: bool,
    alt: bool,
    shift: bool,
    win: bool,
    key: &str,
) -> Result<String, String> {
    let id = key_id_from_name(key).ok_or_else(|| "Unsupported key".to_string())?;
    let chord = Chord {
        ctrl,
        alt,
        shift,
        win,
        vk: id,
    };
    if !chord.has_modifier() && !chord.is_function_key() {
        return Err("Add Ctrl, Alt, or Shift (or use F1–F24)".into());
    }
    Ok(format_chord(&chord))
}

// ---------------------------------------------------------------- hotkeys

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hotkey {
    Clip(usize),
    ToggleLong,
}

impl Hotkey {
    pub const COUNT: usize = 4;

    /// Windows RegisterHotKey id; Linux grabs map through `index` instead.
    #[cfg(windows)]
    pub fn id(self) -> i32 {
        self.index() as i32 + 1
    }

    pub fn index(self) -> usize {
        match self {
            Hotkey::Clip(i) => i.min(2),
            Hotkey::ToggleLong => 3,
        }
    }

    #[cfg(windows)]
    pub fn from_id(id: i32) -> Option<Hotkey> {
        match id {
            1 => Some(Hotkey::Clip(0)),
            2 => Some(Hotkey::Clip(1)),
            3 => Some(Hotkey::Clip(2)),
            4 => Some(Hotkey::ToggleLong),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyState {
    Pending,
    Active,
    Failed,
    Paused,
}

#[derive(Clone, Debug)]
pub struct HotkeyStatus {
    pub ready: bool,
    pub suspended: bool,
    /// One state per `Hotkey::COUNT` action.
    pub state: [HotkeyState; Hotkey::COUNT],
}

impl Default for HotkeyStatus {
    fn default() -> Self {
        Self {
            ready: false,
            suspended: false,
            state: [HotkeyState::Pending; Hotkey::COUNT],
        }
    }
}

impl HotkeyStatus {
    pub fn failed_count(&self) -> usize {
        self.state
            .iter()
            .filter(|s| **s == HotkeyState::Failed)
            .count()
    }

    pub fn state_of(&self, hk: Hotkey) -> HotkeyState {
        self.state[hk.index()]
    }
}

pub enum HotkeyCmd {
    /// Replace all bindings. Values are chord strings; invalid ones report Failed.
    Bind(Vec<(Hotkey, String)>),
    /// Unregister everything while the user is capturing a new chord.
    Suspend,
    /// Re-register the current bindings.
    Resume,
    Shutdown,
}

// ---------------------------------------------------------------- tray contract

/// Menu/tooltip state the tray shows. The app rewrites it through `TrayCmd::Info`.
#[derive(Clone, Debug, PartialEq)]
pub struct TrayInfo {
    /// One label per clip slot, e.g. "Save 15 s clip (F8)".
    pub clip_labels: [String; 3],
    /// Label for the long-recording entry, e.g. "Start long recording (Ctrl+Shift+R)".
    pub record_label: String,
    pub capturing: bool,
    pub tooltip: String,
}

impl Default for TrayInfo {
    fn default() -> Self {
        Self {
            clip_labels: [
                "Save 15 s clip".into(),
                "Save 30 s clip".into(),
                "Save 60 s clip".into(),
            ],
            record_label: "Start long recording".into(),
            capturing: false,
            tooltip: "Starry — 1080p60 instant replay".into(),
        }
    }
}

/// Events the tray sends up to the app.
#[allow(dead_code)] // never constructed on Linux (no tray)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    Show,
    SaveClip(usize),
    ToggleLong,
    Quit,
}

/// App-to-tray commands. Linux keeps `tx` unused (no tray); senders stay valid.
#[allow(dead_code)] // payload fields are only read by the Windows tray thread
pub enum TrayCmd {
    Info(TrayInfo),
    /// Show a tray balloon / notification.
    Notify(String, String),
    Shutdown,
}

pub type TraySender = Sender<TrayCmd>;

/// Minimal handle to a tray icon. Dropping it removes the icon and joins the thread.
pub struct TrayHandle {
    pub tx: TraySender,
    /// Wakes the tray thread after a command is queued (PostMessage on Windows).
    wake: Option<Box<dyn Fn() + Send + Sync>>,
    /// Posts the final wake and joins the tray thread. Runs once on shutdown/drop.
    quit: Option<Box<dyn FnOnce() + Send>>,
}

#[allow(dead_code)] // `new` is only called by the Windows tray thread
impl TrayHandle {
    pub fn new(
        tx: TraySender,
        wake: impl Fn() + Send + Sync + 'static,
        quit: impl FnOnce() + Send + 'static,
    ) -> Self {
        Self {
            tx,
            wake: Some(Box::new(wake)),
            quit: Some(Box::new(quit)),
        }
    }

    pub fn send(&self, cmd: TrayCmd) {
        let _ = self.tx.send(cmd);
        if let Some(wake) = &self.wake {
            wake();
        }
    }

    fn finish(&mut self) {
        let _ = self.tx.send(TrayCmd::Shutdown);
        if let Some(wake) = &self.wake {
            wake();
        }
        if let Some(quit) = self.quit.take() {
            quit();
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.finish();
    }
}

// ---------------------------------------------------------------- icon art

/// The Starry mark as straight-alpha RGBA pixels (`size` × `size`).
/// A rounded gradient tile with a white four-point star and two small
/// companions. Shared by the window icon, the tray icon and generated icons.
pub fn star_icon_rgba(size: u32) -> Vec<u8> {
    let n = size.max(8) as usize;
    let f = n as f32;
    let mut out = vec![0u8; n * n * 4];
    let ss = 3usize;

    let star = |x: f32, y: f32, cx: f32, cy: f32, r: f32, rot: f32| -> f32 {
        let (s, c) = rot.sin_cos();
        let dx = x - cx * f;
        let dy = y - cy * f;
        let u = (dx * c + dy * s).abs() / (r * f);
        let v = (-dx * s + dy * c).abs() / (r * f);
        if u.sqrt() + v.sqrt() <= 1.0 {
            1.0
        } else {
            0.0
        }
    };

    for py in 0..n {
        for px in 0..n {
            let mut acc = [0f32; 4];
            for sy in 0..ss {
                for sx in 0..ss {
                    let x = px as f32 + (sx as f32 + 0.5) / ss as f32;
                    let y = py as f32 + (sy as f32 + 0.5) / ss as f32;
                    let half = f * 0.5;
                    let rad = f * 0.235;
                    let dx = (x - half).abs() - (half - rad);
                    let dy = (y - half).abs() - (half - rad);
                    let dist = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt()
                        + dx.max(dy).min(0.0)
                        - rad;
                    if dist > 0.0 {
                        continue;
                    }
                    // Diagonal gradient: electric blue (top-left) to violet (bottom-right).
                    let t = ((x + y) / (2.0 * f)).clamp(0.0, 1.0);
                    let mut c = [
                        58.0 + (132.0 - 58.0) * t,
                        96.0 + (88.0 - 96.0) * t,
                        250.0 + (242.0 - 250.0) * t,
                        1.0,
                    ];
                    // Soft highlight in the upper-left corner.
                    let hl = (1.0
                        - ((x - 0.30 * f).powi(2) + (y - 0.24 * f).powi(2)).sqrt() / (0.72 * f))
                        .clamp(0.0, 1.0);
                    c[0] += 40.0 * hl;
                    c[1] += 44.0 * hl;
                    c[2] += 52.0 * hl;
                    let mut s = star(x, y, 0.50, 0.495, 0.305, 0.14);
                    s = s.max(star(x, y, 0.745, 0.265, 0.085, 0.30));
                    s = s.max(star(x, y, 0.265, 0.745, 0.060, 0.30));
                    if s > 0.0 {
                        let k = s * 0.97;
                        c[0] += (255.0 - c[0]) * k;
                        c[1] += (255.0 - c[1]) * k;
                        c[2] += (255.0 - c[2]) * k;
                    }
                    acc[0] += c[0];
                    acc[1] += c[1];
                    acc[2] += c[2];
                    acc[3] += c[3];
                }
            }
            let inv = 1.0 / (ss * ss) as f32;
            let a = acc[3] * inv;
            let i = (py * n + px) * 4;
            if a > 0.0 {
                out[i] = (acc[0] * inv / a).clamp(0.0, 255.0) as u8;
                out[i + 1] = (acc[1] * inv / a).clamp(0.0, 255.0) as u8;
                out[i + 2] = (acc[2] * inv / a).clamp(0.0, 255.0) as u8;
                out[i + 3] = (a * 255.0).clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}
