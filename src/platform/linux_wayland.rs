//! Native Wayland support: XDG desktop portal screen capture (ScreenCast +
//! PipeWire) and global hotkeys (GlobalShortcuts). Used when the session is
//! Wayland; X11 / XWayland keeps the direct x11grab + XGrabKey path in
//! `linux.rs`. On Wayland there is no root window to grab and no X grab that
//! sees native windows, so both capture and hotkeys go through the portal:
//! the compositor records the monitor into a PipeWire stream that this module
//! pumps into FFmpeg's stdin as raw frames, and the compositor reports hotkey
//! presses over D-Bus instead of a key grab.

use std::io::Write;
use std::os::fd::OwnedFd;
use std::process::ChildStdin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ashpd::desktop::global_shortcuts::{BindShortcutsOptions, GlobalShortcuts, NewShortcut};
use ashpd::desktop::screencast::{
    CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
    StartCastOptions,
};
use ashpd::desktop::{CreateSessionOptions, PersistMode, ResponseError, Session};
use futures_util::StreamExt;
use lamco_pipewire::{
    PipeWireThreadCommand, PipeWireThreadManager, PixelFormat, PwStreamState, StreamConfig,
    VideoFrame,
};
use tokio::sync::mpsc::UnboundedReceiver;

use super::linux::keysym_name;
use super::{
    parse_chord, CaptureInput, Chord, FrameFeeder, Hotkey, HotkeyCmd, HotkeyState, HotkeyStatus,
    WakeFn,
};

/// Output size every capture path feeds the encoder (16:9, letterboxed).
const TARGET_W: u32 = 1920;
const TARGET_H: u32 = 1080;
/// Frames per second pumped into FFmpeg's rawvideo input.
pub const FEED_FPS: u64 = 60;
const FRAME_INTERVAL_NS: u64 = 1_000_000_000 / FEED_FPS;
/// PipeWire stream id used for the single monitor stream.
const STREAM_ID: u32 = 1;
/// How long the portal may take to answer a BindShortcuts prompt.
const BIND_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the screen-share picker may stay open.
const CAST_DIALOG_TIMEOUT: Duration = Duration::from_secs(180);
/// First PipeWire frame must arrive within this window.
const STREAM_READY_TIMEOUT: Duration = Duration::from_secs(8);
/// Timeout for PipeWire to acknowledge CreateStream.
const STREAM_REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// Restore token file name under the app data directory.
const RESTORE_TOKEN_FILE: &str = "portal_restore_token";

// ---------------------------------------------------------------- detection

/// Wayland if `WAYLAND_DISPLAY` is non-empty or `XDG_SESSION_TYPE` is
/// `wayland` (case-insensitive). Pure so the decision is unit-tested.
pub fn detect_wayland(wayland_display: Option<&str>, xdg_session_type: Option<&str>) -> bool {
    let has_wayland_display = wayland_display
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    let session_is_wayland = xdg_session_type
        .map(|v| v.trim().eq_ignore_ascii_case("wayland"))
        .unwrap_or(false);
    has_wayland_display || session_is_wayland
}

pub fn wayland_session() -> bool {
    let wd = std::env::var("WAYLAND_DISPLAY").ok();
    let st = std::env::var("XDG_SESSION_TYPE").ok();
    detect_wayland(wd.as_deref(), st.as_deref())
}

/// Banner text for the wizard / Settings. Wayland and plain X11 both return
/// `None`: Wayland captures and binds hotkeys through portals, X11 through
/// x11grab + XGrabKey. Only a session with no display server at all warns.
pub fn session_warning_text(
    display: Option<&str>,
    wayland_display: Option<&str>,
    xdg_session_type: Option<&str>,
) -> Option<String> {
    if detect_wayland(wayland_display, xdg_session_type) {
        return None;
    }
    if display.map(|v| !v.trim().is_empty()).unwrap_or(false) {
        return None;
    }
    Some(
        "No display server found: neither DISPLAY nor WAYLAND_DISPLAY is set. Start Starry inside a graphical X11 or Wayland session."
            .into(),
    )
}

pub fn session_warning() -> Option<String> {
    let display = std::env::var("DISPLAY").ok();
    let wd = std::env::var("WAYLAND_DISPLAY").ok();
    let st = std::env::var("XDG_SESSION_TYPE").ok();
    session_warning_text(display.as_deref(), wd.as_deref(), st.as_deref())
}

// ---------------------------------------------------------------- capture input

/// FFmpeg arguments for raw BGRx/BGR0 frames arriving on stdin at `width` x
/// `height`, scaled and letterboxed into 1920x1080 nv12 for the encoder.
/// `bgr0` ignores the padding byte; `pack_frame` zeroes it anyway.
pub fn raw_input_args(width: u32, height: u32) -> Vec<String> {
    vec![
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "bgr0".into(),
        "-video_size".into(),
        format!("{width}x{height}"),
        "-framerate".into(),
        FEED_FPS.to_string(),
        "-i".into(),
        "pipe:0".into(),
        "-vf".into(),
        format!(
            "scale={TARGET_W}:{TARGET_H}:flags=fast_bilinear:force_original_aspect_ratio=decrease,pad={TARGET_W}:{TARGET_H}:(ow-iw)/2:(oh-ih)/2:color=black,format=nv12"
        ),
    ]
}

/// Pack one CPU PipeWire frame (32-bit BGRx/BGRA/RGBx/RGBA, padded stride,
/// top-down) into tightly packed FFmpeg `bgr0` bytes with the padding byte
/// zeroed. Returns `None` for unsupported formats, DMA-BUF frames, or a
/// buffer too short for `stride * height`.
pub fn pack_frame(frame: &VideoFrame) -> Option<Vec<u8>> {
    let w = frame.width as usize;
    let h = frame.height as usize;
    if w == 0 || h == 0 {
        return None;
    }
    let row = w.checked_mul(4)?;
    let stride = frame.stride as usize;
    if stride < row {
        return None;
    }
    let src = frame.data()?;
    let last_byte = stride.checked_mul(h - 1)?.checked_add(row)?;
    if src.len() < last_byte {
        return None;
    }
    let swap = match &frame.format {
        PixelFormat::BGRx | PixelFormat::BGRA => false,
        PixelFormat::RGBx | PixelFormat::RGBA => true,
        _ => return None,
    };
    let mut out = vec![0u8; row.checked_mul(h)?];
    for y in 0..h {
        let s = &src[y * stride..y * stride + row];
        let d = &mut out[y * row..(y + 1) * row];
        if swap {
            for (sp, dp) in s.chunks_exact(4).zip(d.chunks_exact_mut(4)) {
                dp[0] = sp[2];
                dp[1] = sp[1];
                dp[2] = sp[0];
                dp[3] = 0;
            }
        } else {
            for (sp, dp) in s.chunks_exact(4).zip(d.chunks_exact_mut(4)) {
                dp[0] = sp[0];
                dp[1] = sp[1];
                dp[2] = sp[2];
                dp[3] = 0;
            }
        }
    }
    Some(out)
}

struct PortalCapture {
    rt: tokio::runtime::Runtime,
    _screencast: Screencast,
    session: Session<Screencast>,
}

impl PortalCapture {
    fn close(self) {
        let PortalCapture {
            rt,
            _screencast,
            session,
        } = self;
        let _ = rt.block_on(session.close());
    }
}

fn restore_token_path() -> std::path::PathBuf {
    crate::config::appdata_dir().join(RESTORE_TOKEN_FILE)
}

fn map_cast_error(e: ashpd::Error) -> String {
    match e {
        ashpd::Error::Response(ResponseError::Cancelled) => "screen share was cancelled".into(),
        other => format!("screen share failed: {other}"),
    }
}

async fn open_screencast(
) -> Result<(Screencast, Session<Screencast>, u32, Option<u64>, OwnedFd), String> {
    let proxy = Screencast::new()
        .await
        .map_err(|e| format!("ScreenCast portal unavailable: {e}"))?;
    let session = proxy
        .create_session(CreateSessionOptions::default())
        .await
        .map_err(|e| format!("create screen-cast session: {e}"))?;

    let token_path = restore_token_path();
    let token = std::fs::read_to_string(&token_path)
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let mut select = SelectSourcesOptions::default()
        .set_sources(SourceType::MONITOR)
        .set_multiple(false)
        .set_cursor_mode(CursorMode::EMBEDDED)
        .set_persist_mode(PersistMode::Application);
    if let Some(tok) = token.as_deref() {
        select = select.set_restore_token(tok);
    }
    proxy
        .select_sources(&session, select)
        .await
        .map_err(|e| format!("select screen share source: {e}"))?;

    let start = tokio::time::timeout(
        CAST_DIALOG_TIMEOUT,
        proxy.start(&session, None, StartCastOptions::default()),
    )
    .await
    .map_err(|_| {
        format!(
            "screen share picker timed out after {} s",
            CAST_DIALOG_TIMEOUT.as_secs()
        )
    })?
    .map_err(map_cast_error)?;
    let streams = start.response().map_err(map_cast_error)?;

    let first = streams
        .streams()
        .first()
        .ok_or_else(|| "screen share returned no streams".to_string())?;
    let node_id = first.pipe_wire_node_id();
    let serial = first.pipewire_serial();

    if let Some(tok) = streams.restore_token() {
        if let Some(dir) = token_path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&token_path, tok);
    }

    let fd = proxy
        .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
        .await
        .map_err(|e| format!("open PipeWire remote: {e}"))?;

    Ok((proxy, session, node_id, serial, fd))
}

/// Portal-backed capture input: prompts for a monitor (first run), opens the
/// PipeWire stream, waits for the first usable frame and returns FFmpeg's raw
/// stdin arguments with a frame feeder attached.
pub fn portal_capture_input(_monitor: u32, _encoder: &str) -> Result<CaptureInput, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("portal runtime: {e}"))?;
    let opened = rt.block_on(open_screencast());
    let (screencast, session, node_id, serial, fd) = match opened {
        Ok(v) => v,
        Err(e) => {
            rt.shutdown_background();
            return Err(e);
        }
    };
    let portal = PortalCapture {
        rt,
        _screencast: screencast,
        session,
    };

    let raw_fd = std::os::fd::IntoRawFd::into_raw_fd(fd);
    let mut pw = match PipeWireThreadManager::new(raw_fd) {
        Ok(p) => p,
        Err(e) => {
            // The manager took ownership of `raw_fd` on success only.
            unsafe {
                libc::close(raw_fd);
            }
            portal.close();
            return Err(format!("connect to PipeWire: {e}"));
        }
    };

    let mut config = StreamConfig::new("Starry")
        .with_resolution(TARGET_W, TARGET_H)
        .with_framerate(FEED_FPS as u32)
        .with_dmabuf(false)
        .with_buffer_count(3)
        .with_target_serial(serial);
    // StreamConfig::new prefers BGRA; ask for BGRx so no alpha is blended in.
    config.preferred_format = Some(PixelFormat::BGRx);
    let (resp_tx, resp_rx) = std::sync::mpsc::sync_channel(1);
    if let Err(e) = pw.send_command(PipeWireThreadCommand::CreateStream {
        stream_id: STREAM_ID,
        node_id,
        config,
        response_tx: resp_tx,
    }) {
        let _ = pw.shutdown();
        portal.close();
        return Err(format!("create PipeWire stream: {e}"));
    }
    match resp_rx.recv_timeout(STREAM_REPLY_TIMEOUT) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            let _ = pw.shutdown();
            portal.close();
            return Err(format!("create PipeWire stream: {e}"));
        }
        Err(_) => {
            let _ = pw.shutdown();
            portal.close();
            return Err("PipeWire stream creation timed out".into());
        }
    }

    let deadline = Instant::now() + STREAM_READY_TIMEOUT;
    let mut first: Option<(u32, u32, Vec<u8>)> = None;
    while Instant::now() < deadline {
        if let Some(msg) = pw
            .drain_state_events()
            .into_iter()
            .find_map(|ev| match ev.state {
                PwStreamState::Error(msg) if ev.stream_id == STREAM_ID => Some(msg),
                _ => None,
            })
        {
            let _ = pw.shutdown();
            portal.close();
            return Err(format!("PipeWire stream error: {msg}"));
        }
        let Some(frame) = pw.recv_frame_timeout(Duration::from_millis(250)) else {
            continue;
        };
        if !frame.is_valid() || frame.width == 0 || frame.height == 0 {
            continue;
        }
        if let Some(packed) = pack_frame(&frame) {
            first = Some((frame.width, frame.height, packed));
            break;
        }
    }
    let Some((width, height, first_frame)) = first else {
        let _ = pw.shutdown();
        portal.close();
        return Err(format!(
            "PipeWire delivered no usable video frames within {} s (needs a BGRx/BGRA/RGBx/RGBA CPU frame)",
            STREAM_READY_TIMEOUT.as_secs()
        ));
    };

    let stop = Arc::new(AtomicBool::new(false));
    let latest: Arc<Mutex<Option<Arc<Vec<u8>>>>> =
        Arc::new(Mutex::new(Some(Arc::new(first_frame))));
    let reader = {
        let stop = stop.clone();
        let latest = latest.clone();
        match thread::Builder::new()
            .name("starry-pw-reader".into())
            .spawn(move || pipewire_reader(pw, latest, stop, width, height))
        {
            Ok(h) => h,
            Err(e) => {
                portal.close();
                return Err(format!("spawn PipeWire reader: {e}"));
            }
        }
    };

    let feeder = WaylandFeeder {
        stop,
        latest,
        reader: Some(reader),
        pump: None,
        portal: Some(portal),
    };
    Ok(CaptureInput {
        args: raw_input_args(width, height),
        feeder: Some(Box::new(feeder)),
    })
}

fn pipewire_reader(
    mut pw: PipeWireThreadManager,
    latest: Arc<Mutex<Option<Arc<Vec<u8>>>>>,
    stop: Arc<AtomicBool>,
    width: u32,
    height: u32,
) {
    while !stop.load(Ordering::Acquire) {
        let failed = pw
            .drain_state_events()
            .into_iter()
            .any(|ev| ev.stream_id == STREAM_ID && matches!(ev.state, PwStreamState::Error(_)));
        if failed {
            // Stop the feeder too: dropping FFmpeg's stdin makes the capture
            // child exit with a visible error instead of repeating a stale frame.
            stop.store(true, Ordering::SeqCst);
            break;
        }
        let Some(mut newest) = pw.recv_frame_timeout(Duration::from_millis(200)) else {
            continue;
        };
        // Keep only the freshest frame; the feeder repeats the last one at 60 fps.
        while let Some(f) = pw.try_recv_frame() {
            newest = f;
        }
        if !newest.is_valid() || newest.width != width || newest.height != height {
            continue;
        }
        if let Some(packed) = pack_frame(&newest) {
            if let Ok(mut slot) = latest.lock() {
                *slot = Some(Arc::new(packed));
            }
        }
    }
    let _ = pw.shutdown();
}

/// Writes raw frames to FFmpeg's stdin on a 60 fps clock, repeating the last
/// frame when the compositor has not produced a new one yet.
fn pump_frames(
    mut stdin: ChildStdin,
    latest: Arc<Mutex<Option<Arc<Vec<u8>>>>>,
    stop: Arc<AtomicBool>,
) {
    let interval = Duration::from_nanos(FRAME_INTERVAL_NS);
    let mut anchor = Instant::now();
    let mut sent: u64 = 0;
    let mut last: Option<Arc<Vec<u8>>> = None;
    while !stop.load(Ordering::Acquire) {
        if let Ok(mut slot) = latest.lock() {
            if let Some(f) = slot.take() {
                last = Some(f);
            }
        }
        let Some(frame) = last.as_ref() else {
            thread::sleep(Duration::from_millis(2));
            continue;
        };
        let now = Instant::now();
        let mut due = anchor + Duration::from_nanos(sent.saturating_mul(FRAME_INTERVAL_NS));
        if now > due + interval * 3 {
            // Fell more than three frames behind (stall, scheduling hiccup):
            // resync the clock instead of bursting frames at FFmpeg.
            anchor = now;
            sent = 0;
            due = now;
        }
        if now < due {
            thread::sleep((due - now).min(Duration::from_millis(5)));
            continue;
        }
        if stdin.write_all(frame).is_err() {
            break;
        }
        let _ = stdin.flush();
        sent += 1;
    }
}

pub struct WaylandFeeder {
    stop: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<Arc<Vec<u8>>>>>,
    reader: Option<JoinHandle<()>>,
    pump: Option<JoinHandle<()>>,
    portal: Option<PortalCapture>,
}

impl FrameFeeder for WaylandFeeder {
    fn attach(&mut self, stdin: ChildStdin) {
        if self.pump.is_some() {
            return;
        }
        let stop = self.stop.clone();
        let latest = self.latest.clone();
        if let Ok(h) = thread::Builder::new()
            .name("starry-pw-feeder".into())
            .spawn(move || pump_frames(stdin, latest, stop))
        {
            self.pump = Some(h);
        }
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.pump.take() {
            let _ = h.join();
        }
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
        if let Some(p) = self.portal.take() {
            p.close();
        }
    }
}

impl Drop for WaylandFeeder {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------- global shortcuts

/// Result of running the portal hotkey loop. `Unavailable` hands the command
/// channel and the last known bindings back so the caller can fall through to
/// the X11 loop (XWayland) with the same state.
pub enum PortalRun {
    Finished,
    Unavailable(UnboundedReceiver<HotkeyCmd>, Vec<(Hotkey, String)>),
}

/// Portal hotkey thread entry point. Builds a single-threaded Tokio runtime
/// and drives the D-Bus loop on it; returns `Finished` on shutdown or
/// `Unavailable` when the GlobalShortcuts portal cannot be used.
pub fn run_portal_shortcuts(
    cmd_rx: UnboundedReceiver<HotkeyCmd>,
    initial: Vec<(Hotkey, String)>,
    st: &Arc<Mutex<HotkeyStatus>>,
    tx: &Sender<Hotkey>,
    wake: &WakeFn,
) -> PortalRun {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(_) => return PortalRun::Unavailable(cmd_rx, initial),
    };
    rt.block_on(portal_shortcuts_loop(
        cmd_rx,
        initial,
        st.clone(),
        tx.clone(),
        wake.clone(),
    ))
}

fn shortcut_id(hk: Hotkey) -> String {
    match hk {
        Hotkey::Clip(i) => format!("clip{}", i.min(2)),
        Hotkey::ToggleLong => "long".into(),
    }
}

fn hotkey_from_shortcut_id(id: &str) -> Option<Hotkey> {
    if id == "long" {
        return Some(Hotkey::ToggleLong);
    }
    let n = id.strip_prefix("clip")?.parse::<usize>().ok()?;
    if n < 3 {
        Some(Hotkey::Clip(n))
    } else {
        None
    }
}

fn shortcut_description(hk: Hotkey) -> &'static str {
    match hk {
        Hotkey::Clip(0) => "Save 15 s clip",
        Hotkey::Clip(1) => "Save 30 s clip",
        Hotkey::Clip(2) => "Save 60 s clip",
        Hotkey::Clip(_) => "Save clip",
        Hotkey::ToggleLong => "Start/stop long recording",
    }
}

/// XDG shortcuts trigger string for a parsed chord, e.g. `CTRL+SHIFT+r`,
/// `LOGO+F8`, `F8`. Returns `None` when the key has no X11 keysym name.
pub fn trigger_string(chord: &Chord) -> Option<String> {
    let key = keysym_name(chord.vk)?;
    let mut parts: Vec<&str> = Vec::with_capacity(5);
    if chord.ctrl {
        parts.push("CTRL");
    }
    if chord.alt {
        parts.push("ALT");
    }
    if chord.shift {
        parts.push("SHIFT");
    }
    if chord.win {
        parts.push("LOGO");
    }
    let mut out = parts.join("+");
    if !out.is_empty() {
        out.push('+');
    }
    out.push_str(&key);
    Some(out)
}

fn is_requestable(text: &str) -> bool {
    let trimmed = text.trim();
    !trimmed.is_empty()
        && parse_chord(trimmed)
            .ok()
            .and_then(|c| trigger_string(&c))
            .is_some()
}

fn has_requestable(bindings: &[(Hotkey, String)]) -> bool {
    bindings.iter().any(|(_, text)| is_requestable(text))
}

fn pause_states(states: &[HotkeyState; Hotkey::COUNT]) -> [HotkeyState; Hotkey::COUNT] {
    let mut out = *states;
    for s in out.iter_mut() {
        if *s == HotkeyState::Active {
            *s = HotkeyState::Paused;
        }
    }
    out
}

fn resume_states(states: &[HotkeyState; Hotkey::COUNT]) -> [HotkeyState; Hotkey::COUNT] {
    let mut out = *states;
    for s in out.iter_mut() {
        if *s == HotkeyState::Paused {
            *s = HotkeyState::Active;
        }
    }
    out
}

struct PortalShared {
    proxy: GlobalShortcuts,
    session: Option<Session<GlobalShortcuts>>,
    st: Arc<Mutex<HotkeyStatus>>,
    tx: Sender<Hotkey>,
    wake: WakeFn,
}

struct Registration {
    bindings: Vec<(Hotkey, String)>,
    states: [HotkeyState; Hotkey::COUNT],
    suspended: bool,
    rebind_pending: bool,
}

impl PortalShared {
    fn publish(&self, reg: &Registration) {
        if let Ok(mut guard) = self.st.lock() {
            guard.state = reg.states;
            guard.ready = true;
            guard.suspended = reg.suspended;
        }
    }

    async fn close_session(&mut self) {
        if let Some(session) = self.session.take() {
            let _ = session.close().await;
        }
    }

    /// Close the previous session and bind the current bindings in a fresh
    /// one. One BindShortcuts per session, so a rebind never stacks prompts.
    async fn bind_now(&mut self, reg: &mut Registration) {
        let mut states = [HotkeyState::Failed; Hotkey::COUNT];
        let mut requested: Vec<NewShortcut> = Vec::new();
        let mut requested_hotkeys: Vec<(Hotkey, String)> = Vec::new();
        for (hk, text) in &reg.bindings {
            let idx = hk.index();
            let trimmed = text.trim();
            if trimmed.is_empty() {
                states[idx] = HotkeyState::Pending;
                continue;
            }
            let Some(chord) = parse_chord(trimmed).ok() else {
                continue;
            };
            let Some(trigger) = trigger_string(&chord) else {
                continue;
            };
            // Two actions on the same chord: first requested wins.
            if requested_hotkeys.iter().any(|(_, t)| *t == trigger) {
                continue;
            }
            requested.push(
                NewShortcut::new(shortcut_id(*hk), shortcut_description(*hk))
                    .preferred_trigger(Some(trigger.as_str())),
            );
            requested_hotkeys.push((*hk, trigger));
        }

        self.close_session().await;

        if requested.is_empty() {
            reg.states = states;
            self.publish(reg);
            return;
        }

        let session = match self
            .proxy
            .create_session(CreateSessionOptions::default())
            .await
        {
            Ok(s) => s,
            Err(_) => {
                reg.states = states;
                self.publish(reg);
                return;
            }
        };
        let result = {
            let bind = tokio::time::timeout(
                BIND_TIMEOUT,
                self.proxy.bind_shortcuts(
                    &session,
                    &requested,
                    None,
                    BindShortcutsOptions::default(),
                ),
            )
            .await;
            match bind {
                Ok(Ok(request)) => Some(request.response()),
                Ok(Err(e)) => Some(Err(e)),
                Err(_) => None,
            }
        };
        match result {
            Some(Ok(bound)) => {
                self.session = Some(session);
                for sc in bound.shortcuts() {
                    if let Some(hk) = hotkey_from_shortcut_id(sc.id()) {
                        if requested_hotkeys.iter().any(|(h, _)| *h == hk) {
                            states[hk.index()] = if sc.trigger_description().trim().is_empty() {
                                HotkeyState::Failed
                            } else {
                                HotkeyState::Active
                            };
                        }
                    }
                }
                reg.states = states;
            }
            Some(Err(_)) => {
                // Cancelled or portal-side failure: requestable actions stay Failed.
                self.session = Some(session);
                reg.states = states;
            }
            None => {
                // Bind dialog unanswered for BIND_TIMEOUT: drop the session.
                let _ = session.close().await;
                reg.states = states;
            }
        }
        self.publish(reg);
    }
}

async fn portal_shortcuts_loop(
    mut cmd_rx: UnboundedReceiver<HotkeyCmd>,
    initial: Vec<(Hotkey, String)>,
    st: Arc<Mutex<HotkeyStatus>>,
    tx: Sender<Hotkey>,
    wake: WakeFn,
) -> PortalRun {
    let proxy = match GlobalShortcuts::new().await {
        Ok(p) => p,
        Err(_) => return PortalRun::Unavailable(cmd_rx, initial),
    };
    let activated_stream = match proxy.receive_activated().await {
        Ok(s) => s,
        Err(_) => return PortalRun::Unavailable(cmd_rx, initial),
    };
    tokio::pin!(activated_stream);
    let session = match proxy.create_session(CreateSessionOptions::default()).await {
        Ok(s) => s,
        Err(_) => return PortalRun::Unavailable(cmd_rx, initial),
    };

    let mut shared = PortalShared {
        proxy,
        session: Some(session),
        st,
        tx,
        wake,
    };
    let mut reg = Registration {
        bindings: initial,
        states: [HotkeyState::Pending; Hotkey::COUNT],
        suspended: false,
        rebind_pending: false,
    };

    // Initial bind: the portal shows its shortcut permission dialog once.
    if has_requestable(&reg.bindings) {
        shared.bind_now(&mut reg).await;
    } else {
        shared.publish(&reg);
    }

    loop {
        let mut portal_gone = false;
        tokio::select! {
            biased;
            act = activated_stream.next() => {
                match act {
                    Some(a) => {
                        if !reg.suspended {
                            if let Some(hk) = hotkey_from_shortcut_id(a.shortcut_id()) {
                                if reg.states[hk.index()] == HotkeyState::Active
                                    && shared.tx.send(hk).is_ok()
                                {
                                    (shared.wake)();
                                }
                            }
                        }
                    }
                    None => portal_gone = true,
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    None | Some(HotkeyCmd::Shutdown) => {
                        shared.close_session().await;
                        return PortalRun::Finished;
                    }
                    Some(HotkeyCmd::Bind(new_bindings)) => {
                        reg.bindings = new_bindings;
                        if reg.suspended {
                            // Applied on Resume so the bind dialog does not
                            // pop up under the chord recorder.
                            reg.rebind_pending = true;
                            reg.states = [HotkeyState::Paused; Hotkey::COUNT];
                            shared.publish(&reg);
                        } else {
                            reg.rebind_pending = false;
                            shared.bind_now(&mut reg).await;
                        }
                    }
                    Some(HotkeyCmd::Suspend) => {
                        if !reg.suspended {
                            reg.suspended = true;
                            reg.states = pause_states(&reg.states);
                            shared.publish(&reg);
                        }
                    }
                    Some(HotkeyCmd::Resume) => {
                        if reg.suspended {
                            reg.suspended = false;
                            // Only rebind when bindings actually changed while
                            // suspended; a cancelled bind dialog must not pop
                            // up again every time chord capture ends.
                            if reg.rebind_pending {
                                reg.rebind_pending = false;
                                shared.bind_now(&mut reg).await;
                            } else {
                                reg.states = resume_states(&reg.states);
                                shared.publish(&reg);
                            }
                        }
                    }
                }
            }
        }
        if portal_gone {
            shared.close_session().await;
            return PortalRun::Unavailable(cmd_rx, reg.bindings);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lamco_pipewire::FrameBuffer;

    fn test_frame(
        width: u32,
        height: u32,
        stride: u32,
        format: PixelFormat,
        data: Vec<u8>,
    ) -> VideoFrame {
        let mut f = VideoFrame::new(1, width, height, stride, format, 0);
        f.buffer = FrameBuffer::Memory(Arc::new(data));
        f
    }

    #[test]
    fn detects_wayland_from_display_or_session_type() {
        assert!(detect_wayland(Some("wayland-0"), None));
        assert!(detect_wayland(None, Some("wayland")));
        assert!(detect_wayland(None, Some("Wayland")));
        assert!(!detect_wayland(Some(""), Some("x11")));
        assert!(!detect_wayland(None, None));
        assert!(!detect_wayland(Some("   "), Some("tty")));
    }

    #[test]
    fn session_warning_only_when_no_display_at_all() {
        assert!(session_warning_text(None, None, None).is_some());
        assert!(session_warning_text(Some(""), Some(""), Some("tty")).is_some());
        assert!(session_warning_text(Some(":0"), None, Some("x11")).is_none());
        assert!(session_warning_text(None, Some("wayland-0"), None).is_none());
        assert!(session_warning_text(Some(":0"), Some("wayland-0"), Some("wayland")).is_none());
        let msg = session_warning_text(None, None, None).unwrap();
        assert!(msg.contains("DISPLAY") && msg.contains("WAYLAND_DISPLAY"));
    }

    #[test]
    fn trigger_strings_follow_xdg_shortcuts_grammar() {
        let c = parse_chord("Ctrl+Shift+R").unwrap();
        assert_eq!(trigger_string(&c).as_deref(), Some("CTRL+SHIFT+r"));
        let c = parse_chord("F8").unwrap();
        assert_eq!(trigger_string(&c).as_deref(), Some("F8"));
        let c = parse_chord("Super+Alt+F1").unwrap();
        assert_eq!(trigger_string(&c).as_deref(), Some("ALT+LOGO+F1"));
        let c = parse_chord("Super+F5").unwrap();
        assert_eq!(trigger_string(&c).as_deref(), Some("LOGO+F5"));
        let c = parse_chord("Ctrl+PrintScreen").unwrap();
        assert_eq!(trigger_string(&c).as_deref(), Some("CTRL+Print"));
    }

    #[test]
    fn shortcut_ids_round_trip() {
        for hk in [
            Hotkey::Clip(0),
            Hotkey::Clip(1),
            Hotkey::Clip(2),
            Hotkey::ToggleLong,
        ] {
            assert_eq!(hotkey_from_shortcut_id(&shortcut_id(hk)), Some(hk));
        }
        assert_eq!(hotkey_from_shortcut_id("clip3"), None);
        assert_eq!(hotkey_from_shortcut_id("nope"), None);
        assert_eq!(hotkey_from_shortcut_id("clipx"), None);
    }

    #[test]
    fn raw_args_pipe_rawvideo_into_1080p_scale() {
        let args = raw_input_args(2560, 1440);
        let i = args.iter().position(|a| a == "-i").unwrap();
        assert_eq!(args[i + 1], "pipe:0");
        assert!(args.windows(2).any(|w| w[0] == "-f" && w[1] == "rawvideo"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "-pix_fmt" && w[1] == "bgr0"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "-video_size" && w[1] == "2560x1440"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "-framerate" && w[1] == "60"));
        let vf = args.iter().position(|a| a == "-vf").unwrap();
        assert!(vf > i);
        assert!(args[vf + 1].contains("scale=1920:1080"));
        assert!(args[vf + 1].ends_with("format=nv12"));
    }

    #[test]
    fn packs_bgrx_rows_with_stride_padding() {
        let stride = 2 * 4 + 2;
        let mut data = vec![0xAAu8; stride * 2];
        data[0..4].copy_from_slice(&[1, 2, 3, 9]);
        data[4..8].copy_from_slice(&[4, 5, 6, 9]);
        data[stride..stride + 4].copy_from_slice(&[7, 8, 9, 9]);
        data[stride + 4..stride + 8].copy_from_slice(&[10, 11, 12, 9]);
        let frame = test_frame(2, 2, stride as u32, PixelFormat::BGRx, data);
        let out = pack_frame(&frame).expect("bgrx packs");
        assert_eq!(out, vec![1, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0, 10, 11, 12, 0]);
    }

    #[test]
    fn swaps_rgbx_channel_order_and_rejects_other_formats() {
        let frame = test_frame(1, 1, 4, PixelFormat::RGBx, vec![10, 20, 30, 99]);
        assert_eq!(pack_frame(&frame).unwrap(), vec![30, 20, 10, 0]);
        let nv12 = test_frame(1, 1, 4, PixelFormat::NV12, vec![1, 2, 3, 4]);
        assert!(pack_frame(&nv12).is_none());
        // stride shorter than one row is rejected, not read out of bounds.
        let bad = test_frame(2, 1, 4, PixelFormat::BGRx, vec![0; 4]);
        assert!(pack_frame(&bad).is_none());
        let short = test_frame(1, 2, 4, PixelFormat::BGRx, vec![0; 4]);
        assert!(pack_frame(&short).is_none());
    }

    #[test]
    fn pause_and_resume_only_touch_active_entries() {
        let states = [
            HotkeyState::Active,
            HotkeyState::Failed,
            HotkeyState::Pending,
            HotkeyState::Active,
        ];
        let paused = pause_states(&states);
        assert_eq!(
            paused,
            [
                HotkeyState::Paused,
                HotkeyState::Failed,
                HotkeyState::Pending,
                HotkeyState::Paused
            ]
        );
        assert_eq!(resume_states(&paused), states);
    }

    #[test]
    fn requestable_skips_empty_and_unparseable_chords() {
        let bindings = vec![
            (Hotkey::Clip(0), String::new()),
            (Hotkey::Clip(1), "not a chord".into()),
            (Hotkey::Clip(2), "F8".into()),
        ];
        assert!(has_requestable(&bindings));
        let none = vec![
            (Hotkey::Clip(0), String::new()),
            (Hotkey::Clip(1), "   ".into()),
        ];
        assert!(!has_requestable(&none));
    }
}
