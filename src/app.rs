use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontData, FontFamily, FontId, Frame, Margin, RichText,
    Stroke, TextureHandle, Vec2,
};

use crate::audio::{AudioService, AudioStatus};
use crate::capture::{spawn_probe, Capture, ProbeState, Segment};
use crate::clips::{
    audio_frames_for, base_name_for, create_staging, delete_clip, format_base_name,
    format_duration, format_size, kind_label, kind_secs, now_iso, scan_library, stage_into,
    stage_segments, thumbnail_rgba, validate_filename_format, ClipEntry, ClipMeta, RemuxJob,
    Staged, DEFAULT_FILENAME_FORMAT, THUMB_H, THUMB_W,
};
use crate::config::{
    default_clips_dir, local_dir, ClipSlot, Config, CLIP_COUNT, MAX_CLIP_SECS, MIN_CLIP_SECS,
};
use crate::platform::{
    self, chord_from_parts, find_ffmpeg, foreground_game_label, hide_console, monitor_count,
    open_folder, open_url, open_with_default, show_in_folder, spawn_hotkey_thread, spawn_tray,
    trim_working_set, validate_chord, Hotkey, HotkeyCmd, HotkeyHandle, HotkeyState, HotkeyStatus,
    Metrics, ResourceSampler, TrayCmd, TrayEvent, TrayHandle, TrayInfo,
};
use crate::recording::AudioDumper;

const REPO_URL: &str = "https://github.com/autummnotfound-cpu/starry";

// ------------------------------------------------------------------ palette

const BG: Color32 = Color32::from_rgb(6, 9, 20);
const PANEL: Color32 = Color32::from_rgb(11, 16, 33);
const CARD: Color32 = Color32::from_rgb(16, 23, 45);
const CARD_HI: Color32 = Color32::from_rgb(23, 33, 64);
const BORDER: Color32 = Color32::from_rgb(33, 46, 82);
const BORDER_SOFT: Color32 = Color32::from_rgb(25, 35, 64);
const TEXT: Color32 = Color32::from_rgb(234, 240, 255);
const MUTED: Color32 = Color32::from_rgb(138, 153, 194);
const DIM: Color32 = Color32::from_rgb(96, 110, 148);
const ACCENT: Color32 = Color32::from_rgb(99, 140, 255);
const ACCENT_DIM: Color32 = Color32::from_rgb(62, 100, 226);
const VIOLET: Color32 = Color32::from_rgb(167, 139, 250);
const TEAL: Color32 = Color32::from_rgb(45, 212, 191);
const GREEN: Color32 = Color32::from_rgb(52, 211, 153);
const RED: Color32 = Color32::from_rgb(248, 113, 113);
const AMBER: Color32 = Color32::from_rgb(251, 191, 36);

const TILE_15: Color32 = Color32::from_rgb(45, 96, 226);
const TILE_30: Color32 = Color32::from_rgb(98, 72, 222);
const TILE_60: Color32 = Color32::from_rgb(20, 124, 148);

// ------------------------------------------------------------------ small types

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    Clips,
    Settings,
}

#[derive(Clone, Copy)]
enum NoticeKind {
    Info,
    Good,
    Error,
}

impl NoticeKind {
    fn color(self) -> Color32 {
        match self {
            NoticeKind::Info => ACCENT,
            NoticeKind::Good => GREEN,
            NoticeKind::Error => RED,
        }
    }
    fn ttl(self) -> Duration {
        match self {
            NoticeKind::Error => Duration::from_secs(12),
            _ => Duration::from_secs(6),
        }
    }
}

struct Notice {
    kind: NoticeKind,
    text: String,
    at: Instant,
}

struct SaveOutcome {
    result: Result<ClipMeta, String>,
}

struct Wizard {
    step: usize,
    monitor: u32,
    clips_dir: String,
    filename_format: String,
    clips: [ClipSlot; CLIP_COUNT],
    long_hotkey: String,
    error: Option<String>,
}

impl Wizard {
    fn from_config(cfg: &Config) -> Self {
        Self {
            step: 0,
            monitor: cfg.monitor,
            clips_dir: cfg.clips_dir.clone(),
            filename_format: cfg.filename_format.clone(),
            clips: cfg.clips.clone(),
            long_hotkey: cfg.long_hotkey.clone(),
            error: None,
        }
    }
}

/// Which hotkey row is currently recording a new key combination.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChordTarget {
    Clip(usize),
    Long,
}

struct ChordCapture {
    target: ChordTarget,
    error: Option<String>,
}

struct PendingStop {
    target_end: f64,
    requested_at: Instant,
}

struct Recording {
    start_time: f64,
    stage_dir: PathBuf,
    dumper: Option<AudioDumper>,
    game: String,
    pending_stop: Option<PendingStop>,
}

enum ClipAction {
    Play(ClipEntry),
    Folder(ClipEntry),
    AskDelete(PathBuf),
    ConfirmDelete(ClipEntry),
    CancelDelete,
}

/// One decoded first-frame texture per clip path, filled asynchronously.
enum ThumbState {
    Loading,
    Ready(TextureHandle),
    Failed,
}

/// Tray menu + tooltip content derived from the current settings and capture state.
fn tray_info_for(cfg: &Config, capturing: bool, recording: bool) -> TrayInfo {
    let mut clip_labels: [String; 3] = Default::default();
    for (i, slot) in cfg.clips.iter().enumerate().take(3) {
        clip_labels[i] = match platform::canonical_chord(&slot.hotkey) {
            Some(chord) => format!("Save {} s clip ({chord})", slot.duration_secs),
            None => format!("Save {} s clip", slot.duration_secs),
        };
    }
    let record_label = match platform::canonical_chord(&cfg.long_hotkey) {
        Some(chord) if recording => format!("Stop long recording ({chord})"),
        Some(chord) => format!("Start long recording ({chord})"),
        None if recording => "Stop long recording".to_string(),
        None => "Start long recording".to_string(),
    };
    let tooltip = if recording {
        "Starry — recording".to_string()
    } else if capturing {
        "Starry — instant replay ready".to_string()
    } else {
        "Starry — capture offline".to_string()
    };
    TrayInfo {
        clip_labels,
        record_label,
        capturing,
        tooltip,
    }
}

// ------------------------------------------------------------------ app

pub struct StarryApp {
    cfg: Config,
    saved_cfg: Config,
    page: Page,
    wizard: Option<Wizard>,
    ffmpeg: Option<PathBuf>,
    probe: Arc<Mutex<ProbeState>>,
    audio: AudioService,
    capture: Option<Capture>,
    capture_failed: Option<String>,
    encoder_used: Option<String>,
    hotkey_rx: Receiver<Hotkey>,
    hotkey_status: Arc<Mutex<HotkeyStatus>>,
    hotkey_handle: HotkeyHandle,
    chord_capture: Option<ChordCapture>,
    clips: Vec<ClipEntry>,
    confirm_delete: Option<PathBuf>,
    notices: VecDeque<Notice>,
    save_tx: Sender<SaveOutcome>,
    save_rx: Receiver<SaveOutcome>,
    saves_in_flight: usize,
    recording: Option<Recording>,
    sampler: ResourceSampler,
    metrics: Metrics,
    last_metrics_at: Option<Instant>,
    last_trim_at: Option<Instant>,
    play_child: Option<Child>,
    tray: Option<TrayHandle>,
    tray_rx: Option<Receiver<TrayEvent>>,
    tray_info: TrayInfo,
    tray_hidden_once: bool,
    allow_close: bool,
    thumbs: HashMap<PathBuf, ThumbState>,
    thumb_tx: Sender<(PathBuf, Option<Vec<u8>>)>,
    thumb_rx: Receiver<(PathBuf, Option<Vec<u8>>)>,
}

impl StarryApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        setup_theme(&cc.egui_ctx);
        let mut cfg = Config::load();
        // The OS autostart entry is the truth for the toggle; a stale config flag
        // (entry removed by hand, profile restored elsewhere) is corrected here.
        let actual_autostart = platform::autostart_enabled();
        if cfg.start_with_login != actual_autostart {
            cfg.start_with_login = actual_autostart;
        }
        let saved_cfg = cfg.clone();
        let ffmpeg = find_ffmpeg(cfg.ffmpeg_path.as_deref());
        let probe = spawn_probe(ffmpeg.clone());
        let audio = AudioService::start_with_ring(cfg.ring_seconds());
        let (hk_tx, hotkey_rx) = mpsc::channel();
        let hotkey_status = Arc::new(Mutex::new(HotkeyStatus::default()));
        let hotkey_handle = spawn_hotkey_thread(hk_tx, cfg.hotkey_pairs(), hotkey_status.clone());
        let clips = scan_library(Path::new(&cfg.clips_dir));
        let (save_tx, save_rx) = mpsc::channel();
        let wizard = if cfg.setup_complete {
            None
        } else {
            Some(Wizard::from_config(&cfg))
        };
        let tray_info = tray_info_for(&cfg, false, false);
        let (tray, tray_rx) = match spawn_tray(tray_info.clone()) {
            Some((handle, rx)) => (Some(handle), Some(rx)),
            None => (None, None),
        };
        let (thumb_tx, thumb_rx) = mpsc::channel();
        Self {
            cfg,
            saved_cfg,
            page: Page::Home,
            wizard,
            ffmpeg,
            probe,
            audio,
            capture: None,
            capture_failed: None,
            encoder_used: None,
            hotkey_rx,
            hotkey_status,
            hotkey_handle,
            chord_capture: None,
            clips,
            confirm_delete: None,
            notices: VecDeque::new(),
            save_tx,
            save_rx,
            saves_in_flight: 0,
            recording: None,
            sampler: ResourceSampler::new(),
            metrics: Metrics::default(),
            last_metrics_at: None,
            last_trim_at: None,
            play_child: None,
            tray,
            tray_rx,
            tray_info,
            tray_hidden_once: false,
            allow_close: false,
            thumbs: HashMap::new(),
            thumb_tx,
            thumb_rx,
        }
    }

    // -------------------------------------------------------------- plumbing

    fn notice(&mut self, kind: NoticeKind, text: impl Into<String>) {
        self.notices.push_back(Notice {
            kind,
            text: text.into(),
            at: Instant::now(),
        });
        while self.notices.len() > 24 {
            self.notices.pop_front();
        }
    }

    fn prune_notices(&mut self) {
        let now = Instant::now();
        self.notices
            .retain(|n| now.duration_since(n.at) < n.kind.ttl());
    }

    fn tick(&mut self, ctx: &egui::Context) {
        // Tray icon clicks and menu picks arrive on a channel; act on them before
        // hotkeys so a tray "Save clip" behaves exactly like the hotkey.
        let tray_events: Vec<TrayEvent> = self
            .tray_rx
            .as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();
        for ev in tray_events {
            match ev {
                TrayEvent::Show => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                TrayEvent::SaveClip(i) => {
                    let secs = self
                        .cfg
                        .clips
                        .get(i)
                        .map(|s| s.duration_secs)
                        .unwrap_or(15);
                    let kind = format!("clip{secs}");
                    self.save_clip(secs as f64, &kind);
                }
                TrayEvent::ToggleLong => self.toggle_recording(),
                TrayEvent::Quit => {
                    self.allow_close = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        // Decoded clip thumbnails come back from worker threads as raw RGBA.
        let thumb_results: Vec<(PathBuf, Option<Vec<u8>>)> = self.thumb_rx.try_iter().collect();
        for (path, data) in thumb_results {
            if !self.clips.iter().any(|c| c.path == path) {
                continue;
            }
            let state = match data {
                Some(bytes) if bytes.len() == (THUMB_W * THUMB_H * 4) as usize => {
                    let image = egui::ColorImage::from_rgba_unmultiplied(
                        [THUMB_W as usize, THUMB_H as usize],
                        &bytes,
                    );
                    let tex = ctx.load_texture(
                        format!("thumb:{}", path.display()),
                        image,
                        egui::TextureOptions::LINEAR,
                    );
                    ThumbState::Ready(tex)
                }
                _ => ThumbState::Failed,
            };
            self.thumbs.insert(path, state);
        }

        let capturing_now = self.capture.as_ref().map(|c| c.is_running()).unwrap_or(false);
        let info = tray_info_for(&self.cfg, capturing_now, self.recording.is_some());
        if info != self.tray_info {
            self.tray_info = info.clone();
            if let Some(tray) = &self.tray {
                tray.send(TrayCmd::Info(info));
            }
        }

        // While the user is capturing a chord, global hotkeys are unregistered so the
        // keys reach the window instead of firing an action. Resume when capture ends.
        let capturing = self.chord_capture.is_some();
        let suspended = self
            .hotkey_status
            .lock()
            .map(|s| s.suspended)
            .unwrap_or(false);
        if capturing != suspended {
            self.hotkey_handle.send(if capturing {
                HotkeyCmd::Suspend
            } else {
                HotkeyCmd::Resume
            });
        }
        // A capture only makes sense on the Settings page or the wizard's Clips step.
        let capture_allowed = match self.wizard.as_ref() {
            Some(w) => w.step == 2,
            None => self.page == Page::Settings,
        };
        if !capture_allowed {
            self.chord_capture = None;
        }

        while let Ok(hk) = self.hotkey_rx.try_recv() {
            match hk {
                Hotkey::Clip(i) => {
                    let secs = self
                        .cfg
                        .clips
                        .get(i)
                        .map(|s| s.duration_secs)
                        .unwrap_or(15);
                    let kind = format!("clip{secs}");
                    self.save_clip(secs as f64, &kind);
                }
                Hotkey::ToggleLong => self.toggle_recording(),
            }
        }

        if let Some(child) = self.play_child.as_mut() {
            if let Ok(Some(_)) = child.try_wait() {
                self.play_child = None;
            }
        }

        while let Ok(out) = self.save_rx.try_recv() {
            self.saves_in_flight = self.saves_in_flight.saturating_sub(1);
            match out.result {
                Ok(meta) => {
                    self.notice(
                        NoticeKind::Good,
                        format!(
                            "Saved {} ({}, {})",
                            meta.file_name,
                            kind_label(&meta.kind),
                            format_size(meta.size_bytes)
                        ),
                    );
                    self.refresh_clips();
                }
                Err(e) => self.notice(NoticeKind::Error, format!("Save failed: {e}")),
            }
        }

        // Capture health
        let mut capture_problem: Option<String> = None;
        if let Some(cap) = self.capture.as_mut() {
            cap.poll();
            if !cap.is_running() {
                capture_problem = cap
                    .error
                    .clone()
                    .or_else(|| cap.exit_code.map(|c| format!("ffmpeg exited with code {c}")));
            }
        }
        if let Some(err) = capture_problem {
            self.capture = None;
            self.capture_failed = Some(err.clone());
            if self.recording.is_some() {
                self.abort_recording();
            }
            self.notice(NoticeKind::Error, format!("Capture stopped: {err}"));
        }

        // Pending long-recording stop waits for the next completed segment boundary.
        let should_finalize = match (self.recording.as_ref(), self.capture.as_ref()) {
            (Some(rec), Some(cap)) => match rec.pending_stop.as_ref() {
                Some(p) => {
                    cap.last_end() >= p.target_end - 1e-6
                        || p.requested_at.elapsed() >= Duration::from_millis(2500)
                }
                None => false,
            },
            _ => false,
        };
        if should_finalize {
            self.finalize_recording();
        }

        // Auto-start capture once setup is complete and the encoder is known.
        if self.cfg.setup_complete
            && self.wizard.is_none()
            && self.capture.is_none()
            && self.capture_failed.is_none()
        {
            let state = self.probe.lock().unwrap().clone();
            match state {
                ProbeState::Done(enc) => self.start_capture_with(&enc),
                ProbeState::Failed(e) => {
                    self.capture_failed = Some(e.clone());
                    self.notice(NoticeKind::Error, format!("Capture unavailable: {e}"));
                }
                ProbeState::Pending => {}
            }
        }

        let due = self
            .last_metrics_at
            .map(|t| t.elapsed() >= Duration::from_millis(500))
            .unwrap_or(true);
        if due {
            let pid = self
                .capture
                .as_ref()
                .filter(|c| c.is_running())
                .map(|c| c.pid);
            self.metrics = self.sampler.sample(pid);
            self.last_metrics_at = Some(Instant::now());
        }

        // Keep both working sets lean: trim cold pages of this process and the
        // capture child on a slow cadence. Hot pages refault in place; the
        // driver and AMF init pages stay out, which is the bulk of the saving.
        let trim_due = self
            .last_trim_at
            .map(|t| t.elapsed() >= Duration::from_secs(8))
            .unwrap_or(true);
        if trim_due {
            trim_working_set(None);
            if let Some(cap) = self.capture.as_ref().filter(|c| c.is_running()) {
                trim_working_set(Some(cap.pid));
            }
            self.last_trim_at = Some(Instant::now());
        }

        self.prune_notices();
        // Only a live recording needs fast repaints (REC timer, segment boundary).
        let interval = if self.recording.is_some() { 33 } else { 200 };
        ctx.request_repaint_after(Duration::from_millis(interval));
    }

    /// Plays a saved clip in the bundled ffplay window so playback does not depend
    /// on whatever the system's default video player is. One preview at a time.
    fn play_clip(&mut self, path: &Path) {
        // A previous ffplay may already have exited on its own (-autoexit);
        // reap it first so the new preview replaces whatever is still playing.
        if let Some(mut child) = self.play_child.take() {
            match child.try_wait() {
                Ok(Some(_)) => {}
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        let ffplay = self
            .ffmpeg
            .as_ref()
            .map(|f| f.with_file_name(platform::FFPLAY_EXE))
            .filter(|p| p.is_file());
        let Some(ffplay) = ffplay else {
            self.notice(
                NoticeKind::Info,
                format!(
                    "{} not found beside FFmpeg — opening with the system player.",
                    platform::FFPLAY_EXE
                ),
            );
            open_with_default(path);
            return;
        };
        let title = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "Starry clip".into());
        let mut cmd = Command::new(&ffplay);
        cmd.arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-autoexit")
            .arg("-hwaccel")
            .arg("auto")
            .arg("-window_title")
            .arg(&title)
            .arg("-x")
            .arg("1280")
            .arg("-y")
            .arg("720")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        hide_console(&mut cmd);
        match cmd.spawn() {
            Ok(child) => self.play_child = Some(child),
            Err(e) => {
                self.notice(
                    NoticeKind::Info,
                    format!("Built-in player could not start ({e}) — opening with the system player."),
                );
                open_with_default(path);
            }
        }
    }

    /// Reads raw key presses while a hotkey row is capturing. The key events are
    /// consumed so Space/Enter/Tab cannot also activate a focused widget.
    fn handle_chord_input(&mut self, ctx: &egui::Context) {
        let Some(cap) = self.chord_capture.as_ref() else {
            return;
        };
        let target = cap.target;
        let mut pressed: Option<(egui::Key, bool, bool, bool)> = None;
        let mut cancel = false;
        ctx.input_mut(|i| {
            i.events.retain(|ev| match ev {
                egui::Event::Key {
                    key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } => {
                    if *key == egui::Key::Escape {
                        cancel = true;
                    } else if pressed.is_none() {
                        pressed = Some((*key, modifiers.ctrl, modifiers.alt, modifiers.shift));
                    }
                    false
                }
                _ => true,
            });
        });
        if cancel {
            self.chord_capture = None;
            return;
        }
        let Some((key, ctrl, alt, shift)) = pressed else {
            return;
        };
        let result = match egui_key_to_name(key) {
            Some(name) => chord_from_parts(ctrl, alt, shift, false, name),
            None => Err("That key can't be used for a hotkey.".to_string()),
        };
        let chord = match result {
            Ok(c) => c,
            Err(e) => {
                if let Some(c) = self.chord_capture.as_mut() {
                    c.error = Some(e);
                }
                return;
            }
        };
        // The wizard edits its own draft copy of the slots until it finishes.
        let mut draft = self.cfg.clone();
        if let Some(w) = self.wizard.as_ref() {
            draft.clips = w.clips.clone();
            draft.long_hotkey = w.long_hotkey.clone();
        }
        let mut probe = draft.clone();
        match target {
            ChordTarget::Clip(i) => probe.clips[i].hotkey = chord.clone(),
            ChordTarget::Long => probe.long_hotkey = chord.clone(),
        }
        if let Some(dup) = probe.duplicate_hotkey() {
            if let Some(c) = self.chord_capture.as_mut() {
                c.error = Some(format!("{dup} is already used by another action."));
            }
            return;
        }
        match target {
            ChordTarget::Clip(i) => draft.clips[i].hotkey = chord,
            ChordTarget::Long => draft.long_hotkey = chord,
        }
        if let Some(w) = self.wizard.as_mut() {
            w.clips = draft.clips;
            w.long_hotkey = draft.long_hotkey;
        } else {
            self.cfg.clips = draft.clips;
            self.cfg.long_hotkey = draft.long_hotkey;
        }
        self.chord_capture = None;
    }

    fn refresh_clips(&mut self) {
        self.clips = scan_library(Path::new(self.cfg.clips_dir.trim()));
        let clips = &self.clips;
        self.thumbs.retain(|path, _| clips.iter().any(|c| &c.path == path));
    }

    /// Queue a first-frame thumbnail decode for `entry` unless one is cached or
    /// already in flight. Missing ffmpeg or a failed decode leaves the kind badge.
    fn ensure_thumbnail(&mut self, entry: &ClipEntry) {
        if self.thumbs.contains_key(&entry.path) {
            return;
        }
        let Some(ffmpeg) = self.ffmpeg.clone() else {
            self.thumbs.insert(entry.path.clone(), ThumbState::Failed);
            return;
        };
        self.thumbs
            .insert(entry.path.clone(), ThumbState::Loading);
        let tx = self.thumb_tx.clone();
        let path = entry.path.clone();
        let seek = 0.5_f64.min((entry.meta.duration_secs * 0.25).max(0.0));
        thread::spawn(move || {
            let data = thumbnail_rgba(&ffmpeg, &path, THUMB_W, THUMB_H, seek);
            let _ = tx.send((path, data));
        });
    }

    fn start_capture_with(&mut self, encoder: &str) {
        let Some(ffmpeg) = self.ffmpeg.clone() else {
            let missing = format!("{} not found", platform::FFMPEG_EXE);
            self.capture_failed = Some(missing);
            self.notice(
                NoticeKind::Error,
                format!(
                    "FFmpeg not found — put it beside Starry or set its path in Settings."
                ),
            );
            return;
        };
        let ring_root = local_dir().join("ring");
        let session = ring_root.join(format!("session_{}", std::process::id()));
        if let Ok(rd) = fs::read_dir(&ring_root) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p != session {
                    let name = ent.file_name().to_string_lossy().to_string();
                    if p.is_dir() && name.starts_with("session_") {
                        let _ = fs::remove_dir_all(&p);
                    }
                }
            }
        }
        match Capture::start(
            &ffmpeg,
            &session,
            encoder,
            self.cfg.monitor,
            self.cfg.bitrate_mbps,
            self.cfg.keep_segments,
        ) {
            Ok(cap) => {
                self.capture = Some(cap);
                self.encoder_used = Some(encoder.to_string());
                self.capture_failed = None;
                self.last_metrics_at = None;
            }
            Err(e) => {
                self.capture_failed = Some(e.clone());
                self.notice(NoticeKind::Error, format!("Capture failed: {e}"));
            }
        }
    }

    // -------------------------------------------------------------- clips

    fn save_clip(&mut self, duration: f64, kind: &str) {
        let label = kind_label(kind);
        let Some(cap) = self.capture.as_ref() else {
            self.notice(NoticeKind::Info, format!("{label}: capture is not running."));
            return;
        };
        if !cap.is_running() {
            self.notice(NoticeKind::Error, format!("{label}: capture is not running."));
            return;
        }
        let Some((first, _span)) = cap.tail_for(duration) else {
            self.notice(
                NoticeKind::Info,
                format!(
                    "Buffering — the {} needs {} s of capture ({:.0} s ready).",
                    label, duration as u32, cap.last_end()
                ),
            );
            return;
        };
        let segs: Vec<Segment> = cap.segments[first..].to_vec();
        let start_time = segs[0].start;
        let start_qpc = cap.video_time_to_qpc(start_time);
        let Some(ffmpeg) = self.ffmpeg.clone() else {
            self.notice(NoticeKind::Error, "FFmpeg not found.");
            return;
        };
        let clips_dir = PathBuf::from(self.cfg.clips_dir.trim());
        if let Err(e) = fs::create_dir_all(&clips_dir) {
            self.notice(NoticeKind::Error, format!("Clips folder unavailable: {e}"));
            return;
        }
        let frames = audio_frames_for(duration);
        let staged = match stage_segments(
            &clips_dir,
            &segs,
            Some((&self.audio.ring, start_qpc, frames)),
        ) {
            Ok(s) => s,
            Err(e) => {
                self.notice(NoticeKind::Error, format!("Could not stage clip: {e}"));
                return;
            }
        };
        let game = foreground_game_label();
        let base = base_name_for(&self.cfg.filename_format, &game, kind);
        let job = RemuxJob {
            ffmpeg,
            staging: staged,
            duration,
            clips_dir,
            base_name: base,
            kind: kind.to_string(),
            game,
            created: now_iso(),
            wait: None,
        };
        let tx = self.save_tx.clone();
        self.saves_in_flight += 1;
        thread::spawn(move || {
            let result = crate::clips::run_remux(job);
            let _ = tx.send(SaveOutcome { result });
        });
        self.notice(NoticeKind::Info, format!("Saving {label}…"));
    }

    // -------------------------------------------------------------- long recording

    fn toggle_recording(&mut self) {
        if self.recording.is_some() {
            let already_stopping = self
                .recording
                .as_ref()
                .map(|r| r.pending_stop.is_some())
                .unwrap_or(false);
            if already_stopping {
                return;
            }
            let Some(cap) = self.capture.as_ref() else {
                self.abort_recording();
                self.notice(NoticeKind::Error, "Recording aborted — capture is offline.");
                return;
            };
            if !cap.is_running() {
                self.abort_recording();
                self.notice(NoticeKind::Error, "Recording aborted — capture is offline.");
                return;
            }
            let target_end = cap.last_end() + 0.95;
            if let Some(rec) = self.recording.as_mut() {
                rec.pending_stop = Some(PendingStop {
                    target_end,
                    requested_at: Instant::now(),
                });
            }
            self.notice(
                NoticeKind::Info,
                "Stopping long recording at the next segment boundary…",
            );
        } else {
            self.start_recording();
        }
    }

    fn start_recording(&mut self) {
        let start_time = match self.capture.as_ref() {
            Some(cap) if cap.is_running() => cap.last_end(),
            Some(_) => {
                self.notice(NoticeKind::Error, "Capture is not running.");
                return;
            }
            None => {
                self.notice(NoticeKind::Info, "Capture is not running yet.");
                return;
            }
        };
        if start_time < 0.5 {
            self.notice(
                NoticeKind::Info,
                "Still buffering — try recording again in a second.",
            );
            return;
        }
        let clips_dir = PathBuf::from(self.cfg.clips_dir.trim());
        if let Err(e) = fs::create_dir_all(&clips_dir) {
            self.notice(NoticeKind::Error, format!("Clips folder unavailable: {e}"));
            return;
        }
        let stage_dir = match create_staging(&clips_dir) {
            Ok(d) => d,
            Err(e) => {
                self.notice(NoticeKind::Error, format!("Could not prepare recording: {e}"));
                return;
            }
        };
        let Some(cap) = self.capture.as_mut() else {
            let _ = fs::remove_dir_all(&stage_dir);
            return;
        };
        let start_qpc = cap.video_time_to_qpc(start_time);
        cap.hold_segments = true;
        let dumper = AudioDumper::start(self.audio.ring.clone(), stage_dir.join("audio.pcm"), start_qpc);
        let game = foreground_game_label();
        self.recording = Some(Recording {
            start_time,
            stage_dir,
            dumper: Some(dumper),
            game: game.clone(),
            pending_stop: None,
        });
        let stop_hint = if self.cfg.long_hotkey.is_empty() {
            "press Stop recording in Starry to finish.".to_string()
        } else {
            format!("press {} to stop.", self.cfg.long_hotkey)
        };
        self.notice(
            NoticeKind::Good,
            format!("Long recording started ({game}) — {stop_hint}"),
        );
    }

    fn abort_recording(&mut self) {
        if let Some(mut rec) = self.recording.take() {
            rec.dumper.take();
            let _ = fs::remove_dir_all(&rec.stage_dir);
            if let Some(cap) = self.capture.as_mut() {
                cap.hold_segments = false;
            }
        }
    }

    fn finalize_recording(&mut self) {
        let Some(mut rec) = self.recording.take() else {
            return;
        };
        let Some(cap) = self.capture.as_mut() else {
            rec.dumper.take();
            let _ = fs::remove_dir_all(&rec.stage_dir);
            self.notice(NoticeKind::Error, "Recording lost — capture is offline.");
            return;
        };
        cap.hold_segments = false;
        let stop_time = cap.last_end();
        if stop_time <= rec.start_time + 0.05 {
            rec.dumper.take();
            let _ = fs::remove_dir_all(&rec.stage_dir);
            self.notice(NoticeKind::Info, "Recording was too short to save.");
            return;
        }
        let segs = cap.segments_between(rec.start_time, stop_time);
        let Some(ffmpeg) = self.ffmpeg.clone() else {
            rec.dumper.take();
            let _ = fs::remove_dir_all(&rec.stage_dir);
            self.notice(NoticeKind::Error, "FFmpeg not found — recording discarded.");
            return;
        };
        let list_path = match stage_into(&rec.stage_dir, &segs) {
            Ok(p) => p,
            Err(e) => {
                rec.dumper.take();
                let _ = fs::remove_dir_all(&rec.stage_dir);
                self.notice(NoticeKind::Error, format!("Could not stage recording: {e}"));
                return;
            }
        };
        let end_qpc = cap.video_time_to_qpc(stop_time);
        let wait = rec.dumper.take().and_then(|d| d.stop(end_qpc));
        let audio_path = rec.stage_dir.join("audio.pcm");
        let staged = Staged {
            staging_dir: rec.stage_dir.clone(),
            list_path,
            audio_path: Some(audio_path),
        };
        let duration = stop_time - rec.start_time;
        let base = base_name_for(&self.cfg.filename_format, &rec.game, "recording");
        let job = RemuxJob {
            ffmpeg,
            staging: staged,
            duration,
            clips_dir: PathBuf::from(self.cfg.clips_dir.trim()),
            base_name: base,
            kind: "recording".into(),
            game: rec.game.clone(),
            created: now_iso(),
            wait,
        };
        let tx = self.save_tx.clone();
        self.saves_in_flight += 1;
        thread::spawn(move || {
            let result = crate::clips::run_remux(job);
            let _ = tx.send(SaveOutcome { result });
        });
        self.notice(
            NoticeKind::Info,
            format!("Saving long recording ({})…", fmt_clock(duration)),
        );
    }

    // -------------------------------------------------------------- settings / wizard

    fn open_wizard(&mut self) {
        self.wizard = Some(Wizard::from_config(&self.cfg));
    }

    fn apply_settings(&mut self) {
        self.chord_capture = None;
        let dir_text = self.cfg.clips_dir.trim().to_string();
        if dir_text.is_empty() {
            self.notice(NoticeKind::Error, "Clips folder cannot be empty.");
            return;
        }
        if let Err(e) = validate_filename_format(&self.cfg.filename_format) {
            self.notice(NoticeKind::Error, format!("File name format: {e}"));
            return;
        }
        self.cfg.filename_format = self.cfg.filename_format.trim().to_string();
        if self.recording.is_some() {
            self.notice(
                NoticeKind::Error,
                "Stop the long recording before saving settings.",
            );
            return;
        }
        for (i, slot) in self.cfg.clips.iter().enumerate() {
            if let Err(e) = validate_chord(&slot.hotkey) {
                self.notice(NoticeKind::Error, format!("Clip {} hotkey: {e}", i + 1));
                return;
            }
        }
        if let Err(e) = validate_chord(&self.cfg.long_hotkey) {
            self.notice(NoticeKind::Error, format!("Long recording hotkey: {e}"));
            return;
        }
        if let Some(dup) = self.cfg.duplicate_hotkey() {
            self.notice(
                NoticeKind::Error,
                format!("{dup} is assigned to more than one action."),
            );
            return;
        }
        let dir = PathBuf::from(&dir_text);
        if let Err(e) = fs::create_dir_all(&dir) {
            self.notice(NoticeKind::Error, format!("Cannot create clips folder: {e}"));
            return;
        }
        self.cfg.clips_dir = dir_text;
        self.cfg.monitor = self.cfg.monitor.min(monitor_count().saturating_sub(1));
        self.cfg.bitrate_mbps = self.cfg.bitrate_mbps.clamp(10, 40);
        self.cfg.normalize();

        let old = self.saved_cfg.clone();
        if old.start_with_login != self.cfg.start_with_login {
            if let Err(e) = platform::set_autostart(self.cfg.start_with_login) {
                // Keep the toggle honest: the OS entry was not changed.
                self.cfg.start_with_login = old.start_with_login;
                self.notice(NoticeKind::Error, format!("Start with login: {e}"));
                return;
            }
        }
        if let Err(e) = self.cfg.save() {
            self.notice(NoticeKind::Error, format!("Could not save settings: {e}"));
            return;
        }
        let ff_changed = old.ffmpeg_path != self.cfg.ffmpeg_path;
        let capture_changed =
            old.monitor != self.cfg.monitor || old.bitrate_mbps != self.cfg.bitrate_mbps || ff_changed;
        if old.clips_dir != self.cfg.clips_dir {
            self.confirm_delete = None;
            self.refresh_clips();
        }
        if old.hotkey_pairs() != self.cfg.hotkey_pairs() {
            self.hotkey_handle
                .send(HotkeyCmd::Bind(self.cfg.hotkey_pairs()));
        }
        if old.ring_seconds() != self.cfg.ring_seconds() {
            if let Ok(mut ring) = self.audio.ring.lock() {
                ring.resize(self.cfg.ring_seconds());
            }
        }
        if ff_changed {
            self.ffmpeg = find_ffmpeg(self.cfg.ffmpeg_path.as_deref());
            self.probe = spawn_probe(self.ffmpeg.clone());
            self.capture = None;
            self.capture_failed = None;
            self.encoder_used = None;
        } else if capture_changed {
            self.capture = None;
            self.capture_failed = None;
            self.encoder_used = None;
        } else if let Some(cap) = self.capture.as_mut() {
            // normalize() raised keep_segments to cover the longest clip slot.
            cap.keep_segments = self.cfg.keep_segments;
        }
        self.saved_cfg = self.cfg.clone();
        self.last_metrics_at = None;
        self.notice(
            NoticeKind::Good,
            if capture_changed || ff_changed {
                "Settings saved — restarting capture."
            } else {
                "Settings saved."
            },
        );
    }

    fn finish_wizard(&mut self, w: &mut Wizard) -> Result<(), String> {
        if self.recording.is_some() {
            return Err("Stop the long recording before closing setup.".into());
        }
        let dir_text = w.clips_dir.trim().to_string();
        if dir_text.is_empty() {
            return Err("Choose a clips folder.".into());
        }
        validate_filename_format(&w.filename_format)
            .map_err(|e| format!("File name format: {e}"))?;
        for (i, slot) in w.clips.iter().enumerate() {
            validate_chord(&slot.hotkey).map_err(|e| format!("Clip {} hotkey: {e}", i + 1))?;
        }
        validate_chord(&w.long_hotkey).map_err(|e| format!("Long recording hotkey: {e}"))?;
        let mut draft = self.cfg.clone();
        draft.clips = w.clips.clone();
        draft.long_hotkey = w.long_hotkey.clone();
        if let Some(dup) = draft.duplicate_hotkey() {
            return Err(format!("{dup} is assigned to more than one action."));
        }
        draft.monitor = w.monitor.min(monitor_count().saturating_sub(1));
        draft.clips_dir = dir_text;
        draft.filename_format = w.filename_format.trim().to_string();
        draft.setup_complete = true;
        for slot in draft.clips.iter_mut() {
            slot.duration_secs = slot.duration_secs.clamp(MIN_CLIP_SECS, MAX_CLIP_SECS);
        }
        draft.normalize();
        let dir = PathBuf::from(&draft.clips_dir);
        fs::create_dir_all(&dir).map_err(|e| format!("Cannot create clips folder: {e}"))?;
        draft.save().map_err(|e| format!("Could not save settings: {e}"))?;

        let old = self.saved_cfg.clone();
        self.cfg = draft;
        self.saved_cfg = self.cfg.clone();
        if old.clips_dir != self.cfg.clips_dir {
            self.confirm_delete = None;
            self.refresh_clips();
        }
        if old.monitor != self.cfg.monitor {
            self.capture = None;
            self.capture_failed = None;
            self.encoder_used = None;
        } else if let Some(cap) = self.capture.as_mut() {
            cap.keep_segments = self.cfg.keep_segments;
        }
        self.hotkey_handle
            .send(HotkeyCmd::Bind(self.cfg.hotkey_pairs()));
        if let Ok(mut ring) = self.audio.ring.lock() {
            ring.resize(self.cfg.ring_seconds());
        }
        self.chord_capture = None;
        self.notice(NoticeKind::Good, "Setup complete — Starry is capturing.");
        Ok(())
    }

    // -------------------------------------------------------------- UI: main

    fn draw_top_bar(&mut self, ctx: &egui::Context) {
        let capturing = self.capture.as_ref().map(|c| c.is_running()).unwrap_or(false);
        let (status_text, status_dot, warn, pulse) = if let Some(rec) = self.recording.as_ref() {
            let now_t = self
                .capture
                .as_ref()
                .map(|c| c.video_time_now())
                .unwrap_or(rec.start_time);
            (
                format!("REC {}", fmt_clock((now_t - rec.start_time).max(0.0))),
                RED,
                true,
                true,
            )
        } else if capturing {
            (
                format!(
                    "LIVE · {}",
                    self.capture.as_ref().map(|c| c.encoder.clone()).unwrap_or_default()
                ),
                GREEN,
                false,
                false,
            )
        } else if self.capture_failed.is_some() {
            ("CAPTURE OFFLINE".to_string(), RED, true, false)
        } else if self.cfg.setup_complete {
            ("STARTING…".to_string(), AMBER, true, true)
        } else {
            ("NOT SET UP".to_string(), MUTED, true, false)
        };
        let title = match self.page {
            Page::Home => "Home",
            Page::Clips => "Clips",
            Page::Settings => "Settings",
        };
        let cpu = self.metrics.cpu_pct;
        let ram = self.metrics.total_ram_mb();
        let saves = self.saves_in_flight;
        egui::TopBottomPanel::top("topbar")
            .frame(Frame::new().fill(PANEL).inner_margin(Margin::symmetric(22, 12)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let (tick, _) =
                        ui.allocate_exact_size(Vec2::new(4.0, 15.0), egui::Sense::hover());
                    ui.painter().rect_filled(tick, CornerRadius::same(2), ACCENT);
                    ui.add_space(2.0);
                    ui.label(label_semibold(16.0, TEXT, title));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if saves > 0 {
                            chip(ui, ACCENT, format!("Saving ×{}", saves), true, false);
                        }
                        chip(ui, status_dot, status_text, pulse, warn);
                        chip(
                            ui,
                            if cpu <= 2.0 { GREEN } else { AMBER },
                            format!("CPU {:.1}%", cpu),
                            false,
                            cpu > 2.0,
                        );
                        if ram > 0.0 {
                            chip(
                                ui,
                                if ram < 500.0 { GREEN } else { AMBER },
                                format!("RAM {:.0} MB", ram),
                                false,
                                ram >= 500.0,
                            );
                        }
                    });
                });
                let r = ui.max_rect();
                ui.painter().hline(
                    (r.left() - 22.0)..=(r.right() + 22.0),
                    r.bottom() + 11.5,
                    Stroke::new(1.0_f32, BORDER_SOFT),
                );
            });
    }

    fn draw_notice_bar(&mut self, ctx: &egui::Context) {
        let Some(n) = self.notices.back() else {
            return;
        };
        let col = n.kind.color();
        let text = n.text.clone();
        let left = n.kind.ttl().saturating_sub(n.at.elapsed()).as_secs().max(1);
        let frac = (left as f32 / n.kind.ttl().as_secs_f32()).clamp(0.0, 1.0);
        egui::TopBottomPanel::bottom("notice")
            .frame(
                Frame::new()
                    .fill(Color32::from_rgb(14, 20, 41))
                    .inner_margin(Margin::symmetric(22, 10)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(Vec2::splat(12.0), egui::Sense::hover());
                    ui.painter().circle_filled(r.center(), 6.0, tint(col, 54));
                    ui.painter().circle_filled(r.center(), 3.5, col);
                    ui.add(egui::Label::new(RichText::new(text).size(12.5).color(TEXT)).truncate());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(label_semibold(11.0, DIM, &format!("{left}s")));
                    });
                });
                let r = ui.max_rect();
                let p = ui.painter();
                p.hline(
                    (r.left() - 22.0)..=(r.right() + 22.0),
                    r.top() - 9.5,
                    Stroke::new(1.0_f32, BORDER_SOFT),
                );
                p.hline(
                    r.left()..=(r.left() + r.width() * frac),
                    r.bottom() + 9.2,
                    Stroke::new(1.8_f32, tint(col, 185)),
                );
            });
    }

    fn draw_sidebar(&mut self, ctx: &egui::Context) {
        let clip_count = self.clips.len();
        let failed_hotkeys = self
            .hotkey_status
            .lock()
            .map(|s| s.failed_count())
            .unwrap_or(0);
        let page = self.page;
        let capturing = self.capture.as_ref().map(|c| c.is_running()).unwrap_or(false);
        let offline = self.capture_failed.is_some();
        let enc = self.encoder_used.clone().unwrap_or_default();
        let mut new_page: Option<Page> = None;
        egui::SidePanel::left("sidebar")
            .resizable(false)
            .exact_width(220.0)
            .frame(Frame::new().fill(PANEL).inner_margin(Margin::symmetric(16, 18)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 11.0;
                    let (r, _) = ui.allocate_exact_size(Vec2::splat(40.0), egui::Sense::hover());
                    paint_logo_badge(ui.painter(), r);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(label_semibold(19.0, TEXT, "STARRY"));
                        ui.label(
                            RichText::new("Instant replay · 1080p60").size(10.5).color(MUTED),
                        );
                    });
                });
                ui.add_space(28.0);
                ui.label(label_semibold(10.5, DIM, "MENU"));
                ui.add_space(9.0);
                ui.spacing_mut().item_spacing.y = 6.0;
                if nav_item(ui, NavKind::Home, "Home", None, page == Page::Home) {
                    new_page = Some(Page::Home);
                }
                if nav_item(
                    ui,
                    NavKind::Clips,
                    "Clips",
                    Some(clip_count.to_string()),
                    page == Page::Clips,
                ) {
                    new_page = Some(Page::Clips);
                }
                if nav_item(ui, NavKind::Settings, "Settings", None, page == Page::Settings) {
                    new_page = Some(Page::Settings);
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.label(
                        RichText::new(format!("Version {}", env!("CARGO_PKG_VERSION")))
                            .size(10.5)
                            .color(DIM),
                    );
                    ui.add_space(10.0);
                    let (txt, dot, sub) = if capturing {
                        let tag = if enc.is_empty() {
                            "Capture pipeline ready".to_string()
                        } else {
                            encoder_tagline(&enc).to_string()
                        };
                        (
                            if enc.is_empty() {
                                "Capturing".to_string()
                            } else {
                                format!("Capturing · {enc}")
                            },
                            GREEN,
                            tag,
                        )
                    } else if offline {
                        (
                            "Capture offline".to_string(),
                            RED,
                            "Check Settings › FFmpeg".to_string(),
                        )
                    } else {
                        (
                            "Standby".to_string(),
                            MUTED,
                            "Waiting to start capture".to_string(),
                        )
                    };
                    let inner_w = ui.available_width();
                    Frame::new()
                        .fill(CARD)
                        .stroke(Stroke::new(1.0_f32, BORDER))
                        .corner_radius(CornerRadius::same(14))
                        .inner_margin(Margin::same(12))
                        .show(ui, |ui| {
                            ui.set_min_width((inner_w - 26.0).max(80.0));
                            ui.spacing_mut().item_spacing.y = 4.0;
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                let (r, _) =
                                    ui.allocate_exact_size(Vec2::splat(10.0), egui::Sense::hover());
                                paint_status_dot(ui, r.center(), 3.5, dot, capturing);
                                ui.label(label_semibold(12.0, TEXT, &txt));
                            });
                            ui.add(
                                egui::Label::new(RichText::new(sub).size(11.0).color(MUTED))
                                    .truncate(),
                            );
                        });
                    if failed_hotkeys > 0 {
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(format!("{failed_hotkeys} hotkey(s) unavailable"))
                                .size(11.0)
                                .color(AMBER),
                        );
                    }
                });
                let r = ui.max_rect();
                ui.painter().vline(
                    r.right() + 15.5,
                    (r.top() - 18.0)..=(r.bottom() + 18.0),
                    Stroke::new(1.0_f32, BORDER_SOFT),
                );
            });
        if let Some(p) = new_page {
            self.page = p;
            self.confirm_delete = None;
        }
    }

    fn draw_home(&mut self, ui: &mut egui::Ui) {
        let capturing = self.capture.as_ref().map(|c| c.is_running()).unwrap_or(false);
        let last_end = self.capture.as_ref().map(|c| c.last_end()).unwrap_or(0.0);
        let offline = self.capture_failed.clone();
        let rec_elapsed = self
            .recording
            .as_ref()
            .map(|r| {
                let now_t = self
                    .capture
                    .as_ref()
                    .map(|c| c.video_time_now())
                    .unwrap_or(r.start_time);
                (now_t - r.start_time).max(0.0)
            })
            .unwrap_or(0.0);
        let rec_active = self.recording.is_some();
        let rec_pending = self
            .recording
            .as_ref()
            .map(|r| r.pending_stop.is_some())
            .unwrap_or(false);
        let cfg = self.cfg.clone();
        let mut open_folder_clicked = false;
        let mut clip_action: Option<(f64, String)> = None;
        let mut toggle_rec = false;
        let mut stop_rec = false;
        let mut retry = false;
        let mut go_settings = false;

        // Header
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.label(label_semibold(25.0, TEXT, "Instant replay"));
                ui.label(
                    RichText::new(format!(
                        "The last {} s are always buffered. Save the moment the instant happens.",
                        cfg.keep_segments
                    ))
                    .size(13.0)
                    .color(MUTED),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ghost_button(ui, "Open clips folder").clicked() {
                    open_folder_clicked = true;
                }
            });
        });
        ui.add_space(12.0);

        // Clip tiles
        let gap = 12.0;
        let avail = ui.available_width();
        let tile_w = ((avail - gap * 2.0) / 3.0).floor().max(150.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            let tones = [TILE_15, TILE_30, TILE_60];
            for (i, slot) in cfg.clips.iter().enumerate() {
                let secs = slot.duration_secs as f64;
                let fill = tones[i.min(2)];
                let num = slot.duration_secs.to_string();
                let title = format!("{} s clip", slot.duration_secs);
                let key = if slot.hotkey.is_empty() {
                    "Not set".to_string()
                } else {
                    slot.hotkey.clone()
                };
                let kind = format!("clip{}", slot.duration_secs);
                let ready = capturing && last_end >= secs - 0.05;
                let progress = (last_end.min(secs) / secs) as f32;
                let (sub, tone) = if ready {
                    if slot.hotkey.is_empty() {
                        ("Click to save".to_string(), GREEN)
                    } else {
                        (format!("Click or press {key} to save"), GREEN)
                    }
                } else if capturing {
                    (
                        format!("Buffering {:.0} / {:.0} s", last_end.min(secs), secs),
                        ACCENT,
                    )
                } else if offline.is_some() {
                    ("Capture offline".to_string(), RED)
                } else {
                    ("Starting capture…".to_string(), AMBER)
                };
                if clip_tile(
                    ui, tile_w, 108.0, &num, &title, &key, fill, ready, progress, &sub, tone,
                ) {
                    clip_action = Some((secs, kind));
                }
            }
        });
        if let Some((secs, kind)) = clip_action {
            self.save_clip(secs, &kind);
        }
        ui.add_space(12.0);

        // Long recording card
        {
            let rec_fill = if rec_active {
                Color32::from_rgb(38, 20, 35)
            } else {
                CARD
            };
            let rec_stroke = if rec_active {
                tint(RED, 135)
            } else {
                BORDER
            };
            let long_key = if cfg.long_hotkey.is_empty() {
                "Stop".to_string()
            } else {
                cfg.long_hotkey.clone()
            };
            Frame::new()
                .fill(rec_fill)
                .stroke(Stroke::new(1.0_f32, rec_stroke))
                .corner_radius(CornerRadius::same(16))
                .inner_margin(Margin::same(14))
                .show(ui, |ui| {
                    let desc = if rec_pending {
                        "Finishing the current segment…".to_string()
                    } else if rec_active {
                        format!("Recording to disk. Press {long_key} or Stop to finish — saved as one MP4.")
                    } else {
                        "Records from now until you stop. No time limit — saved as one MP4 when you stop."
                            .to_string()
                    };
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 12.0;
                        let (ir, _) =
                            ui.allocate_exact_size(Vec2::splat(40.0), egui::Sense::hover());
                        let icol = if rec_active { RED } else { VIOLET };
                        ui.painter().circle_filled(ir.center(), 20.0, tint(icol, 46));
                        ui.painter().circle_stroke(
                            ir.center(),
                            19.5,
                            Stroke::new(1.0_f32, tint(icol, 140)),
                        );
                        if rec_active {
                            paint_status_dot(ui, ir.center(), 6.0, RED, true);
                        } else {
                            ui.painter().circle_stroke(
                                ir.center(),
                                8.2,
                                Stroke::new(1.8_f32, tint(VIOLET, 235)),
                            );
                            ui.painter().circle_filled(ir.center(), 3.8, VIOLET);
                        }
                        let text_w = (ui.available_width() - 206.0).max(140.0);
                        ui.allocate_ui_with_layout(
                            Vec2::new(text_w, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.spacing_mut().item_spacing.y = 3.0;
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 9.0;
                                    ui.label(label_semibold(16.5, TEXT, "Long recording"));
                                    if rec_active {
                                        chip(
                                            ui,
                                            RED,
                                            format!("REC {}", fmt_clock(rec_elapsed)),
                                            true,
                                            true,
                                        );
                                    }
                                });
                                ui.add(
                                    egui::Label::new(RichText::new(desc).size(12.5).color(MUTED))
                                        .wrap(),
                                );
                            },
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if rec_active {
                                if button_ex(
                                    ui,
                                    if rec_pending { "Saving…" } else { "Stop recording" },
                                    Btn::Danger,
                                    !rec_pending,
                                    0.0,
                                    38.0,
                                )
                                .clicked()
                                {
                                    stop_rec = true;
                                }
                            } else {
                                let can_start = capturing && last_end >= 0.95;
                                if button_ex(
                                    ui,
                                    "Start recording",
                                    Btn::Violet,
                                    can_start,
                                    0.0,
                                    38.0,
                                )
                                .clicked()
                                {
                                    toggle_rec = true;
                                }
                            }
                        });
                    });
                });
        }
        if toggle_rec {
            self.start_recording();
        }
        if stop_rec {
            self.toggle_recording();
        }

        if open_folder_clicked {
            let dir = PathBuf::from(self.cfg.clips_dir.trim());
            let _ = fs::create_dir_all(&dir);
            open_folder(&dir);
        }

        // Recent captures strip: newest saved clips at a glance, click to play.
        let recent: Vec<ClipEntry> = self.clips.iter().take(6).cloned().collect();
        if !recent.is_empty() {
            for entry in &recent {
                self.ensure_thumbnail(entry);
            }
            let mut play_recent: Option<ClipEntry> = None;
            let mut view_all = false;
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                section_title(ui, "Recent captures");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ghost_button(ui, "View all").clicked() {
                        view_all = true;
                    }
                });
            });
            ui.add_space(8.0);
            let gap = 10.0;
            let avail = ui.available_width();
            let slot_w = ((avail - gap * 2.0) / 3.0).floor().max(150.0);
            let thumb_w = slot_w - 14.0;
            let thumb_h = thumb_w * 9.0 / 16.0;
            let slot_h = thumb_h + 14.0 + 40.0;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(gap, gap);
                for entry in &recent {
                    let tex = match self.thumbs.get(&entry.path) {
                        Some(ThumbState::Ready(t)) => Some(t.clone()),
                        _ => None,
                    };
                    let kind_col = kind_color(&entry.meta.kind);
                    let short = kind_short(&entry.meta.kind);
                    let (rect, resp) =
                        ui.allocate_exact_size(Vec2::new(slot_w, slot_h), egui::Sense::click());
                    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                    let hover = resp.hovered();
                    let p = ui.painter_at(rect);
                    p.rect_filled(
                        rect,
                        CornerRadius::same(13),
                        if hover { CARD_HI } else { CARD },
                    );
                    p.rect_stroke(
                        rect,
                        CornerRadius::same(13),
                        Stroke::new(
                            1.0_f32,
                            if hover { tint(ACCENT, 190) } else { BORDER },
                        ),
                        egui::StrokeKind::Inside,
                    );
                    let thumb_rect = egui::Rect::from_min_size(
                        rect.min + Vec2::new(7.0, 7.0),
                        Vec2::new(thumb_w, thumb_h),
                    );
                    if let Some(t) = &tex {
                        paint_thumb(ui, thumb_rect, t, kind_col, &short);
                    } else {
                        let p = ui.painter_at(rect);
                        p.rect_filled(thumb_rect, CornerRadius::same(9), tint(kind_col, 44));
                        p.rect_stroke(
                            thumb_rect,
                            CornerRadius::same(9),
                            Stroke::new(1.0_f32, tint(kind_col, 150)),
                            egui::StrokeKind::Inside,
                        );
                        p.text(
                            thumb_rect.center(),
                            Align2::CENTER_CENTER,
                            &short,
                            FontId::new(15.0, semibold_family()),
                            lighten(kind_col, 96),
                        );
                    }
                    let p = ui.painter_at(rect);
                    let name_y = thumb_rect.bottom() + 8.0;
                    p.text(
                        egui::pos2(rect.left() + 11.0, name_y),
                        Align2::LEFT_TOP,
                        &entry.meta.file_name,
                        FontId::new(11.8, semibold_family()),
                        TEXT,
                    );
                    p.text(
                        egui::pos2(rect.left() + 11.0, name_y + 16.0),
                        Align2::LEFT_TOP,
                        format!(
                            "{} · {} · {}",
                            kind_label(&entry.meta.kind),
                            format_duration(entry.meta.duration_secs),
                            format_size(entry.meta.size_bytes)
                        ),
                        FontId::new(10.5, FontFamily::Proportional),
                        MUTED,
                    );
                    if resp.clicked() {
                        play_recent = Some(entry.clone());
                    }
                }
            });
            if let Some(e) = play_recent {
                self.play_clip(&e.path);
            }
            if view_all {
                self.page = Page::Clips;
            }
        }

        // Offline card
        if let Some(err) = offline {
            ui.add_space(14.0);
            Frame::new()
                .fill(Color32::from_rgb(36, 18, 31))
                .stroke(Stroke::new(1.0_f32, tint(RED, 120)))
                .corner_radius(CornerRadius::same(16))
                .inner_margin(Margin::same(18))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 12.0;
                        let (ir, _) =
                            ui.allocate_exact_size(Vec2::splat(44.0), egui::Sense::hover());
                        ui.painter().circle_filled(ir.center(), 22.0, tint(RED, 52));
                        ui.painter().circle_stroke(
                            ir.center(),
                            21.5,
                            Stroke::new(1.0_f32, tint(RED, 150)),
                        );
                        ui.painter().text(
                            ir.center(),
                            Align2::CENTER_CENTER,
                            "!",
                            FontId::new(20.0, semibold_family()),
                            RED,
                        );
                        let text_w = (ui.available_width() - 310.0).max(150.0);
                        ui.allocate_ui_with_layout(
                            Vec2::new(text_w, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.spacing_mut().item_spacing.y = 3.0;
                                ui.label(label_semibold(16.0, RED, "Capture is offline"));
                                ui.add(
                                    egui::Label::new(RichText::new(&err).size(12.5).color(MUTED))
                                        .wrap(),
                                );
                            },
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ghost_button(ui, "Open settings").clicked() {
                                go_settings = true;
                            }
                            if primary_button(ui, "Retry capture").clicked() {
                                retry = true;
                            }
                        });
                    });
                });
        }
        if retry {
            self.capture_failed = None;
            self.notice(NoticeKind::Info, "Retrying capture…");
        }
        if go_settings {
            self.page = Page::Settings;
        }

        ui.add_space(12.0);

        // Status + hotkeys cards
        let m = self.metrics;
        let encoder_line = match &self.encoder_used {
            Some(e) => format!("{} ({})", e, encoder_tagline(e)),
            None => match &self.probe.lock().unwrap().clone() {
                ProbeState::Pending => "Probing encoders…".to_string(),
                ProbeState::Done(e) => format!("{e} (starting…)"),
                ProbeState::Failed(_) => "None available".to_string(),
            },
        };
        let audio_line = audio_text(&self.audio.status()).0;
        let hk = self.hotkey_status.lock().map(|s| s.clone()).unwrap_or_default();
        ui.columns(2, |cols| {
            card(&mut cols[0], |ui| {
                section_title(ui, "Capture status");
                ui.spacing_mut().item_spacing.y = 6.5;
                kv(ui, "Encoder", &encoder_line);
                kv(ui, "Format", "1920×1080 · 60 fps · H.264");
                kv(
                    ui,
                    "Display",
                    &format!("Display {} of {}", cfg.monitor + 1, monitor_count()),
                );
                kv(ui, "Bitrate", &format!("{} Mbps CBR", cfg.bitrate_mbps));
                kv(ui, "Replay buffer", &format!("{} s on disk", cfg.keep_segments));
                kv(ui, "Desktop audio", &audio_line);
                kv(
                    ui,
                    "CPU",
                    &format!("{:.1}% (Starry + ffmpeg, all cores)", m.cpu_pct),
                );
                kv(
                    ui,
                    "Memory",
                    &format!(
                        "{:.0} MB (Starry {:.0} + ffmpeg {:.0})",
                        m.total_ram_mb(),
                        m.own_ram_mb,
                        m.ffmpeg_ram_mb
                    ),
                );
            });
            card(&mut cols[1], |ui| {
                section_title(ui, "Hotkeys");
                hotkey_rows(ui, &hk, &cfg);
                ui.add_space(12.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Change them in Settings › Clips & hotkeys. Hotkeys work while Starry is minimized or in the background.",
                        )
                        .size(12.0)
                        .color(MUTED),
                    )
                    .wrap(),
                );
            });
        });
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 7.0;
            let (r, _) = ui.allocate_exact_size(Vec2::splat(7.0), egui::Sense::hover());
            ui.painter().circle_filled(r.center(), 2.5, DIM);
            ui.label(
                RichText::new("Audio records what your speakers play through system loopback. Microphones are not recorded.")
                    .size(11.5)
                    .color(DIM),
            );
        });
    }

    fn draw_clips(&mut self, ui: &mut egui::Ui) {
        let clips = self.clips.clone();
        let clips_dir = self.cfg.clips_dir.clone();
        let cfg = self.cfg.clone();
        let mut action: Option<ClipAction> = None;
        let mut refresh = false;
        let mut open_dir = false;
        let total_bytes: u64 = clips.iter().map(|c| c.meta.size_bytes).sum();

        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.label(label_semibold(25.0, TEXT, "Clips"));
                let summary = if clips.is_empty() {
                    format!("No clips saved yet · {clips_dir}")
                } else {
                    format!(
                        "{} clip{} · {} total · {}",
                        clips.len(),
                        if clips.len() == 1 { "" } else { "s" },
                        format_size(total_bytes),
                        clips_dir
                    )
                };
                ui.add(
                    egui::Label::new(RichText::new(summary).size(12.5).color(MUTED)).truncate(),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ghost_button(ui, "Open folder").clicked() {
                    open_dir = true;
                }
                if ghost_button(ui, "Refresh").clicked() {
                    refresh = true;
                }
            });
        });
        ui.add_space(16.0);

        if clips.is_empty() {
            Frame::new()
                .fill(CARD)
                .stroke(Stroke::new(1.0_f32, BORDER))
                .corner_radius(CornerRadius::same(18))
                .inner_margin(Margin::symmetric(24, 46))
                .show(ui, |ui| {
                    ui.set_min_width((ui.available_width() - 2.0).max(100.0));
                    ui.vertical_centered(|ui| {
                        let (r, _) =
                            ui.allocate_exact_size(Vec2::splat(68.0), egui::Sense::hover());
                        ui.painter().circle_filled(r.center(), 34.0, tint(ACCENT, 36));
                        ui.painter().circle_stroke(
                            r.center(),
                            33.5,
                            Stroke::new(1.0_f32, tint(ACCENT, 96)),
                        );
                        let c = r.center() + Vec2::new(2.5, 0.0);
                        ui.painter().add(egui::Shape::convex_polygon(
                            vec![
                                c + Vec2::new(-7.5, -10.0),
                                c + Vec2::new(11.0, 0.0),
                                c + Vec2::new(-7.5, 10.0),
                            ],
                            tint(ACCENT, 235),
                            Stroke::NONE,
                        ));
                        ui.add_space(16.0);
                        ui.label(label_semibold(18.0, TEXT, "Nothing saved yet"));
                        ui.add_space(3.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Press a hotkey while Starry is capturing — the clip lands here a moment later.",
                                )
                                .size(13.0)
                                .color(MUTED),
                            )
                            .wrap(),
                        );
                        ui.add_space(18.0);
                        let mut hints: Vec<(String, String)> = cfg
                            .clips
                            .iter()
                            .map(|s| {
                                (
                                    chord_or_unset(&s.hotkey).to_string(),
                                    format!("{} s", s.duration_secs),
                                )
                            })
                            .collect();
                        hints.push((
                            chord_or_unset(&cfg.long_hotkey).to_string(),
                            "record".into(),
                        ));
                        hint_pills(ui, &hints);
                    });
                });
        } else {
            for entry in &clips {
                self.ensure_thumbnail(entry);
                let thumb = match self.thumbs.get(&entry.path) {
                    Some(ThumbState::Ready(t)) => Some(t.clone()),
                    _ => None,
                };
                let confirming = self.confirm_delete.as_deref() == Some(entry.path.as_path());
                if let Some(a) = clip_row(ui, entry, confirming, thumb.as_ref()) {
                    action = Some(a);
                }
                ui.add_space(8.0);
            }
        }

        if refresh {
            self.refresh_clips();
            self.confirm_delete = None;
        }
        if open_dir {
            let dir = PathBuf::from(clips_dir.trim());
            let _ = fs::create_dir_all(&dir);
            open_folder(&dir);
        }
        match action {
            Some(ClipAction::Play(e)) => self.play_clip(&e.path),
            Some(ClipAction::Folder(e)) => show_in_folder(&e.path),
            Some(ClipAction::AskDelete(p)) => self.confirm_delete = Some(p),
            Some(ClipAction::CancelDelete) => self.confirm_delete = None,
            Some(ClipAction::ConfirmDelete(e)) => {
                self.confirm_delete = None;
                match delete_clip(&e) {
                    Ok(()) => {
                        self.notice(NoticeKind::Good, format!("Deleted {}", e.meta.file_name));
                        self.refresh_clips();
                    }
                    Err(err) => self.notice(NoticeKind::Error, format!("Delete failed: {err}")),
                }
            }
            None => {}
        }
    }

    fn draw_settings(&mut self, ui: &mut egui::Ui) {
        let is_recording = self.recording.is_some();
        let mut run_wizard = false;
        let mut save = false;
        let mut revert = false;

        ui.label(label_semibold(25.0, TEXT, "Settings"));
        ui.add_space(2.0);
        ui.label(
            RichText::new("Capture changes restart the replay buffer when you save.")
                .size(12.5)
                .color(MUTED),
        );
        if is_recording {
            ui.label(
                RichText::new("A long recording is in progress — saving capture changes is locked until you stop it.")
                    .size(12.5)
                    .color(AMBER),
            );
        }
        ui.add_space(12.0);

        let mon_count = monitor_count();
        card(ui, |ui| {
            section_title(ui, "Capture");
            ui.horizontal(|ui| {
                ui.label(RichText::new("Display").size(13.0).color(MUTED));
                ui.add_space(6.0);
                egui::ComboBox::from_id_salt("set_monitor")
                    .selected_text(format!("Display {}", self.cfg.monitor + 1))
                    .width(150.0)
                    .show_ui(ui, |ui| {
                        for i in 0..mon_count {
                            ui.selectable_value(&mut self.cfg.monitor, i, format!("Display {}", i + 1));
                        }
                    });
                ui.label(
                    RichText::new("Captured at 1920×1080 and letterboxed if the display has another shape.")
                        .size(12.0)
                        .color(MUTED),
                );
            });
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Bitrate").size(13.0).color(MUTED));
                ui.add(egui::Slider::new(&mut self.cfg.bitrate_mbps, 10..=40).suffix(" Mbps"));
                ui.label(
                    RichText::new("Higher looks sharper; files are bigger.")
                        .size(12.0)
                        .color(MUTED),
                );
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new("Buffer").size(13.0).color(MUTED));
                ui.add(
                    egui::Slider::new(&mut self.cfg.keep_segments, 60..=300)
                        .step_by(15.0)
                        .suffix(" s"),
                );
                ui.label(
                    RichText::new("How far back clips can reach. Stored on disk, not in RAM.")
                        .size(12.0)
                        .color(MUTED),
                );
            });
        });
        ui.add_space(10.0);

        // Clips & hotkeys
        let hk = self.hotkey_status.lock().map(|s| s.clone()).unwrap_or_default();
        card(ui, |ui| {
            section_title(ui, "Clips & hotkeys");
            clip_keys_editor(
                ui,
                &mut self.cfg.clips,
                &mut self.cfg.long_hotkey,
                &mut self.chord_capture,
                &hk,
                Some(&self.saved_cfg),
            );
        });
        ui.add_space(10.0);

        // FFmpeg
        let mut ff_text = self.cfg.ffmpeg_path.clone().unwrap_or_default();
        let ff_found = self.ffmpeg.as_ref().map(|p| p.display().to_string());
        card(ui, |ui| {
            section_title(ui, "FFmpeg");
            ui.add(
                egui::Label::new(
                    RichText::new(format!(
                        "Starry captures and encodes with FFmpeg. Leave empty to auto-detect {} beside the Starry executable, on PATH, or via the STARRY_FFMPEG variable.",
                        platform::FFMPEG_EXE
                    ))
                        .size(12.0)
                        .color(MUTED),
                )
                .wrap(),
            );
            ui.add_space(4.0);
            let field_w = (ui.available_width() - 110.0).max(120.0);
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut ff_text)
                        .desired_width(field_w)
                        .hint_text("Auto-detect"),
                );
                if ghost_button(ui, "Browse…").clicked() {
                    let dialog = rfd::FileDialog::new()
                        .set_title(format!("Select {}", platform::FFMPEG_EXE));
                    #[cfg(windows)]
                    let dialog = dialog.add_filter("ffmpeg", &["exe"]);
                    if let Some(p) = dialog.pick_file() {
                        ff_text = p.to_string_lossy().to_string();
                    }
                }
            });
            let (status, col) = match &ff_found {
                Some(p) => (format!("In use: {p}"), GREEN),
                None => ("Not found — capture cannot start without it.".to_string(), AMBER),
            };
            ui.label(RichText::new(status).size(12.0).color(col));
        });
        self.cfg.ffmpeg_path = if ff_text.trim().is_empty() {
            None
        } else {
            Some(ff_text.trim().to_string())
        };
        ui.add_space(10.0);

        // Clips folder
        card(ui, |ui| {
            section_title(ui, "Clips folder");
            let field_w = (ui.available_width() - 190.0).max(120.0);
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.cfg.clips_dir).desired_width(field_w));
                if ghost_button(ui, "Browse…").clicked() {
                    let start = existing_dir(Path::new(self.cfg.clips_dir.trim()));
                    if let Some(d) = rfd::FileDialog::new()
                        .set_title("Choose clips folder")
                        .set_directory(start)
                        .pick_folder()
                    {
                        self.cfg.clips_dir = d.to_string_lossy().to_string();
                    }
                }
                if ghost_button(ui, "Open").clicked() {
                    let p = PathBuf::from(self.cfg.clips_dir.trim());
                    let _ = fs::create_dir_all(&p);
                    open_folder(&p);
                }
            });
            ui.label(
                RichText::new("MP4 clips and their .meta.json sidecars live here. They play in any normal video player.")
                    .size(12.0)
                    .color(MUTED),
            );
        });
        ui.add_space(10.0);

        // File names
        card(ui, |ui| {
            section_title(ui, "File names");
            ui.add(
                egui::Label::new(
                    RichText::new("How Starry names every saved MP4. Tokens: {game}, {date}, {time}, {timestamp}, {kind} — {kind} is clip<N> for a clip and recording for a long recording. The .mp4 and .mp4.meta.json extensions are added automatically.")
                        .size(12.0)
                        .color(MUTED),
                )
                .wrap(),
            );
            ui.add_space(6.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.cfg.filename_format)
                    .desired_width(ui.available_width())
                    .hint_text(DEFAULT_FILENAME_FORMAT),
            );
            ui.add_space(5.0);
            match validate_filename_format(&self.cfg.filename_format) {
                Ok(()) => {
                    let ex = format!(
                        "{}.mp4",
                        base_name_for(&self.cfg.filename_format, "Valorant", "clip15")
                    );
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Example").size(12.0).color(MUTED));
                        ui.add(
                            egui::Label::new(
                                RichText::new(ex)
                                    .font(FontId::new(12.2, FontFamily::Monospace))
                                    .color(TEAL),
                            )
                            .truncate(),
                        );
                    });
                }
                Err(e) => {
                    ui.label(RichText::new(e).size(12.0).color(RED));
                }
            }
        });
        ui.add_space(10.0);

        // App behaviour (tray, autostart)
        card(ui, |ui| {
            section_title(ui, "App");
            if platform::TRAY_SUPPORTED {
                ui.horizontal(|ui| {
                    ui.label(label_semibold(13.0, TEXT, "Keep running in the tray"));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        toggle(ui, &mut self.cfg.minimize_to_tray);
                    });
                });
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Closing the window hides Starry to the notification area. Hotkeys and the tray menu keep working; use Quit in the tray menu to exit.",
                        )
                        .size(12.0)
                        .color(MUTED),
                    )
                    .wrap(),
                );
                ui.add_space(10.0);
            }
            ui.horizontal(|ui| {
                ui.label(label_semibold(13.0, TEXT, "Start with login"));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    toggle(ui, &mut self.cfg.start_with_login);
                });
            });
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Launch Starry automatically when you sign in, so the replay buffer is warm before you start playing.",
                    )
                    .size(12.0)
                    .color(MUTED),
                )
                .wrap(),
            );
        });
        ui.add_space(10.0);

        // About & setup
        let audio_line = audio_text(&self.audio.status());
        let encoder_line = self
            .encoder_used
            .clone()
            .unwrap_or_else(|| "not started".into());
        let version = env!("CARGO_PKG_VERSION");
        let ffmpeg_line = self
            .ffmpeg
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "not found".to_string());
        let config_dir = crate::config::appdata_dir();
        let diag = format!(
            "Starry {version}\nPlatform: {}\nEncoder: {encoder_line}\nFFmpeg: {ffmpeg_line}\nAudio: {}\nConfig: {}\nClips folder: {}",
            platform::PLATFORM_NAME,
            audio_line.0,
            config_dir.display(),
            self.cfg.clips_dir,
        );
        let mut copy_diag = false;
        let mut open_github = false;
        let mut open_config = false;
        card(ui, |ui| {
            section_title(ui, "About & setup");
            kv(ui, "Version", version);
            kv(ui, "Platform", platform::PLATFORM_NAME);
            kv(ui, "Format", "1920×1080 · 60 fps · H.264 + AAC");
            kv(ui, "Encoder", &encoder_line);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Audio").size(12.5).color(MUTED));
                ui.add(
                    egui::Label::new(
                        RichText::new(&audio_line.0).size(12.5).color(audio_line.1),
                    )
                    .truncate(),
                );
            });
            ui.label(
                RichText::new("System audio only — microphones are not recorded.")
                    .size(12.0)
                    .color(MUTED),
            );
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if ghost_button(ui, "Copy diagnostics").clicked() {
                    copy_diag = true;
                }
                if ghost_button(ui, "Open GitHub").clicked() {
                    open_github = true;
                }
                if ghost_button(ui, "Open config folder").clicked() {
                    open_config = true;
                }
            });
            ui.add_space(6.0);
            if ghost_button(ui, "Run setup wizard again").clicked() {
                run_wizard = true;
            }
        });
        if copy_diag {
            ui.ctx().copy_text(diag);
            self.notice(NoticeKind::Good, "Diagnostics copied to clipboard.");
        }
        if open_github {
            open_url(REPO_URL);
        }
        if open_config {
            let _ = fs::create_dir_all(&config_dir);
            open_folder(&config_dir);
        }
        ui.add_space(12.0);

        let dirty = self.cfg != self.saved_cfg;
        ui.horizontal(|ui| {
            if primary_button(ui, "Save changes").clicked() {
                save = true;
            }
            if button_ex(ui, "Revert", Btn::Ghost, dirty, 90.0, 36.0).clicked() {
                revert = true;
            }
            if dirty {
                ui.label(label_semibold(12.0, AMBER, "Unsaved changes"));
            } else {
                ui.label(RichText::new("All settings saved.").size(12.0).color(MUTED));
            }
        });

        if save {
            self.apply_settings();
        }
        if revert {
            self.cfg = self.saved_cfg.clone();
            self.chord_capture = None;
            self.notice(NoticeKind::Info, "Changes reverted.");
        }
        if run_wizard {
            self.open_wizard();
        }
    }

    // -------------------------------------------------------------- UI: wizard

    fn draw_wizard(&mut self, ctx: &egui::Context) {
        let Some(mut w) = self.wizard.take() else {
            return;
        };
        let mut finished = false;
        let mut cancelled = false;
        let mut next = false;
        let mut back = false;
        let mut finish = false;
        let mut browse = false;
        let mut use_default = false;
        let probe_state = self.probe.lock().unwrap().clone();
        let ff_found = self.ffmpeg.as_ref().map(|p| p.display().to_string());
        let audio_st = audio_text(&self.audio.status());
        let rerun = self.cfg.setup_complete;
        let keep_segments = self.cfg.keep_segments;
        let hk_status = self.hotkey_status.lock().map(|s| s.clone()).unwrap_or_default();

        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG))
            .show(ctx, |ui| {
                paint_background(ui);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let rect = ui.max_rect();
                        let card_w = (rect.width() - 48.0).clamp(360.0, 760.0);
                        let side = ((rect.width() - card_w) * 0.5).max(12.0);
                        // Measure the window, not the scrollable content (which reports an unbounded height).
                        let view_h = ctx.screen_rect().height();
                        let top_pad = ((view_h - 760.0) * 0.30).clamp(10.0, 48.0);
                        ui.add_space(top_pad);
                        ui.horizontal(|ui| {
                            ui.add_space(side);
                            ui.allocate_ui_with_layout(
                                Vec2::new(card_w, 0.0),
                                egui::Layout::top_down(egui::Align::Min),
                                |ui| {
                                    // Brand row above the card
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 11.0;
                                        let (r, _) = ui.allocate_exact_size(
                                            Vec2::splat(38.0),
                                            egui::Sense::hover(),
                                        );
                                        paint_logo_badge(ui.painter(), r);
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 1.0;
                                            ui.label(label_semibold(18.0, TEXT, "STARRY"));
                                            ui.label(
                                                RichText::new(if rerun {
                                                    "Setup wizard"
                                                } else {
                                                    "First-time setup"
                                                })
                                                .size(11.0)
                                                .color(MUTED),
                                            );
                                        });
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if rerun
                                                    && button_ex(ui, "Close", Btn::Ghost, true, 78.0, 32.0)
                                                        .clicked()
                                                {
                                                    cancelled = true;
                                                }
                                                ui.add_space(4.0);
                                                ui.label(
                                                    RichText::new(format!(
                                                        "Step {} of 5",
                                                        w.step + 1
                                                    ))
                                                    .size(11.5)
                                                    .color(DIM),
                                                );
                                            },
                                        );
                                    });
                                    ui.add_space(12.0);

                                    let inner_w = (card_w - 60.0).max(200.0);
                                    Frame::new()
                                        .fill(Color32::from_rgb(13, 19, 39))
                                        .stroke(Stroke::new(1.0_f32, BORDER))
                                        .corner_radius(CornerRadius::same(22))
                                        .inner_margin(Margin::symmetric(30, 26))
                                        .shadow(egui::epaint::Shadow {
                                            offset: [0, 14],
                                            blur: 44,
                                            spread: 0,
                                            color: Color32::from_rgba_unmultiplied(0, 0, 0, 120),
                                        })
                                        .show(ui, |ui| {
                                            ui.set_min_width(inner_w);
                                            paint_stepper(ui, inner_w, w.step);
                                            ui.add_space(20.0);
                                            ui.allocate_ui_with_layout(
                                                Vec2::new(inner_w, 0.0),
                                                egui::Layout::top_down(egui::Align::Min),
                                                |ui| {
                                                    ui.set_min_height(334.0);
                                                    match w.step {
                                                        0 => wizard_welcome(ui, inner_w, &w),
                                                        1 => wizard_capture(
                                                            ui,
                                                            inner_w,
                                                            &mut w,
                                                            &probe_state,
                                                            &ff_found,
                                                            &audio_st,
                                                        ),
                                                        2 => wizard_clips(
                                                            ui,
                                                            inner_w,
                                                            &mut w,
                                                            &mut self.chord_capture,
                                                            &hk_status,
                                                        ),
                                                        3 => wizard_folder(
                                                            ui,
                                                            inner_w,
                                                            &mut w,
                                                            &mut browse,
                                                            &mut use_default,
                                                        ),
                                                        _ => wizard_ready(
                                                            ui,
                                                            inner_w,
                                                            &w,
                                                            &probe_state,
                                                            &audio_st,
                                                            keep_segments,
                                                        ),
                                                    }
                                                },
                                            );

                                            if let Some(err) = &w.error {
                                                ui.add_space(12.0);
                                                Frame::new()
                                                    .fill(Color32::from_rgb(46, 22, 35))
                                                    .stroke(Stroke::new(1.0_f32, tint(RED, 130)))
                                                    .corner_radius(CornerRadius::same(12))
                                                    .inner_margin(Margin::symmetric(14, 10))
                                                    .show(ui, |ui| {
                                                        ui.set_min_width((inner_w - 30.0).max(80.0));
                                                        ui.horizontal(|ui| {
                                                            let (r, _) = ui.allocate_exact_size(
                                                                Vec2::splat(8.0),
                                                                egui::Sense::hover(),
                                                            );
                                                            ui.painter().circle_filled(
                                                                r.center(),
                                                                4.0,
                                                                RED,
                                                            );
                                                            ui.add(
                                                                egui::Label::new(
                                                                    RichText::new(err)
                                                                        .size(12.5)
                                                                        .color(TEXT),
                                                                )
                                                                .wrap(),
                                                            );
                                                        });
                                                    });
                                            }

                                            ui.add_space(20.0);
                                            ui.horizontal(|ui| {
                                                if button_ex(
                                                    ui,
                                                    "Back",
                                                    Btn::Ghost,
                                                    w.step > 0,
                                                    108.0,
                                                    44.0,
                                                )
                                                .clicked()
                                                {
                                                    back = true;
                                                }
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(egui::Align::Center),
                                                    |ui| {
                                                        let label = match w.step {
                                                            0 => "Get started",
                                                            1 | 2 | 3 => "Continue",
                                                            _ => "Start Starry",
                                                        };
                                                        if button_ex(
                                                            ui,
                                                            label,
                                                            Btn::Primary,
                                                            true,
                                                            178.0,
                                                            44.0,
                                                        )
                                                        .clicked()
                                                        {
                                                            if w.step >= 4 {
                                                                finish = true;
                                                            } else {
                                                                next = true;
                                                            }
                                                        }
                                                    },
                                                );
                                            });
                                        });

                                    ui.add_space(16.0);
                                    ui.vertical_centered(|ui| {
                                        ui.label(
                                            RichText::new(
                                                concat!(
                                                    "Starry v",
                                                    env!("CARGO_PKG_VERSION"),
                                                    " · 1080p60 instant replay · clips save as standard MP4 files"
                                                ),
                                            )
                                            .size(11.0)
                                            .color(DIM),
                                        );
                                    });
                                    ui.add_space(12.0);
                                },
                            );
                        });
                    });
            });

        if browse {
            let start = existing_dir(Path::new(w.clips_dir.trim()));
            if let Some(dir) = rfd::FileDialog::new()
                .set_title("Choose clips folder")
                .set_directory(start)
                .pick_folder()
            {
                w.clips_dir = dir.to_string_lossy().to_string();
            }
        }
        if use_default {
            w.clips_dir = default_clips_dir().to_string_lossy().to_string();
        }
        if next && w.step < 4 {
            w.step += 1;
            w.error = None;
            self.chord_capture = None;
        }
        if back && w.step > 0 {
            w.step -= 1;
            w.error = None;
            self.chord_capture = None;
        }
        if finish {
            match self.finish_wizard(&mut w) {
                Ok(()) => finished = true,
                Err(e) => w.error = Some(e),
            }
        }
        if cancelled {
            self.chord_capture = None;
        }
        if !finished && !cancelled {
            self.wizard = Some(w);
        }
    }
}

impl eframe::App for StarryApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Closing the window hides Starry in the tray while capture keeps running.
        if ctx.input(|i| i.viewport().close_requested())
            && self.cfg.minimize_to_tray
            && self.tray.is_some()
            && !self.allow_close
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            if !self.tray_hidden_once {
                self.tray_hidden_once = true;
                if let Some(tray) = &self.tray {
                    tray.send(TrayCmd::Notify(
                        "Starry is still running".into(),
                        "Hotkeys keep working. Click the tray icon to reopen, or right-click it for clips, recording and Quit.".into(),
                    ));
                }
            }
        }
        self.tick(ctx);
        self.handle_chord_input(ctx);
        if self.wizard.is_some() {
            self.draw_wizard(ctx);
        } else {
            self.draw_top_bar(ctx);
            self.draw_notice_bar(ctx);
            self.draw_sidebar(ctx);
            egui::CentralPanel::default()
                .frame(Frame::new().fill(BG))
                .show(ctx, |ui| {
                    paint_background(ui);
                    let page = self.page;
                    Frame::new()
                        .inner_margin(Margin::symmetric(28, 18))
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .auto_shrink([false, false])
                                .show(ui, |ui| match page {
                                    Page::Home => self.draw_home(ui),
                                    Page::Clips => self.draw_clips(ui),
                                    Page::Settings => self.draw_settings(ui),
                                });
                        });
                });
        }
    }
}

impl Drop for StarryApp {
    fn drop(&mut self) {
        if let Some(mut child) = self.play_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(mut rec) = self.recording.take() {
            rec.dumper.take();
            let _ = fs::remove_dir_all(&rec.stage_dir);
        }
        self.capture = None;
        self.audio.stop();
    }
}

// ------------------------------------------------------------------ widgets

const SEMIBOLD: &str = "starry-semibold";

static FONTS_READY: AtomicBool = AtomicBool::new(false);

fn semibold_family() -> FontFamily {
    if FONTS_READY.load(Ordering::Relaxed) {
        FontFamily::Name(SEMIBOLD.into())
    } else {
        FontFamily::Proportional
    }
}

fn label_semibold(size: f32, color: Color32, text: &str) -> RichText {
    RichText::new(text)
        .font(FontId::new(size, semibold_family()))
        .color(color)
}

fn tint(c: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), alpha)
}

fn lighten(c: Color32, add: u8) -> Color32 {
    Color32::from_rgb(
        c.r().saturating_add(add),
        c.g().saturating_add(add),
        c.b().saturating_add(add),
    )
}

fn card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    let w = ui.available_width();
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(CornerRadius::same(16))
        .inner_margin(Margin::same(18))
        .show(ui, |ui| {
            ui.set_min_width((w - 38.0).max(80.0));
            add(ui);
        });
}

fn section_title(ui: &mut egui::Ui, text: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let (r, _) = ui.allocate_exact_size(Vec2::new(3.0, 12.0), egui::Sense::hover());
        ui.painter().rect_filled(r, CornerRadius::same(2), ACCENT);
        ui.label(label_semibold(11.0, MUTED, &text.to_uppercase()));
    });
    ui.add_space(10.0);
}

fn kv(ui: &mut egui::Ui, k: &str, v: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let (r, _) = ui.allocate_exact_size(Vec2::new(94.0, 17.0), egui::Sense::hover());
        ui.painter().text(
            r.left_center(),
            Align2::LEFT_CENTER,
            k,
            FontId::proportional(12.3),
            MUTED,
        );
        ui.add(egui::Label::new(label_semibold(12.3, TEXT, v)).truncate());
    });
}

fn hotkey_rows(ui: &mut egui::Ui, st: &HotkeyStatus, cfg: &Config) {
    let mut rows: Vec<(Hotkey, String, String)> = cfg
        .clips
        .iter()
        .enumerate()
        .map(|(i, slot)| {
            (
                Hotkey::Clip(i),
                slot.hotkey.clone(),
                format!("Save {} s clip", slot.duration_secs),
            )
        })
        .collect();
    rows.push((
        Hotkey::ToggleLong,
        cfg.long_hotkey.clone(),
        "Start / stop recording".into(),
    ));
    let key_font = FontId::new(11.5, FontFamily::Monospace);
    let stat_font = FontId::new(11.0, semibold_family());
    let label_font = FontId::proportional(12.5);
    for (hk, chord, label) in rows {
        let unset = chord.is_empty();
        let spec = if unset {
            "Not set".to_string()
        } else {
            chord
        };
        let (rect, _) = ui.allocate_exact_size(
            Vec2::new(ui.available_width(), 32.0),
            egui::Sense::hover(),
        );
        let p = ui.painter_at(rect);
        let cy = rect.center().y;
        let mut x = rect.left();
        for (i, part) in spec.split('+').enumerate() {
            if i > 0 {
                p.text(
                    egui::pos2(x + 5.0, cy),
                    Align2::CENTER_CENTER,
                    "+",
                    FontId::proportional(11.0),
                    DIM,
                );
                x += 11.0;
            }
            let tw = p
                .layout_no_wrap(part.to_string(), key_font.clone(), TEXT)
                .size()
                .x;
            let w = (tw + 14.0).max(26.0);
            let cap =
                egui::Rect::from_min_size(egui::pos2(x, cy - 11.0), Vec2::new(w, 22.0));
            p.rect_filled(
                cap.translate(Vec2::new(0.0, 1.5)),
                CornerRadius::same(6),
                Color32::from_rgb(11, 17, 35),
            );
            p.rect_filled(cap, CornerRadius::same(6), Color32::from_rgb(29, 41, 75));
            p.rect_stroke(
                cap,
                CornerRadius::same(6),
                Stroke::new(1.0_f32, Color32::from_rgb(62, 82, 140)),
                egui::StrokeKind::Inside,
            );
            p.text(
                cap.center(),
                Align2::CENTER_CENTER,
                part,
                key_font.clone(),
                Color32::from_rgb(226, 234, 255),
            );
            x += w + 5.0;
        }
        p.text(
            egui::pos2(x + 7.0, cy),
            Align2::LEFT_CENTER,
            &label,
            label_font.clone(),
            MUTED,
        );
        let (stext, scol, sdot) = if unset {
            ("not set", DIM, None)
        } else if !st.ready {
            ("registering…", DIM, None)
        } else {
            match st.state_of(hk) {
                HotkeyState::Active => ("active", GREEN, Some(GREEN)),
                HotkeyState::Failed => ("in use", AMBER, Some(AMBER)),
                HotkeyState::Paused => ("paused", DIM, None),
                HotkeyState::Pending => ("registering…", DIM, None),
            }
        };
        let sw = p
            .layout_no_wrap(stext.to_string(), stat_font.clone(), scol)
            .size()
            .x;
        p.text(
            egui::pos2(rect.right() - 2.0, cy),
            Align2::RIGHT_CENTER,
            stext,
            stat_font.clone(),
            scol,
        );
        if let Some(dc) = sdot {
            p.circle_filled(egui::pos2(rect.right() - 2.0 - sw - 8.0, cy), 2.8, dc);
        }
    }
}

fn chip(ui: &mut egui::Ui, tone: Color32, text: impl Into<String>, pulse: bool, warn: bool) {
    let text: String = text.into();
    let font = FontId::new(11.8, semibold_family());
    let w_text = ui
        .painter()
        .layout_no_wrap(text.clone(), font.clone(), TEXT)
        .size()
        .x;
    let w = w_text + 36.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 27.0), egui::Sense::hover());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, CornerRadius::same(14), tint(tone, if warn { 32 } else { 20 }));
    p.rect_stroke(
        rect,
        CornerRadius::same(14),
        Stroke::new(1.0_f32, tint(tone, if warn { 120 } else { 66 })),
        egui::StrokeKind::Inside,
    );
    paint_status_dot(ui, egui::pos2(rect.left() + 14.0, rect.center().y), 3.1, tone, pulse);
    let tcol = if warn {
        Color32::from_rgb(255, 238, 198)
    } else {
        TEXT
    };
    p.text(
        egui::pos2(rect.left() + 25.0, rect.center().y),
        Align2::LEFT_CENTER,
        &text,
        font,
        tcol,
    );
}

// ------------------------------------------------------------------ buttons

#[derive(Clone, Copy, PartialEq, Eq)]
enum Btn {
    Primary,
    Ghost,
    Danger,
    Violet,
    Subtle,
}

fn button_ex(
    ui: &mut egui::Ui,
    text: &str,
    kind: Btn,
    enabled: bool,
    min_w: f32,
    height: f32,
) -> egui::Response {
    let font_size = if height >= 40.0 { 14.0 } else { 12.8 };
    let font = FontId::new(font_size, semibold_family());
    let pad_x = if height >= 40.0 { 20.0 } else { 16.0 };
    let tw = ui
        .painter()
        .layout_no_wrap(text.to_string(), font.clone(), Color32::WHITE)
        .size()
        .x;
    let w = (tw + pad_x * 2.0).max(min_w);
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, height), sense);
    let hovered = enabled && resp.hovered();
    let pressed = enabled && resp.is_pointer_button_down_on();

    let mut glow: Option<Color32> = None;
    let (fill, border, txt) = match kind {
        Btn::Primary => {
            if !enabled {
                (Color32::from_rgb(22, 30, 55), BORDER_SOFT, DIM)
            } else if pressed {
                (Color32::from_rgb(52, 84, 208), ACCENT_DIM, Color32::WHITE)
            } else if hovered {
                glow = Some(tint(ACCENT, 80));
                (
                    Color32::from_rgb(98, 136, 255),
                    Color32::from_rgb(176, 196, 255),
                    Color32::WHITE,
                )
            } else {
                glow = Some(tint(ACCENT, 44));
                (
                    Color32::from_rgb(78, 114, 242),
                    Color32::from_rgb(142, 168, 255),
                    Color32::WHITE,
                )
            }
        }
        Btn::Ghost => {
            if !enabled {
                (CARD, BORDER_SOFT, DIM)
            } else if pressed {
                (Color32::from_rgb(24, 36, 70), ACCENT, TEXT)
            } else if hovered {
                (
                    Color32::from_rgb(30, 43, 82),
                    Color32::from_rgb(78, 104, 178),
                    Color32::WHITE,
                )
            } else {
                (CARD_HI, BORDER, TEXT)
            }
        }
        Btn::Danger => {
            if !enabled {
                (Color32::from_rgb(40, 24, 37), BORDER_SOFT, DIM)
            } else if pressed {
                (Color32::from_rgb(122, 36, 52), RED, Color32::WHITE)
            } else if hovered {
                glow = Some(tint(RED, 68));
                (
                    Color32::from_rgb(188, 62, 82),
                    Color32::from_rgb(255, 172, 180),
                    Color32::WHITE,
                )
            } else {
                glow = Some(tint(RED, 36));
                (
                    Color32::from_rgb(156, 46, 64),
                    tint(RED, 222),
                    Color32::WHITE,
                )
            }
        }
        Btn::Violet => {
            if !enabled {
                (Color32::from_rgb(28, 26, 53), BORDER_SOFT, DIM)
            } else if pressed {
                (Color32::from_rgb(78, 58, 178), VIOLET, Color32::WHITE)
            } else if hovered {
                glow = Some(tint(VIOLET, 66));
                (
                    Color32::from_rgb(118, 92, 238),
                    Color32::from_rgb(208, 192, 255),
                    Color32::WHITE,
                )
            } else {
                glow = Some(tint(VIOLET, 38));
                (
                    Color32::from_rgb(98, 74, 214),
                    tint(VIOLET, 222),
                    Color32::WHITE,
                )
            }
        }
        Btn::Subtle => {
            if !enabled {
                (Color32::TRANSPARENT, Color32::TRANSPARENT, DIM)
            } else if pressed {
                (tint(ACCENT, 40), Color32::TRANSPARENT, Color32::WHITE)
            } else if hovered {
                (
                    tint(ACCENT, 24),
                    Color32::TRANSPARENT,
                    Color32::from_rgb(196, 210, 255),
                )
            } else {
                (Color32::TRANSPARENT, Color32::TRANSPARENT, ACCENT)
            }
        }
    };

    let radius = CornerRadius::same((height * 0.28).round() as u8);
    let p = ui.painter_at(rect.expand(10.0));
    if kind == Btn::Subtle {
        if hovered || pressed {
            p.rect_filled(rect, radius, fill);
        }
    } else {
        if let Some(g) = glow {
            p.rect_filled(
                rect.translate(Vec2::new(0.0, 2.5)).expand(1.0),
                CornerRadius::same(radius.nw + 1),
                g,
            );
        }
        p.rect_filled(rect, radius, fill);
        p.rect_stroke(
            rect,
            radius,
            Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );
        if enabled && kind != Btn::Ghost {
            let inset = radius.nw as f32 + 3.0;
            let hl_w = (rect.width() - inset * 2.0).max(0.0);
            if hl_w > 4.0 {
                let hl = egui::Rect::from_min_size(
                    egui::pos2(rect.left() + inset, rect.top() + 1.6),
                    Vec2::new(hl_w, 1.0),
                );
                p.rect_filled(
                    hl,
                    CornerRadius::same(1),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 42),
                );
            }
        }
    }
    p.text(rect.center(), Align2::CENTER_CENTER, text, font, txt);

    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

fn primary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    button_ex(ui, text, Btn::Primary, true, 0.0, 36.0)
}

fn ghost_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    button_ex(ui, text, Btn::Ghost, true, 0.0, 34.0)
}

fn danger_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    button_ex(ui, text, Btn::Danger, true, 0.0, 34.0)
}

// ------------------------------------------------------------------ tiles / rows

fn clip_tile(
    ui: &mut egui::Ui,
    w: f32,
    h: f32,
    numeral: &str,
    title: &str,
    key: &str,
    fill: Color32,
    ready: bool,
    progress: f32,
    sub: &str,
    tone: Color32,
) -> bool {
    let sense = if ready {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), sense);
    let resp = if ready {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    };
    let hovered = ready && resp.hovered();
    let pressed = ready && resp.is_pointer_button_down_on();
    let p = ui.painter_at(rect.expand(10.0));
    let radius = CornerRadius::same(18);
    let base = if ready {
        if pressed {
            fill
        } else if hovered {
            lighten(fill, 22)
        } else {
            fill
        }
    } else {
        Color32::from_rgb(19, 27, 52)
    };
    if ready && hovered {
        p.rect_filled(
            rect.translate(Vec2::new(0.0, 3.0)).expand(1.0),
            radius,
            tint(fill, 120),
        );
    }
    p.rect_filled(rect, radius, base);
    let border = if !ready {
        BORDER
    } else if hovered {
        Color32::from_rgb(218, 229, 255)
    } else {
        lighten(fill, 56)
    };
    p.rect_stroke(
        rect,
        radius,
        Stroke::new(if hovered { 1.4_f32 } else { 1.1_f32 }, border),
        egui::StrokeKind::Inside,
    );
    if ready {
        let sheen = egui::Rect::from_min_size(
            rect.left_top() + Vec2::new(16.0, 1.6),
            Vec2::new((rect.width() - 32.0).max(0.0), 1.0),
        );
        p.rect_filled(
            sheen,
            CornerRadius::same(1),
            Color32::from_rgba_unmultiplied(255, 255, 255, 44),
        );
    }
    // Ghost numeral sits bottom-right, above the progress bar.
    let num_col = if ready {
        Color32::from_rgba_unmultiplied(255, 255, 255, 38)
    } else {
        tint(MUTED, 24)
    };
    let numeral_size = if numeral.len() >= 3 { 36.0 } else { 46.0 };
    p.text(
        rect.right_bottom() + Vec2::new(-16.0, -22.0),
        Align2::RIGHT_BOTTOM,
        numeral,
        FontId::new(numeral_size, semibold_family()),
        num_col,
    );
    p.text(
        rect.left_top() + Vec2::new(18.0, 15.0),
        Align2::LEFT_TOP,
        title,
        FontId::new(18.0, semibold_family()),
        if ready {
            Color32::WHITE
        } else {
            Color32::from_rgb(188, 200, 230)
        },
    );
    // Keycap badge
    let kfont = FontId::new(11.5, FontFamily::Monospace);
    let kw = p
        .layout_no_wrap(key.to_string(), kfont.clone(), Color32::WHITE)
        .size()
        .x;
    let bw = (kw + 18.0).max(36.0);
    let badge = egui::Rect::from_min_size(
        rect.right_top() + Vec2::new(-16.0 - bw, 13.0),
        Vec2::new(bw, 25.0),
    );
    p.rect_filled(
        badge,
        CornerRadius::same(8),
        if ready {
            Color32::from_rgba_unmultiplied(8, 14, 34, 96)
        } else {
            CARD_HI
        },
    );
    p.rect_stroke(
        badge,
        CornerRadius::same(8),
        Stroke::new(
            1.0_f32,
            if ready {
                Color32::from_rgba_unmultiplied(255, 255, 255, 84)
            } else {
                BORDER
            },
        ),
        egui::StrokeKind::Inside,
    );
    p.text(
        badge.center(),
        Align2::CENTER_CENTER,
        key,
        kfont,
        if ready { Color32::WHITE } else { MUTED },
    );
    // Status line
    let sub_y = rect.bottom() - 32.0;
    let dot_c = egui::pos2(rect.left() + 21.0, sub_y);
    if ready {
        paint_status_dot(ui, dot_c, 3.0, tone, false);
    } else {
        p.circle_filled(dot_c, 3.0, tone);
    }
    let sub_font = if ready {
        semibold_family()
    } else {
        FontFamily::Proportional
    };
    let sub_col = if ready {
        Color32::from_rgba_unmultiplied(236, 255, 248, 232)
    } else {
        MUTED
    };
    p.text(
        egui::pos2(rect.left() + 31.0, sub_y),
        Align2::LEFT_CENTER,
        sub,
        FontId::new(12.2, sub_font),
        sub_col,
    );
    // Buffer progress bar
    let track = egui::Rect::from_min_size(
        egui::pos2(rect.left() + 18.0, rect.bottom() - 14.0),
        Vec2::new(rect.width() - 36.0, 4.0),
    );
    p.rect_filled(
        track,
        CornerRadius::same(2),
        if ready {
            Color32::from_rgba_unmultiplied(255, 255, 255, 48)
        } else {
            Color32::from_rgb(30, 42, 76)
        },
    );
    let frac = if ready {
        1.0
    } else {
        progress.clamp(0.0, 1.0)
    };
    if frac > 0.01 {
        let fw = (track.width() * frac).max(4.0);
        let fr = egui::Rect::from_min_size(track.left_top(), Vec2::new(fw, track.height()));
        p.rect_filled(
            fr,
            CornerRadius::same(2),
            if ready {
                Color32::from_rgb(126, 236, 194)
            } else {
                ACCENT
            },
        );
    }
    resp.clicked()
}

/// Pill switch used on the Settings › App card. Returns true when toggled.
fn toggle(ui: &mut egui::Ui, on: &mut bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(44.0, 24.0), egui::Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let changed = resp.clicked();
    if changed {
        *on = !*on;
    }
    let t = ui.ctx().animate_bool_responsive(resp.id, *on);
    let bg = if *on {
        ACCENT
    } else {
        Color32::from_rgb(40, 52, 86)
    };
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(12), bg);
    p.rect_stroke(
        rect,
        CornerRadius::same(12),
        Stroke::new(1.0_f32, if *on { tint(ACCENT, 220) } else { BORDER }),
        egui::StrokeKind::Inside,
    );
    let cx = egui::lerp((rect.left() + 12.0)..=(rect.right() - 12.0), t);
    p.circle_filled(egui::pos2(cx, rect.center().y), 8.5, Color32::WHITE);
    changed
}

/// Paints the clip's decoded thumbnail in `rect` with rounded corners and a
/// small kind pill layered on the lower-left. Used by the library and Home.
fn paint_thumb(ui: &mut egui::Ui, rect: egui::Rect, tex: &TextureHandle, kind_col: Color32, short: &str) {
    let p = ui.painter();
    let shape = egui::epaint::RectShape::filled(rect, CornerRadius::same(10), Color32::WHITE)
        .with_texture(
            tex.id(),
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
        );
    p.add(shape);
    p.rect_stroke(
        rect,
        CornerRadius::same(10),
        Stroke::new(1.0_f32, tint(kind_col, 190)),
        egui::StrokeKind::Inside,
    );
    let pill_w = (short.len() as f32 * 6.4 + 14.0).max(30.0);
    let pill = egui::Rect::from_min_size(
        egui::pos2(rect.left() + 5.0, rect.bottom() - 21.0),
        Vec2::new(pill_w, 16.0),
    );
    p.rect_filled(pill, CornerRadius::same(6), Color32::from_rgba_unmultiplied(6, 9, 20, 205));
    p.text(
        pill.center(),
        Align2::CENTER_CENTER,
        short,
        FontId::new(9.5, semibold_family()),
        lighten(kind_col, 110),
    );
}

/// Badge tone for a clip kind (recording, clip15/30/60, custom clip length).
fn kind_color(kind: &str) -> Color32 {
    match kind {
        "recording" => Color32::from_rgb(196, 62, 86),
        other => match kind_secs(other) {
            Some(15) => TILE_15,
            Some(30) => TILE_30,
            Some(60) => TILE_60,
            Some(_) => ACCENT,
            None => ACCENT,
        },
    }
}

/// Short badge text for a clip kind: "REC", "15 s", "30 s"…
fn kind_short(kind: &str) -> String {
    match kind {
        "recording" => "REC".to_string(),
        other => match kind_secs(other) {
            Some(secs) => format!("{secs} s"),
            None => other.to_string(),
        },
    }
}

fn clip_row(
    ui: &mut egui::Ui,
    entry: &ClipEntry,
    confirming: bool,
    thumb: Option<&TextureHandle>,
) -> Option<ClipAction> {
    let mut action: Option<ClipAction> = None;
    let kind_col = kind_color(&entry.meta.kind);
    let short = kind_short(&entry.meta.kind);
    let kind_col_text = lighten(kind_col, 96);
    Frame::new()
        .fill(if confirming {
            Color32::from_rgb(31, 20, 37)
        } else {
            CARD
        })
        .stroke(Stroke::new(
            1.0_f32,
            if confirming { tint(RED, 120) } else { BORDER },
        ))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            let inner_w = (ui.available_width() - 2.0).max(120.0);
            ui.set_min_width(inner_w);
            ui.allocate_ui_with_layout(
                Vec2::new(inner_w, 56.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if confirming {
                        if danger_button(ui, "Delete forever").clicked() {
                            action = Some(ClipAction::ConfirmDelete(entry.clone()));
                        }
                        if ghost_button(ui, "Cancel").clicked() {
                            action = Some(ClipAction::CancelDelete);
                        }
                        ui.add_space(4.0);
                        ui.label(label_semibold(12.0, AMBER, "Delete this clip permanently?"));
                    } else {
                        if ghost_button(ui, "Delete").clicked() {
                            action = Some(ClipAction::AskDelete(entry.path.clone()));
                        }
                        if ghost_button(ui, "Show in folder").clicked() {
                            action = Some(ClipAction::Folder(entry.clone()));
                        }
                        if primary_button(ui, "Play").clicked() {
                            action = Some(ClipAction::Play(entry.clone()));
                        }
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if let Some(tex) = thumb {
                            let (brect, _) = ui
                                .allocate_exact_size(Vec2::new(96.0, 54.0), egui::Sense::hover());
                            paint_thumb(ui, brect, tex, kind_col, &short);
                            ui.add_space(2.0);
                        } else {
                            let (brect, _) =
                                ui.allocate_exact_size(Vec2::new(68.0, 56.0), egui::Sense::hover());
                            let p = ui.painter();
                            p.rect_filled(brect, CornerRadius::same(12), tint(kind_col, 52));
                            p.rect_stroke(
                                brect,
                                CornerRadius::same(12),
                                Stroke::new(1.0_f32, tint(kind_col, 170)),
                                egui::StrokeKind::Inside,
                            );
                            p.text(
                                brect.center(),
                                Align2::CENTER_CENTER,
                                &short,
                                FontId::new(15.5, semibold_family()),
                                kind_col_text,
                            );
                            ui.add_space(2.0);
                        }
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.5;
                            ui.add(
                                egui::Label::new(label_semibold(14.0, TEXT, &entry.meta.file_name))
                                    .truncate(),
                            );
                            let meta_line = format!(
                                "{} · {} · {} · {}×{} @ {} fps · {} · {}",
                                kind_label(&entry.meta.kind),
                                format_duration(entry.meta.duration_secs),
                                format_size(entry.meta.size_bytes),
                                entry.meta.width,
                                entry.meta.height,
                                entry.meta.fps,
                                if entry.meta.has_audio {
                                    "desktop audio"
                                } else {
                                    "no audio"
                                },
                                entry.meta.game
                            );
                            ui.add(
                                egui::Label::new(RichText::new(meta_line).size(12.0).color(MUTED))
                                    .truncate(),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "Saved {}",
                                        pretty_time(&entry.meta.created)
                                    ))
                                    .size(11.5)
                                    .color(DIM),
                                )
                                .truncate(),
                            );
                        });
                    });
                },
            );
        });
    action
}

// ------------------------------------------------------------------ sidebar

#[derive(Clone, Copy, PartialEq, Eq)]
enum NavKind {
    Home,
    Clips,
    Settings,
}

fn nav_item(
    ui: &mut egui::Ui,
    kind: NavKind,
    label: &str,
    badge: Option<String>,
    selected: bool,
) -> bool {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 42.0), egui::Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let hovered = resp.hovered();
    let p = ui.painter_at(rect.expand(8.0));
    let radius = CornerRadius::same(11);
    if selected {
        p.rect_filled(rect, radius, Color32::from_rgb(26, 42, 88));
        p.rect_stroke(
            rect,
            radius,
            Stroke::new(1.0_f32, Color32::from_rgb(62, 86, 160)),
            egui::StrokeKind::Inside,
        );
        let bar = egui::Rect::from_min_size(
            egui::pos2(rect.left(), rect.center().y - 11.0),
            Vec2::new(3.0, 22.0),
        );
        p.rect_filled(bar, CornerRadius::same(2), ACCENT);
    } else if hovered {
        p.rect_filled(rect, radius, Color32::from_rgb(19, 29, 56));
    }
    let icon_col = if selected {
        Color32::from_rgb(164, 188, 255)
    } else if hovered {
        TEXT
    } else {
        MUTED
    };
    draw_nav_icon(
        &p,
        egui::pos2(rect.left() + 24.0, rect.center().y),
        kind,
        icon_col,
    );
    let tcol = if selected || hovered { TEXT } else { MUTED };
    let font = if selected || hovered {
        semibold_family()
    } else {
        FontFamily::Proportional
    };
    p.text(
        egui::pos2(rect.left() + 44.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::new(14.0, font),
        tcol,
    );
    if let Some(b) = badge {
        let bw = (b.len() as f32 * 6.6 + 16.0).max(26.0);
        let br = egui::Rect::from_min_size(
            egui::pos2(rect.right() - 10.0 - bw, rect.center().y - 10.0),
            Vec2::new(bw, 20.0),
        );
        p.rect_filled(
            br,
            CornerRadius::same(10),
            if selected { ACCENT_DIM } else { CARD_HI },
        );
        p.text(
            br.center(),
            Align2::CENTER_CENTER,
            b,
            FontId::new(10.8, semibold_family()),
            TEXT,
        );
    }
    resp.clicked()
}

fn draw_nav_icon(p: &egui::Painter, c: egui::Pos2, kind: NavKind, col: Color32) {
    let s = Stroke::new(1.7_f32, col);
    match kind {
        NavKind::Home => {
            p.add(egui::Shape::line(
                vec![
                    c + Vec2::new(-8.0, 0.5),
                    c + Vec2::new(0.0, -7.0),
                    c + Vec2::new(8.0, 0.5),
                ],
                s,
            ));
            p.add(egui::Shape::line(
                vec![
                    c + Vec2::new(-5.8, -1.0),
                    c + Vec2::new(-5.8, 7.0),
                    c + Vec2::new(5.8, 7.0),
                    c + Vec2::new(5.8, -1.0),
                ],
                s,
            ));
            p.add(egui::Shape::line(
                vec![
                    c + Vec2::new(-1.8, 7.0),
                    c + Vec2::new(-1.8, 2.4),
                    c + Vec2::new(1.8, 2.4),
                    c + Vec2::new(1.8, 7.0),
                ],
                Stroke::new(1.4_f32, col),
            ));
        }
        NavKind::Clips => {
            let r = egui::Rect::from_center_size(c, Vec2::new(17.0, 15.0));
            p.rect_stroke(r, CornerRadius::same(4), s, egui::StrokeKind::Inside);
            let tc = c + Vec2::new(0.8, 0.0);
            p.add(egui::Shape::convex_polygon(
                vec![
                    tc + Vec2::new(-2.8, -4.0),
                    tc + Vec2::new(4.4, 0.0),
                    tc + Vec2::new(-2.8, 4.0),
                ],
                col,
                Stroke::NONE,
            ));
        }
        NavKind::Settings => {
            for (dy, knob) in [(-5.0f32, 3.0f32), (0.0, -4.0), (5.0, 2.0)] {
                p.line_segment(
                    [c + Vec2::new(-8.0, dy), c + Vec2::new(8.0, dy)],
                    Stroke::new(1.7_f32, col),
                );
                p.circle_filled(c + Vec2::new(knob, dy), 2.9, col);
            }
        }
    }
}

// ------------------------------------------------------------------ decoration

fn paint_logo_badge(p: &egui::Painter, rect: egui::Rect) {
    p.rect_filled(
        rect.expand(2.5),
        CornerRadius::same(14),
        tint(ACCENT, 46),
    );
    p.rect_filled(rect, CornerRadius::same(12), Color32::from_rgb(80, 116, 250));
    p.rect_stroke(
        rect,
        CornerRadius::same(12),
        Stroke::new(
            1.0_f32,
            Color32::from_rgba_unmultiplied(255, 255, 255, 70),
        ),
        egui::StrokeKind::Inside,
    );
    let c = rect.center();
    let r = rect.width() * 0.30;
    draw_sparkle(p, c + Vec2::new(-1.0, 0.5), r, Color32::from_rgb(244, 248, 255));
    draw_sparkle(
        p,
        c + Vec2::new(r * 1.25, -r * 1.05),
        r * 0.34,
        Color32::from_rgba_unmultiplied(220, 232, 255, 230),
    );
}

fn paint_status_dot(ui: &egui::Ui, center: egui::Pos2, radius: f32, color: Color32, pulse: bool) {
    let p = ui.painter();
    p.circle_filled(center, radius + 3.2, tint(color, 48));
    if pulse {
        let t = ui.input(|i| i.time) as f32;
        let k = (t * 1.7).fract();
        let ring_r = radius + 2.0 + k * 6.5;
        p.circle_stroke(
            center,
            ring_r,
            Stroke::new(1.4_f32, tint(color, ((1.0 - k) * 135.0) as u8)),
        );
        let breathe = 0.5 + 0.5 * (t * 4.6).sin();
        p.circle_filled(center, radius, tint(color, (192.0 + 63.0 * breathe) as u8));
    } else {
        p.circle_filled(center, radius, color);
    }
}

fn paint_glow(
    p: &egui::Painter,
    center: egui::Pos2,
    radius: f32,
    color: Color32,
    alpha: f32,
) {
    const SEGS: usize = 56;
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(center, tint(color, alpha.clamp(0.0, 255.0) as u8));
    let edge = tint(color, 0);
    for i in 0..=SEGS {
        let a = i as f32 / SEGS as f32 * std::f32::consts::TAU;
        mesh.colored_vertex(center + Vec2::new(a.cos(), a.sin()) * radius, edge);
    }
    for i in 0..SEGS as u32 {
        mesh.add_triangle(0, 1 + i, 2 + i);
    }
    p.add(egui::Shape::mesh(mesh));
}

fn paint_background(ui: &egui::Ui) {
    let rect = ui.max_rect();
    let p = ui.painter();
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), Color32::from_rgb(10, 15, 34));
    mesh.colored_vertex(rect.right_top(), Color32::from_rgb(12, 17, 38));
    mesh.colored_vertex(rect.left_bottom(), Color32::from_rgb(5, 8, 19));
    mesh.colored_vertex(rect.right_bottom(), Color32::from_rgb(6, 9, 22));
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(2, 1, 3);
    p.add(egui::Shape::mesh(mesh));

    let w = rect.width();
    let h = rect.height();
    let diag = w.max(h);
    paint_glow(
        p,
        egui::pos2(rect.left() + w * 0.82, rect.top() + h * 0.02),
        diag * 0.52,
        ACCENT,
        34.0,
    );
    paint_glow(
        p,
        egui::pos2(rect.left() + w * 0.06, rect.top() + h * 0.98),
        diag * 0.46,
        VIOLET,
        26.0,
    );
    paint_glow(
        p,
        egui::pos2(rect.left() + w * 0.52, rect.top() + h * 0.55),
        diag * 0.38,
        TEAL,
        9.0,
    );

    let t = ui.input(|i| i.time) as f32;
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((seed >> 33) as f32) / ((1u64 << 31) as f32)
    };
    for i in 0..130 {
        let x = rect.left() + next() * w;
        let y = rect.top() + next() * h;
        let r = 0.55 + next() * 1.35;
        let base = 18.0 + next() * 52.0;
        let phase = next() * std::f32::consts::TAU;
        let speed = 0.5 + next() * 1.3;
        let twinkle = 0.62 + 0.38 * (t * speed + phase).sin();
        let warm = (i % 7) == 0;
        let col = if warm {
            Color32::from_rgb(255, 226, 196)
        } else {
            Color32::from_rgb(196, 214, 255)
        };
        p.circle_filled(egui::pos2(x, y), r, tint(col, (base * twinkle) as u8));
    }
}

fn draw_sparkle(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
    for (sx, sy) in [(1.0f32, 0.32f32), (0.32f32, 1.0f32)] {
        let pts = vec![
            egui::pos2(c.x, c.y - r * sy),
            egui::pos2(c.x + r * sx, c.y),
            egui::pos2(c.x, c.y + r * sy),
            egui::pos2(c.x - r * sx, c.y),
        ];
        p.add(egui::Shape::convex_polygon(pts, col, Stroke::NONE));
    }
    p.circle_filled(c, r * 0.18, Color32::WHITE);
}

// ------------------------------------------------------------------ wizard pieces

fn paint_stepper(ui: &mut egui::Ui, width: f32, step: usize) {
    let labels = ["Welcome", "Capture", "Clips", "Folder", "Ready"];
    let n = labels.len();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 54.0), egui::Sense::hover());
    let p = ui.painter_at(rect);
    let col_w = width / n as f32;
    let cy = rect.top() + 15.0;
    let r = 14.0;
    let centers: Vec<egui::Pos2> = (0..n)
        .map(|i| egui::pos2(rect.left() + col_w * (i as f32 + 0.5), cy))
        .collect();
    for i in 0..n - 1 {
        let x1 = centers[i].x + r + 7.0;
        let x2 = centers[i + 1].x - r - 7.0;
        let done = i < step;
        p.line_segment(
            [egui::pos2(x1, cy), egui::pos2(x2, cy)],
            Stroke::new(
                2.0_f32,
                if done {
                    tint(ACCENT, 190)
                } else {
                    Color32::from_rgb(30, 42, 76)
                },
            ),
        );
    }
    for i in 0..n {
        let c = centers[i];
        let active = i == step;
        let done = i < step;
        if active {
            p.circle_filled(c, r + 5.0, tint(ACCENT, 42));
            p.circle_filled(c, r, ACCENT);
            p.circle_stroke(c, r, Stroke::new(1.2_f32, Color32::from_rgb(206, 220, 255)));
        } else if done {
            p.circle_filled(c, r, tint(ACCENT, 78));
            p.circle_stroke(c, r, Stroke::new(1.2_f32, tint(ACCENT, 200)));
        } else {
            p.circle_filled(c, r, CARD_HI);
            p.circle_stroke(c, r, Stroke::new(1.0_f32, BORDER));
        }
        if done {
            p.add(egui::Shape::line(
                vec![
                    c + Vec2::new(-5.5, 0.5),
                    c + Vec2::new(-1.5, 4.4),
                    c + Vec2::new(6.0, -4.4),
                ],
                Stroke::new(2.0_f32, Color32::from_rgb(224, 234, 255)),
            ));
        } else {
            p.text(
                c,
                Align2::CENTER_CENTER,
                (i + 1).to_string(),
                FontId::new(11.5, semibold_family()),
                if active { Color32::WHITE } else { DIM },
            );
        }
        let lcol = if active {
            TEXT
        } else if done {
            Color32::from_rgb(182, 194, 226)
        } else {
            MUTED
        };
        let lfont = if active || done {
            semibold_family()
        } else {
            FontFamily::Proportional
        };
        p.text(
            egui::pos2(c.x, rect.top() + 40.0),
            Align2::CENTER_CENTER,
            labels[i],
            FontId::new(11.5, lfont),
            lcol,
        );
    }
}

fn feature_card(ui: &mut egui::Ui, w: f32, title: &str, desc: &str, tone: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 82.0), egui::Sense::hover());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, CornerRadius::same(14), CARD);
    p.rect_stroke(
        rect,
        CornerRadius::same(14),
        Stroke::new(1.0_f32, BORDER_SOFT),
        egui::StrokeKind::Inside,
    );
    let bar = egui::Rect::from_min_size(
        egui::pos2(rect.left() + 15.0, rect.top() + 17.0),
        Vec2::new(4.0, 22.0),
    );
    p.rect_filled(bar, CornerRadius::same(2), tone);
    p.text(
        egui::pos2(rect.left() + 31.0, rect.top() + 15.0),
        Align2::LEFT_TOP,
        title,
        FontId::new(13.8, semibold_family()),
        TEXT,
    );
    let galley = p.layout(
        desc.to_string(),
        FontId::proportional(11.8),
        MUTED,
        (rect.width() - 31.0 - 16.0).max(60.0),
    );
    p.galley(egui::pos2(rect.left() + 31.0, rect.top() + 37.0), galley, MUTED);
}

fn wizard_welcome(ui: &mut egui::Ui, inner_w: f32, w: &Wizard) {
    ui.label(label_semibold(11.0, ACCENT, "WELCOME"));
    ui.add_space(4.0);
    ui.label(label_semibold(27.0, TEXT, "Welcome to Starry"));
    ui.add_space(4.0);
    ui.add(
        egui::Label::new(
            RichText::new(
                "Instant replay for your PC — a rolling buffer of gameplay is always on disk, so the good moment is never lost.",
            )
            .size(13.5)
            .color(MUTED),
        )
        .wrap(),
    );
    ui.add_space(16.0);
    let gap = 12.0;
    let cell_w = ((inner_w - gap) / 2.0).floor();
    let clips_title = format!(
        "{} s clips",
        w.clips
            .iter()
            .map(|s| s.duration_secs.to_string())
            .collect::<Vec<_>>()
            .join(" / ")
    );
    let clips_desc = format!(
        "Press {} or click a tile. Always buffered.",
        w.clips
            .iter()
            .map(|s| chord_or_unset(&s.hotkey))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let long_key = chord_or_unset(&w.long_hotkey);
    let long_desc = format!("{long_key} starts and stops one long MP4.");
    let features: [(&str, &str, Color32); 4] = [
        (
            "1080p60 capture",
            "Hardware encoded on AMD, NVIDIA or Intel, with an x264 fallback.",
            ACCENT,
        ),
        (&clips_title, &clips_desc, VIOLET),
        ("Unlimited recording", &long_desc, TEAL),
        (
            "Built-in clip library",
            "Play, reveal or delete clips. Plain MP4 files on disk.",
            GREEN,
        ),
    ];
    for row in 0..2 {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for col in 0..2 {
                let (title, desc, tone) = features[row * 2 + col];
                feature_card(ui, cell_w, title, desc, tone);
            }
        });
        if row == 0 {
            ui.add_space(gap);
        }
    }
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let (r, _) = ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
        ui.painter().circle_filled(r.center(), 4.0, GREEN);
        ui.label(
            RichText::new(
                "Runs quietly in the background — live CPU and RAM readings sit in the top bar.",
            )
            .size(12.0)
            .color(MUTED),
        );
    });
}

fn status_row(ui: &mut egui::Ui, label: &str, value: &str, tone: Color32) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let (r, _) = ui.allocate_exact_size(Vec2::new(10.0, 18.0), egui::Sense::hover());
        let p = ui.painter();
        p.circle_filled(r.center(), 5.0, tint(tone, 52));
        p.circle_filled(r.center(), 3.0, tone);
        let (lr, _) = ui.allocate_exact_size(Vec2::new(96.0, 18.0), egui::Sense::hover());
        ui.painter().text(
            lr.left_center(),
            Align2::LEFT_CENTER,
            label,
            FontId::new(12.3, semibold_family()),
            TEXT,
        );
        ui.add(egui::Label::new(RichText::new(value).size(12.3).color(tone)).wrap());
    });
}

fn wizard_capture(
    ui: &mut egui::Ui,
    inner_w: f32,
    w: &mut Wizard,
    probe_state: &ProbeState,
    ff_found: &Option<String>,
    audio_st: &(String, Color32),
) {
    ui.label(label_semibold(22.0, TEXT, "Capture & audio"));
    ui.add_space(6.0);
    ui.add(
        egui::Label::new(
            RichText::new(
                "Starry probes what this machine can encode, then keeps a rolling buffer on disk.",
            )
            .size(13.0)
            .color(MUTED),
        )
        .wrap(),
    );
    ui.add_space(16.0);
    ui.horizontal(|ui| {
        ui.label(label_semibold(12.5, MUTED, "Display"));
        ui.add_space(4.0);
        egui::ComboBox::from_id_salt("wiz_monitor")
            .selected_text(format!("Display {}", w.monitor + 1))
            .width(170.0)
            .show_ui(ui, |ui| {
                for i in 0..monitor_count() {
                    ui.selectable_value(&mut w.monitor, i, format!("Display {}", i + 1));
                }
            });
        ui.label(
            RichText::new("Captured at 1920×1080, letterboxed if the display differs.")
                .size(11.5)
                .color(DIM),
        );
    });
    ui.add_space(14.0);
    let (enc_text, enc_col) = probe_text(probe_state);
    let (ff_line, ff_col) = match ff_found {
        Some(p) => (format!("In use · {p}"), GREEN),
        None => (
            format!(
                "Not found — place {} beside the Starry executable or set it later in Settings.",
                platform::FFMPEG_EXE
            ),
            AMBER,
        ),
    };
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_SOFT))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_min_width((inner_w - 34.0).max(100.0));
            ui.spacing_mut().item_spacing.y = 12.0;
            status_row(ui, "Encoder", &enc_text, enc_col);
            status_row(ui, "FFmpeg", &ff_line, ff_col);
            status_row(ui, "Desktop audio", &audio_st.0, audio_st.1);
        });
    ui.add_space(14.0);
    ui.add(
        egui::Label::new(
            RichText::new(
                "Audio records what your speakers play through system loopback. Microphone input is not recorded. Live CPU and RAM readings appear in the top bar once capture starts.",
            )
            .size(12.0)
            .color(MUTED),
        )
        .wrap(),
    );
}

fn preview_row(ui: &mut egui::Ui, badge: &str, name: &str, note: &str, tone: Color32) {
    let row_w = ui.available_width();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let (r, _) = ui.allocate_exact_size(Vec2::new(44.0, 24.0), egui::Sense::hover());
        ui.painter().rect_filled(r, CornerRadius::same(7), tint(tone, 46));
        ui.painter().rect_stroke(
            r,
            CornerRadius::same(7),
            Stroke::new(1.0_f32, tint(tone, 150)),
            egui::StrokeKind::Inside,
        );
        ui.painter().text(
            r.center(),
            Align2::CENTER_CENTER,
            badge,
            FontId::new(10.0, semibold_family()),
            lighten(tone, 72),
        );
        // Custom name formats can be long; give the note a fixed right slot and
        // let the file name truncate instead of pushing the note off the row.
        let note_w = 128.0;
        let name_w = (row_w - 44.0 - 3.0 * 10.0 - note_w).max(60.0);
        ui.allocate_ui_with_layout(
            Vec2::new(name_w, 24.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(name)
                            .font(FontId::new(12.2, FontFamily::Monospace))
                            .color(TEXT),
                    )
                    .truncate(),
                );
            },
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add(egui::Label::new(RichText::new(note).size(11.3).color(DIM)).truncate());
        });
    });
}

fn wizard_folder(
    ui: &mut egui::Ui,
    inner_w: f32,
    w: &mut Wizard,
    browse: &mut bool,
    use_default: &mut bool,
) {
    ui.label(label_semibold(22.0, TEXT, "Clips folder and file names"));
    ui.add_space(6.0);
    ui.add(
        egui::Label::new(
            RichText::new(
                "Every clip and long recording lands here as a standard MP4 you can open in any player.",
            )
            .size(13.0)
            .color(MUTED),
        )
        .wrap(),
    );
    ui.add_space(12.0);
    let field_w = (inner_w - 116.0).max(120.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.add(
            egui::TextEdit::singleline(&mut w.clips_dir)
                .desired_width(field_w)
                .margin(Margin::symmetric(12, 9))
                .font(FontId::new(13.0, FontFamily::Proportional)),
        );
        if button_ex(ui, "Browse…", Btn::Ghost, true, 100.0, 38.0).clicked() {
            *browse = true;
        }
    });
    ui.add_space(4.0);
    if button_ex(ui, "Use the default folder", Btn::Subtle, true, 0.0, 26.0).clicked() {
        *use_default = true;
    }
    ui.add_space(8.0);
    let fmt_check = validate_filename_format(&w.filename_format);
    ui.label(label_semibold(12.5, TEXT, "File name format"));
    ui.add_space(4.0);
    ui.add(
        egui::TextEdit::singleline(&mut w.filename_format)
            .desired_width(inner_w)
            .margin(Margin::symmetric(12, 9))
            .font(FontId::new(13.0, FontFamily::Proportional))
            .hint_text(DEFAULT_FILENAME_FORMAT),
    );
    ui.add_space(4.0);
    match &fmt_check {
        Ok(()) => {
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Tokens: {game} · {date} · {time} · {timestamp} · {kind} — {kind} is clip<N> or recording.",
                    )
                    .size(11.5)
                    .color(MUTED),
                )
                .wrap(),
            );
        }
        Err(e) => {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("{e} The preview shows the default format until this is fixed."))
                        .size(11.5)
                        .color(AMBER),
                )
                .wrap(),
            );
        }
    }
    ui.add_space(8.0);
    let preview_at = chrono::Local::now();
    let preview_fmt = if fmt_check.is_ok() {
        w.filename_format.trim()
    } else {
        DEFAULT_FILENAME_FORMAT
    };
    let clip_name = format!(
        "{}.mp4",
        format_base_name(preview_fmt, "Valorant", "clip15", preview_at)
    );
    let rec_name = format!(
        "{}.mp4",
        format_base_name(preview_fmt, "Valorant", "recording", preview_at)
    );
    Frame::new()
        .fill(Color32::from_rgb(10, 16, 33))
        .stroke(Stroke::new(1.0_f32, BORDER_SOFT))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_min_width((inner_w - 26.0).max(100.0));
            ui.spacing_mut().item_spacing.y = 7.0;
            ui.label(label_semibold(10.5, DIM, "FILE NAME PREVIEW"));
            preview_row(ui, "MP4", &clip_name, "15 s clip + sidecar", RED);
            preview_row(ui, "REC", &rec_name, "Long recording", AMBER);
            preview_row(ui, "TMP", ".staging", "Auto-cleaned", DIM);
        });
}

fn summary_tile(ui: &mut egui::Ui, w: f32, label: &str, value: &str, tone: Color32, wrap: bool) {
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_SOFT))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_min_width((w - 30.0).max(80.0));
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (r, _) = ui.allocate_exact_size(Vec2::new(8.0, 12.0), egui::Sense::hover());
                ui.painter().circle_filled(r.center(), 3.0, tone);
                let (lr, _) =
                    ui.allocate_exact_size(Vec2::new(0.0, 12.0), egui::Sense::hover());
                let _ = lr;
                ui.label(label_semibold(10.0, DIM, label));
            });
            let val = label_semibold(12.6, TEXT, value);
            if wrap {
                ui.add(egui::Label::new(val).wrap());
            } else {
                ui.add(egui::Label::new(val).truncate());
            }
        });
}

fn wizard_clips(
    ui: &mut egui::Ui,
    inner_w: f32,
    w: &mut Wizard,
    capture: &mut Option<ChordCapture>,
    hk: &HotkeyStatus,
) {
    ui.label(label_semibold(22.0, TEXT, "Clips & hotkeys"));
    ui.add_space(6.0);
    ui.add(
        egui::Label::new(
            RichText::new(
                "Choose how far back each clip reaches and which keys save it. Durations run from 5 to 300 seconds.",
            )
            .size(13.0)
            .color(MUTED),
        )
        .wrap(),
    );
    ui.add_space(14.0);
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_SOFT))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_min_width((inner_w - 34.0).max(100.0));
            clip_keys_editor(ui, &mut w.clips, &mut w.long_hotkey, capture, hk, None);
        });
    ui.add_space(12.0);
    ui.add(
        egui::Label::new(
            RichText::new(
                "The replay buffer is stored on disk, not in RAM. Hotkeys work while Starry is minimized or in the background.",
            )
            .size(11.8)
            .color(MUTED),
        )
        .wrap(),
    );
}

fn hotkey_state_label(hk: Hotkey, st: &HotkeyStatus, dirty: bool) -> (String, Color32) {
    if dirty {
        return ("unsaved".into(), AMBER);
    }
    if !st.ready {
        return ("registering…".into(), DIM);
    }
    match st.state_of(hk) {
        HotkeyState::Active => ("active".into(), GREEN),
        HotkeyState::Failed => ("in use by another app".into(), AMBER),
        HotkeyState::Paused => ("paused".into(), DIM),
        HotkeyState::Pending => ("registering…".into(), DIM),
    }
}

fn chord_or_unset(chord: &str) -> &str {
    if chord.is_empty() {
        "Not set"
    } else {
        chord
    }
}

fn egui_key_to_name(key: egui::Key) -> Option<&'static str> {
    use egui::Key;
    Some(match key {
        Key::A => "A",
        Key::B => "B",
        Key::C => "C",
        Key::D => "D",
        Key::E => "E",
        Key::F => "F",
        Key::G => "G",
        Key::H => "H",
        Key::I => "I",
        Key::J => "J",
        Key::K => "K",
        Key::L => "L",
        Key::M => "M",
        Key::N => "N",
        Key::O => "O",
        Key::P => "P",
        Key::Q => "Q",
        Key::R => "R",
        Key::S => "S",
        Key::T => "T",
        Key::U => "U",
        Key::V => "V",
        Key::W => "W",
        Key::X => "X",
        Key::Y => "Y",
        Key::Z => "Z",
        Key::Num0 => "0",
        Key::Num1 => "1",
        Key::Num2 => "2",
        Key::Num3 => "3",
        Key::Num4 => "4",
        Key::Num5 => "5",
        Key::Num6 => "6",
        Key::Num7 => "7",
        Key::Num8 => "8",
        Key::Num9 => "9",
        Key::F1 => "F1",
        Key::F2 => "F2",
        Key::F3 => "F3",
        Key::F4 => "F4",
        Key::F5 => "F5",
        Key::F6 => "F6",
        Key::F7 => "F7",
        Key::F8 => "F8",
        Key::F9 => "F9",
        Key::F10 => "F10",
        Key::F11 => "F11",
        Key::F12 => "F12",
        Key::F13 => "F13",
        Key::F14 => "F14",
        Key::F15 => "F15",
        Key::F16 => "F16",
        Key::F17 => "F17",
        Key::F18 => "F18",
        Key::F19 => "F19",
        Key::F20 => "F20",
        Key::F21 => "F21",
        Key::F22 => "F22",
        Key::F23 => "F23",
        Key::F24 => "F24",
        Key::ArrowUp => "Up",
        Key::ArrowDown => "Down",
        Key::ArrowLeft => "Left",
        Key::ArrowRight => "Right",
        Key::Space => "Space",
        Key::Tab => "Tab",
        Key::Backspace => "Backspace",
        Key::Enter => "Enter",
        Key::Insert => "Insert",
        Key::Delete => "Delete",
        Key::Home => "Home",
        Key::End => "End",
        Key::PageUp => "PageUp",
        Key::PageDown => "PageDown",
        _ => return None,
    })
}

fn clip_keys_editor(
    ui: &mut egui::Ui,
    clips: &mut [ClipSlot; CLIP_COUNT],
    long_hotkey: &mut String,
    capture: &mut Option<ChordCapture>,
    st: &HotkeyStatus,
    saved: Option<&Config>,
) {
    let label_font = FontId::new(12.5, semibold_family());
    let state_font = FontId::new(11.5, semibold_family());
    let row_label = |ui: &mut egui::Ui, text: &str| {
        let (rect, _) = ui.allocate_exact_size(Vec2::new(104.0, 32.0), egui::Sense::hover());
        ui.painter().text(
            egui::pos2(rect.left(), rect.center().y),
            Align2::LEFT_CENTER,
            text,
            label_font.clone(),
            TEXT,
        );
    };
    let state_text = |ui: &mut egui::Ui, text: &str, col: Color32| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add(egui::Label::new(RichText::new(text).size(11.5).color(col)).truncate());
        });
        let _ = &state_font;
    };

    for i in 0..CLIP_COUNT {
        let target = ChordTarget::Clip(i);
        let capturing = capture.as_ref().map(|c| c.target) == Some(target);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            row_label(ui, &format!("Clip {}", i + 1));
            ui.add_sized(
                [78.0, 30.0],
                egui::DragValue::new(&mut clips[i].duration_secs)
                    .range(MIN_CLIP_SECS..=MAX_CLIP_SECS)
                    .speed(1.0)
                    .suffix(" s"),
            );
            let chord = if capturing {
                "Press keys…".to_string()
            } else if clips[i].hotkey.is_empty() {
                "Set hotkey".to_string()
            } else {
                clips[i].hotkey.clone()
            };
            let btn = if capturing {
                button_ex(ui, &chord, Btn::Primary, true, 170.0, 32.0)
            } else {
                button_ex(ui, &chord, Btn::Ghost, true, 170.0, 32.0)
            };
            if btn.clicked() {
                *capture = if capturing {
                    None
                } else {
                    Some(ChordCapture {
                        target,
                        error: None,
                    })
                };
            }
            let dirty = saved
                .map(|s| s.clips[i].hotkey != clips[i].hotkey)
                .unwrap_or(false);
            if capturing {
                state_text(ui, "listening…", ACCENT);
            } else if clips[i].hotkey.is_empty() {
                state_text(ui, "not set", DIM);
            } else {
                let (txt, col) = hotkey_state_label(Hotkey::Clip(i), st, dirty);
                state_text(ui, &txt, col);
            }
        });
        if capturing {
            if let Some(err) = capture.as_ref().and_then(|c| c.error.as_deref()) {
                ui.horizontal(|ui| {
                    ui.add_space(114.0);
                    ui.add(
                        egui::Label::new(RichText::new(err).size(11.5).color(AMBER)).wrap(),
                    );
                });
            }
        }
        ui.add_space(6.0);
    }

    {
        let target = ChordTarget::Long;
        let capturing = capture.as_ref().map(|c| c.target) == Some(target);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            row_label(ui, "Long recording");
            ui.add_space(78.0);
            let chord = if capturing {
                "Press keys…".to_string()
            } else if long_hotkey.is_empty() {
                "Set hotkey".to_string()
            } else {
                long_hotkey.clone()
            };
            let btn = if capturing {
                button_ex(ui, &chord, Btn::Primary, true, 170.0, 32.0)
            } else {
                button_ex(ui, &chord, Btn::Ghost, true, 170.0, 32.0)
            };
            if btn.clicked() {
                *capture = if capturing {
                    None
                } else {
                    Some(ChordCapture {
                        target,
                        error: None,
                    })
                };
            }
            let dirty = saved
                .map(|s| s.long_hotkey != *long_hotkey)
                .unwrap_or(false);
            if capturing {
                state_text(ui, "listening…", ACCENT);
            } else if long_hotkey.is_empty() {
                state_text(ui, "not set", DIM);
            } else {
                let (txt, col) = hotkey_state_label(Hotkey::ToggleLong, st, dirty);
                state_text(ui, &txt, col);
            }
        });
        if capturing {
            if let Some(err) = capture.as_ref().and_then(|c| c.error.as_deref()) {
                ui.horizontal(|ui| {
                    ui.add_space(114.0);
                    ui.add(egui::Label::new(RichText::new(err).size(11.5).color(AMBER)).wrap());
                });
            }
        }
    }
    ui.add_space(8.0);
    ui.add(
        egui::Label::new(
            RichText::new(
                "Click a hotkey, then press the new combination. Hold Ctrl, Alt or Shift — F1–F24 work on their own. Esc cancels.",
            )
            .size(11.8)
            .color(MUTED),
        )
        .wrap(),
    );
}

fn wizard_ready(
    ui: &mut egui::Ui,
    inner_w: f32,
    w: &Wizard,
    probe_state: &ProbeState,
    audio_st: &(String, Color32),
    keep_segments: usize,
) {
    let max_clip = w
        .clips
        .iter()
        .map(|s| s.duration_secs)
        .max()
        .unwrap_or(60);
    let keep_preview = keep_segments.max(max_clip as usize).min(300);
    let durs = w
        .clips
        .iter()
        .map(|s| s.duration_secs.to_string())
        .collect::<Vec<_>>()
        .join(" / ");
    let mut hk_parts: Vec<String> = w
        .clips
        .iter()
        .map(|s| format!("{} · {} s", chord_or_unset(&s.hotkey), s.duration_secs))
        .collect();
    hk_parts.push(format!(
        "{} · start / stop recording",
        chord_or_unset(&w.long_hotkey)
    ));
    let hk_line = hk_parts.join("      ");
    ui.label(label_semibold(22.0, TEXT, "Ready to roll"));
    ui.add_space(6.0);
    ui.add(
        egui::Label::new(
            RichText::new("Here is what Starry will use. You can change any of it later in Settings.")
                .size(13.0)
                .color(MUTED),
        )
        .wrap(),
    );
    ui.add_space(14.0);
    let gap = 10.0;
    let cell_w = ((inner_w - gap) / 2.0).floor();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        summary_tile(
            ui,
            cell_w,
            "DISPLAY",
            &format!("Display {} of {}", w.monitor + 1, monitor_count()),
            ACCENT,
            false,
        );
        let enc_summary = match probe_state {
            ProbeState::Done(n) => format!("{n} · {}", encoder_tagline(n)),
            _ => probe_text(probe_state).0,
        };
        let enc_tone = if matches!(probe_state, ProbeState::Done(_)) {
            GREEN
        } else {
            AMBER
        };
        summary_tile(ui, cell_w, "ENCODER", &enc_summary, enc_tone, false);
    });
    ui.add_space(gap);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        summary_tile(ui, cell_w, "DESKTOP AUDIO", &audio_st.0, AMBER, false);
        summary_tile(
            ui,
            cell_w,
            "REPLAY BUFFER",
            &format!("{} s on disk · {} s clips", keep_preview, durs),
            VIOLET,
            true,
        );
    });
    ui.add_space(gap);
    let file_example = format!(
        "{}.mp4",
        format_base_name(w.filename_format.trim(), "Valorant", "clip15", chrono::Local::now())
    );
    let folder_and_names = format!("{}\nFile names: {}", w.clips_dir.trim(), file_example);
    summary_tile(
        ui,
        inner_w,
        "CLIPS FOLDER & FILE NAMES",
        &folder_and_names,
        ACCENT,
        true,
    );
    ui.add_space(gap);
    summary_tile(ui, inner_w, "HOTKEYS", &hk_line, VIOLET, true);
    ui.add_space(12.0);
    Frame::new()
        .fill(Color32::from_rgb(25, 31, 57))
        .stroke(Stroke::new(1.0_f32, BORDER_SOFT))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_min_width((inner_w - 30.0).max(100.0));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 9.0;
                let (r, _) = ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                ui.painter().circle_filled(r.center(), 4.0, AMBER);
                ui.add(
                    egui::Label::new(
                        RichText::new("System audio only — microphones are not recorded.")
                            .size(12.0)
                            .color(TEXT),
                    )
                    .wrap(),
                );
            });
        });
}

fn hint_pills(ui: &mut egui::Ui, hints: &[(String, String)]) {
    let (rect, _) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), 30.0),
        egui::Sense::hover(),
    );
    let p = ui.painter_at(rect);
    let fk = FontId::new(11.5, FontFamily::Monospace);
    let fl = FontId::new(11.5, semibold_family());
    let mut parts = Vec::new();
    let mut total = 0.0f32;
    let gap = 10.0f32;
    for (k, l) in hints {
        let kg = p.layout_no_wrap(k.clone(), fk.clone(), TEXT);
        let lg = p.layout_no_wrap(l.clone(), fl.clone(), MUTED);
        let w = kg.size().x + lg.size().x + 32.0;
        total += w + gap;
        parts.push((kg, lg, w));
    }
    total -= gap;
    let mut x = rect.center().x - total / 2.0;
    for (kg, lg, w) in parts {
        let pr = egui::Rect::from_min_size(egui::pos2(x, rect.top()), Vec2::new(w, 30.0));
        p.rect_filled(pr, CornerRadius::same(15), CARD_HI);
        p.rect_stroke(
            pr,
            CornerRadius::same(15),
            Stroke::new(1.0_f32, BORDER),
            egui::StrokeKind::Inside,
        );
        let kw = kg.size().x;
        let kh = kg.size().y;
        let lh = lg.size().y;
        let ty = pr.center().y;
        p.galley(egui::pos2(pr.left() + 11.0, ty - kh / 2.0), kg, TEXT);
        p.galley(
            egui::pos2(pr.left() + 11.0 + kw + 7.0, ty - lh / 2.0),
            lg,
            MUTED,
        );
        x += w + gap;
    }
}


// ------------------------------------------------------------------ helpers

fn fmt_clock(s: f64) -> String {
    let t = s.max(0.0) as u64;
    if t >= 3600 {
        format!("{}:{:02}:{:02}", t / 3600, (t % 3600) / 60, t % 60)
    } else {
        format!("{}:{:02}", t / 60, t % 60)
    }
}

fn pretty_time(iso: &str) -> String {
    match chrono::DateTime::parse_from_rfc3339(iso) {
        Ok(dt) => dt.format("%b %d, %H:%M").to_string(),
        Err(_) => iso.to_string(),
    }
}

fn existing_dir(path: &Path) -> PathBuf {
    let mut cur = path.to_path_buf();
    for _ in 0..12 {
        if cur.is_dir() {
            return cur;
        }
        if !cur.pop() {
            break;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn encoder_tagline(name: &str) -> &'static str {
    match name {
        "h264_amf" => "AMD hardware encoder",
        "h264_nvenc" => "NVIDIA hardware encoder",
        "h264_qsv" => "Intel Quick Sync",
        "libx264" => "CPU fallback — expect higher CPU use",
        _ => "encoder",
    }
}

fn probe_text(state: &ProbeState) -> (String, Color32) {
    match state {
        ProbeState::Pending => ("Probing GPU encoders…".to_string(), AMBER),
        ProbeState::Done(n) => (
            format!("{} · {} ({})", prettify_encoder(n), n, encoder_tagline(n)),
            GREEN,
        ),
        ProbeState::Failed(e) => (format!("No working encoder: {e}"), RED),
    }
}

fn prettify_encoder(name: &str) -> &str {
    match name {
        "h264_amf" => "Hardware encoding",
        "h264_nvenc" => "Hardware encoding",
        "h264_qsv" => "Hardware encoding",
        "libx264" => "Software encoding",
        other => other,
    }
}

fn audio_text(s: &AudioStatus) -> (String, Color32) {
    match s {
        AudioStatus::Starting => ("Starting desktop audio…".to_string(), AMBER),
        AudioStatus::Running(d) => (format!("Desktop audio ready · {d}"), GREEN),
        AudioStatus::Error(e) => (
            format!("Unavailable — clips save without audio ({e})"),
            AMBER,
        ),
    }
}

fn setup_theme(ctx: &egui::Context) {
    // ---- fonts: platform UI sans + semibold + mono (Segoe UI on Windows,
    // DejaVu/Liberation on Linux). If a read fails egui's bundled fonts stay
    // in place and semibold_family() falls back to the proportional family.
    let mut fonts = egui::FontDefinitions::default();
    let default_prop = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    let sys = platform::system_fonts();

    let mut sans_loaded = false;
    if let Some(bytes) = sys.sans {
        fonts
            .font_data
            .insert("starry-sans".into(), Arc::new(FontData::from_owned(bytes)));
        sans_loaded = true;
    }
    let mut semibold_loaded = false;
    if let Some(bytes) = sys.semibold {
        fonts.font_data.insert(
            "starry-semibold".into(),
            Arc::new(FontData::from_owned(bytes)),
        );
        let mut fam = vec!["starry-semibold".to_string()];
        if sans_loaded {
            fam.push("starry-sans".to_string());
        }
        fam.extend(default_prop.iter().cloned());
        fonts
            .families
            .insert(FontFamily::Name(SEMIBOLD.into()), fam);
        semibold_loaded = true;
    }
    if sans_loaded {
        let mut prop = vec!["starry-sans".to_string()];
        prop.extend(default_prop.iter().cloned());
        fonts.families.insert(FontFamily::Proportional, prop);
    }
    if let Some(bytes) = sys.mono {
        fonts
            .font_data
            .insert("starry-mono".into(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, "starry-mono".into());
    }
    FONTS_READY.store(sans_loaded && semibold_loaded, Ordering::Relaxed);
    ctx.set_fonts(fonts);

    let mut v = egui::Visuals::dark();
    v.override_text_color = Some(TEXT);
    v.panel_fill = BG;
    v.window_fill = PANEL;
    v.extreme_bg_color = Color32::from_rgb(10, 16, 34);
    v.faint_bg_color = CARD;
    v.window_corner_radius = CornerRadius::same(14);
    v.window_stroke = Stroke::new(1.0_f32, BORDER);
    v.hyperlink_color = ACCENT;
    v.selection.bg_fill = ACCENT_DIM;
    v.selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);
    // Slider rails are painted with widgets.inactive.bg_fill; lift it off CARD so the rail reads.
    v.slider_trailing_fill = true;
    v.widgets.noninteractive.bg_fill = PANEL;
    v.widgets.noninteractive.weak_bg_fill = PANEL;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, MUTED);
    v.widgets.noninteractive.corner_radius = CornerRadius::same(10);
    v.widgets.inactive.bg_fill = Color32::from_rgb(27, 40, 72);
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(27, 40, 72);
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT);
    v.widgets.inactive.corner_radius = CornerRadius::same(10);
    v.widgets.hovered.bg_fill = Color32::from_rgb(30, 44, 78);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(30, 44, 78);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.widgets.hovered.corner_radius = CornerRadius::same(10);
    v.widgets.active.bg_fill = ACCENT_DIM;
    v.widgets.active.weak_bg_fill = ACCENT_DIM;
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.widgets.active.corner_radius = CornerRadius::same(10);
    v.widgets.open.bg_fill = Color32::from_rgb(26, 40, 74);
    v.widgets.open.weak_bg_fill = Color32::from_rgb(26, 40, 74);
    v.widgets.open.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    v.widgets.open.fg_stroke = Stroke::new(1.0_f32, TEXT);
    v.widgets.open.corner_radius = CornerRadius::same(10);
    ctx.set_visuals(v);
    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.button_padding = Vec2::new(12.0, 6.0);
    style.spacing.interact_size.y = 26.0;
    style.spacing.scroll = egui::style::ScrollStyle {
        floating: true,
        bar_width: 8.0,
        floating_width: 5.0,
        handle_min_length: 28.0,
        ..Default::default()
    };
    ctx.set_style(style);
}
