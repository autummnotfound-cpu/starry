//! Linux backend: X11 / XWayland global hotkeys via XGrabKey, /proc process
//! metrics, Xlib game labels, xrandr monitor discovery, xdg-open shell
//! helpers, XDG autostart and system font discovery. Capture uses FFmpeg's
//! x11grab and audio comes from the PulseAudio/PipeWire monitor (see
//! `audio.rs`). On a Wayland session, capture and hotkeys route through the
//! XDG desktop portals in `linux_wayland.rs` instead.

use std::ffi::{c_void, CStr, CString};
use std::os::raw::{c_int, c_uint};
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use x11_dl::xlib::{self, Xlib};

use super::linux_wayland::{self, PortalRun};
use super::{
    parse_chord, CaptureInput, Chord, Hotkey, HotkeyCmd, HotkeyState, HotkeyStatus, TrayEvent,
    TrayHandle, TrayInfo, WakeFn,
};

pub const FFMPEG_EXE: &str = "ffmpeg";
pub const FFPROBE_EXE: &str = "ffprobe";
pub const FFPLAY_EXE: &str = "ffplay";
pub const ENCODER_CANDIDATES: &[&str] = &["h264_nvenc", "h264_qsv", "libx264"];
pub const TRAY_SUPPORTED: bool = false;
pub const PLATFORM_NAME: &str = "Linux";

pub fn hide_console(_cmd: &mut Command) {}

// ---------------------------------------------------------------- clock

static CLOCK_EPOCH: OnceLock<Instant> = OnceLock::new();

/// Monotonic nanoseconds since the first call. Only differences matter to
/// callers; they convert with `qpc_freq()`.
pub fn qpc_now() -> i64 {
    let start = CLOCK_EPOCH.get_or_init(Instant::now);
    start.elapsed().as_nanos() as i64
}

pub fn qpc_freq() -> i64 {
    1_000_000_000
}

/// No working-set trimming on Linux; the kernel reclaims file cache on its own.
pub fn trim_working_set(_pid: Option<u32>) {}

// ---------------------------------------------------------------- hotkeys

type XErrHandler = unsafe extern "C" fn(*mut xlib::Display, *mut xlib::XErrorEvent) -> c_int;

static LAST_X_ERROR: AtomicU32 = AtomicU32::new(0);
static PREV_X_ERROR: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static X_ERR_INSTALLED: Once = Once::new();

unsafe extern "C" fn on_x_error(dpy: *mut xlib::Display, ev: *mut xlib::XErrorEvent) -> c_int {
    if !ev.is_null() {
        LAST_X_ERROR.store((*ev).error_code as u32, Ordering::SeqCst);
    }
    let prev = PREV_X_ERROR.load(Ordering::SeqCst);
    if !prev.is_null() {
        let f: XErrHandler = std::mem::transmute(prev);
        return f(dpy, ev);
    }
    0
}

/// Route X errors through `on_x_error` once per process. Installing it from
/// both the hotkey thread and the foreground watcher used to chain the
/// handler onto itself; the old pointer then pointed back at our own handler
/// and a single BadWindow recursed until the stack ran out.
fn ensure_x_error_handler(xlib: &Xlib) {
    X_ERR_INSTALLED.call_once(|| unsafe {
        let prev = (xlib.XSetErrorHandler)(Some(on_x_error));
        PREV_X_ERROR.store(
            prev.map(|f| f as *const () as *mut c_void)
                .unwrap_or(std::ptr::null_mut()),
            Ordering::SeqCst,
        );
    });
}

/// X11 keysym name for an abstract key id (see `platform::KEY_TABLE`).
pub(super) fn keysym_name(id: u32) -> Option<String> {
    if (b'A' as u32..=b'Z' as u32).contains(&id) {
        return Some(((id as u8) as char).to_ascii_lowercase().to_string());
    }
    if (b'0' as u32..=b'9' as u32).contains(&id) {
        return Some(((id as u8) as char).to_string());
    }
    if (0x70..=0x87).contains(&id) {
        return Some(format!("F{}", id - 0x70 + 1));
    }
    let name = match id {
        0x2C => "Print",
        0x2D => "Insert",
        0x2E => "Delete",
        0x24 => "Home",
        0x23 => "End",
        0x21 => "Prior",
        0x22 => "Next",
        0x13 => "Pause",
        0x91 => "Scroll_Lock",
        0x20 => "space",
        0x09 => "Tab",
        0x08 => "BackSpace",
        0x0D => "Return",
        0x26 => "Up",
        0x28 => "Down",
        0x25 => "Left",
        0x27 => "Right",
        0x90 => "Num_Lock",
        _ => return None,
    };
    Some(name.to_string())
}

fn x11_mods(c: &Chord) -> c_uint {
    let mut m = 0;
    if c.ctrl {
        m |= xlib::ControlMask;
    }
    if c.alt {
        m |= xlib::Mod1Mask;
    }
    if c.shift {
        m |= xlib::ShiftMask;
    }
    if c.win {
        m |= xlib::Mod4Mask;
    }
    m
}

/// Lock-key variants every grab is duplicated for so Caps Lock / Num Lock do
/// not swallow the chord.
const IGNORE_MODS: [c_uint; 4] = [
    0,
    xlib::LockMask,
    xlib::Mod2Mask,
    xlib::LockMask | xlib::Mod2Mask,
];

struct Grab {
    keycode: u8,
    /// Full modifier mask including the lock variant this grab was made for.
    mods: c_uint,
    hk: Hotkey,
}

struct Grabber<'a> {
    xlib: &'a Xlib,
    dpy: *mut xlib::Display,
    root: xlib::Window,
    grabs: Vec<Grab>,
}

impl<'a> Grabber<'a> {
    unsafe fn ungrab_all(&mut self) {
        let ungrab = self.xlib.XUngrabKey;
        for g in self.grabs.drain(..) {
            let _ = ungrab(self.dpy, g.keycode as c_int, g.mods, self.root);
        }
        let _ = (self.xlib.XSync)(self.dpy, 0);
    }

    unsafe fn set_status(&self, st: &Arc<Mutex<HotkeyStatus>>, states: [HotkeyState; Hotkey::COUNT], suspended: bool) {
        let mut guard = st.lock().unwrap();
        guard.state = states;
        guard.ready = true;
        guard.suspended = suspended;
    }

    unsafe fn grab_all(&mut self, bindings: &[(Hotkey, String)], st: &Arc<Mutex<HotkeyStatus>>) {
        let mut states = [HotkeyState::Failed; Hotkey::COUNT];
        let mut seen: Vec<(u8, c_uint)> = Vec::new();
        for (hk, chord_text) in bindings {
            let idx = hk.index();
            if chord_text.trim().is_empty() {
                states[idx] = HotkeyState::Pending;
                continue;
            }
            let Ok(chord) = parse_chord(chord_text) else {
                continue;
            };
            let Some(name) = keysym_name(chord.vk) else {
                continue;
            };
            let Ok(cname) = CString::new(name) else {
                continue;
            };
            let keysym = (self.xlib.XStringToKeysym)(cname.as_ptr());
            if keysym == 0 {
                continue;
            }
            let keycode = (self.xlib.XKeysymToKeycode)(self.dpy, keysym);
            if keycode == 0 {
                continue;
            }
            let mods = x11_mods(&chord);
            // Two actions on the same chord: first grab wins, second reports Failed.
            if seen.iter().any(|(kc, m)| *kc == keycode && *m == mods) {
                continue;
            }
            let mut ok = true;
            let mut taken: Vec<(u8, c_uint)> = Vec::new();
            for extra in IGNORE_MODS {
                LAST_X_ERROR.store(0, Ordering::SeqCst);
                let _ = (self.xlib.XGrabKey)(
                    self.dpy,
                    keycode as c_int,
                    mods | extra,
                    self.root,
                    1,
                    xlib::GrabModeAsync,
                    xlib::GrabModeAsync,
                );
                let _ = (self.xlib.XSync)(self.dpy, 0);
                if LAST_X_ERROR.load(Ordering::SeqCst) != 0 {
                    ok = false;
                    break;
                }
                taken.push((keycode, mods | extra));
            }
            if ok {
                for (kc, m) in &taken {
                    self.grabs.push(Grab {
                        keycode: *kc,
                        mods: *m,
                        hk: *hk,
                    });
                }
                seen.push((keycode, mods));
                states[idx] = HotkeyState::Active;
            } else {
                for (_, m) in &taken {
                    let _ = (self.xlib.XUngrabKey)(self.dpy, keycode as c_int, *m, self.root);
                }
            }
        }
        let _ = (self.xlib.XSync)(self.dpy, 0);
        self.set_status(st, states, false);
    }
}

pub struct HotkeyHandle {
    tx: UnboundedSender<HotkeyCmd>,
    /// Write end of the self-pipe that wakes `poll` in the hotkey thread.
    wake_fd: Option<RawFd>,
    join: Option<JoinHandle<()>>,
}

impl HotkeyHandle {
    pub fn send(&self, cmd: HotkeyCmd) {
        let _ = self.tx.send(cmd);
        if let Some(fd) = self.wake_fd {
            let byte = 1u8;
            unsafe {
                // Non-blocking: a full pipe already has the thread awake.
                let _ = libc::write(fd, &byte as *const u8 as *const c_void, 1);
            }
        }
    }
}

impl Drop for HotkeyHandle {
    fn drop(&mut self) {
        self.send(HotkeyCmd::Shutdown);
        if let Some(j) = self.join.take() {
            // The Wayland portal loop may be waiting on a BindShortcuts dialog
            // for up to BIND_TIMEOUT; never stall app shutdown on it. The
            // thread owns its state and dies with the process.
            let deadline = Instant::now() + Duration::from_millis(1500);
            while !j.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if j.is_finished() {
                let _ = j.join();
            }
        }
        if let Some(fd) = self.wake_fd.take() {
            unsafe {
                let _ = libc::close(fd);
            }
        }
    }
}

/// Registers global hotkeys on a dedicated X11 thread. The handle rebinds,
/// suspends and shuts the thread down; per-action results land in `status`.
/// The thread blocks in `poll(2)` on the X connection and a self-pipe instead
/// of polling both every 8 ms, so an idle Starry burns no wakeups.
pub fn spawn_hotkey_thread(
    tx: Sender<Hotkey>,
    initial: Vec<(Hotkey, String)>,
    status: Arc<Mutex<HotkeyStatus>>,
    wake: WakeFn,
) -> HotkeyHandle {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<HotkeyCmd>();
    // Self-pipe: both ends non-blocking and close-on-exec so ffmpeg/ffplay
    // children never inherit them.
    let mut raw = [0 as c_int; 2];
    let pipe_ok = unsafe {
        if libc::pipe(raw.as_mut_ptr()) == 0 {
            for fd in raw {
                let fl = libc::fcntl(fd, libc::F_GETFL);
                if fl >= 0 {
                    libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                }
                let fdfl = libc::fcntl(fd, libc::F_GETFD);
                if fdfl >= 0 {
                    libc::fcntl(fd, libc::F_SETFD, fdfl | libc::FD_CLOEXEC);
                }
            }
            true
        } else {
            false
        }
    };
    let (read_fd, write_fd) = if pipe_ok {
        (Some(raw[0]), Some(raw[1]))
    } else {
        (None, None)
    };
    let st = status;
    let join = thread::spawn(move || {
        if linux_wayland::wayland_session() {
            match linux_wayland::run_portal_shortcuts(cmd_rx, initial, &st, &tx, &wake) {
                PortalRun::Finished => {
                    if let Some(fd) = read_fd {
                        unsafe {
                            let _ = libc::close(fd);
                        }
                    }
                    return;
                }
                PortalRun::Unavailable(cmd_rx, initial) => {
                    x11_hotkey_loop(cmd_rx, read_fd, initial, st, tx, wake);
                }
            }
        } else {
            x11_hotkey_loop(cmd_rx, read_fd, initial, st, tx, wake);
        }
    });
    HotkeyHandle {
        tx: cmd_tx,
        wake_fd: write_fd,
        join: Some(join),
    }
}

/// X11 / XWayland hotkey loop: grabs every chord on the root window with
/// XGrabKey and serves `poll(2)` on the X connection and the self-pipe.
fn x11_hotkey_loop(
    mut cmd_rx: UnboundedReceiver<HotkeyCmd>,
    read_fd: Option<RawFd>,
    initial: Vec<(Hotkey, String)>,
    st: Arc<Mutex<HotkeyStatus>>,
    tx: Sender<Hotkey>,
    wake: WakeFn,
) {
    let opened = Xlib::open().ok().and_then(|xlib| {
        let dpy = unsafe { (xlib.XOpenDisplay)(std::ptr::null()) };
        if dpy.is_null() {
            None
        } else {
            Some((xlib, dpy))
        }
    });
    let Some((xlib, dpy)) = opened else {
        if let Ok(mut guard) = st.lock() {
            guard.state = [HotkeyState::Failed; Hotkey::COUNT];
            guard.ready = true;
        }
        if let Some(fd) = read_fd {
            unsafe {
                let _ = libc::close(fd);
            }
        }
        return;
    };
    unsafe {
        ensure_x_error_handler(&xlib);
        let root = (xlib.XDefaultRootWindow)(dpy);
        let mut g = Grabber {
            xlib: &xlib,
            dpy,
            root,
            grabs: Vec::new(),
        };
        let mut bindings = initial;
        g.grab_all(&bindings, &st);
        let mut suspended = false;
        let mut running = true;
        let mut ev: xlib::XEvent = std::mem::zeroed();
        let lock_mask = xlib::LockMask | xlib::Mod2Mask;
        let xfd = (xlib.XConnectionNumber)(dpy);
        let mut pfds = [
            libc::pollfd {
                fd: xfd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: read_fd.unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        while running {
            loop {
                match cmd_rx.try_recv() {
                    Ok(HotkeyCmd::Bind(new_bindings)) => {
                        g.ungrab_all();
                        bindings = new_bindings;
                        if suspended {
                            let mut guard = st.lock().unwrap();
                            guard.state = [HotkeyState::Paused; Hotkey::COUNT];
                            guard.ready = true;
                            guard.suspended = true;
                        } else {
                            g.grab_all(&bindings, &st);
                        }
                    }
                    Ok(HotkeyCmd::Suspend) => {
                        if !suspended {
                            suspended = true;
                            g.ungrab_all();
                            let mut guard = st.lock().unwrap();
                            guard.suspended = true;
                            for s in guard.state.iter_mut() {
                                if *s == HotkeyState::Active {
                                    *s = HotkeyState::Paused;
                                }
                            }
                        }
                    }
                    Ok(HotkeyCmd::Resume) => {
                        if suspended {
                            suspended = false;
                            g.grab_all(&bindings, &st);
                        }
                    }
                    Ok(HotkeyCmd::Shutdown) => {
                        running = false;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        running = false;
                        break;
                    }
                }
            }
            if !running {
                break;
            }
            while (xlib.XPending)(dpy) > 0 {
                (xlib.XNextEvent)(dpy, &mut ev);
                // KeyRelease is ignored on purpose: auto-repeat is debounced
                // in the app so a held key cannot fire the same action twice
                // within one repeat window.
                if ev.type_ == xlib::KeyPress {
                    let key = &ev.key;
                    let state = (key.state & !lock_mask) as c_uint;
                    let code = key.keycode as u8;
                    if let Some(reg) = g
                        .grabs
                        .iter()
                        .find(|r| r.keycode == code && r.mods == state)
                    {
                        if !suspended && tx.send(reg.hk).is_ok() {
                            wake();
                        }
                    }
                }
            }
            pfds[0].revents = 0;
            pfds[1].revents = 0;
            // With no self-pipe the loop falls back to a 50 ms timeout.
            let timeout = if read_fd.is_some() { -1 } else { 50 };
            let n = libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout);
            if n < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
            if pfds[1].revents & libc::POLLIN != 0 {
                let mut buf = [0u8; 64];
                loop {
                    let r = libc::read(
                        pfds[1].fd,
                        buf.as_mut_ptr() as *mut c_void,
                        buf.len(),
                    );
                    if r <= 0 {
                        break;
                    }
                }
            }
            if pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                // X server connection is gone; nothing left to grab.
                break;
            }
        }
        g.ungrab_all();
        let _ = (xlib.XCloseDisplay)(dpy);
    }
    if let Some(fd) = read_fd {
        unsafe {
            let _ = libc::close(fd);
        }
    }
}

// ---------------------------------------------------------------- tray

/// Linux has no tray icon in this build; the app hides tray-only settings
/// when `TRAY_SUPPORTED` is false.
pub fn spawn_tray(_initial: TrayInfo, _wake: WakeFn) -> Option<(TrayHandle, Receiver<TrayEvent>)> {
    None
}

/// Linux has no tray in this build, so there is no hidden-to-tray state to
/// return from; the window manager handles minimize/restore itself.
pub fn tray_hide_window(_hwnd: isize) {}

pub fn tray_show_window(_hwnd: isize) {}

// ---------------------------------------------------------------- display / monitors

fn run_quiet(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).to_string())
}

#[derive(Clone, Debug)]
struct MonitorInfo {
    name: String,
    width: u32,
    height: u32,
    x: i32,
    y: i32,
}

/// xrandr costs a process spawn, so the layout is cached briefly. Monitors
/// rarely change and a stale entry for a few seconds is harmless.
const MONITOR_TTL: Duration = Duration::from_secs(8);

static MONITORS: OnceLock<Mutex<(Instant, Vec<MonitorInfo>)>> = OnceLock::new();

/// Parse one `xrandr --listmonitors` row, e.g.
/// ` 0: +*DP-1 2560/597x1440/336+0+0  DP-1` (or `+-1920+0` for negative X).
fn parse_monitor_line(line: &str) -> Option<(u32, MonitorInfo)> {
    let mut parts = line.split_whitespace();
    let index = parts.next()?.trim_end_matches(':').parse::<u32>().ok()?;
    let name_tok = parts.next()?;
    let geom = parts.next()?;
    // <W>/<Wmm>x<H>/<Hmm>+<X>+<Y>
    let (w_str, rest) = geom.split_once('/')?;
    let (_wmm, rest) = rest.split_once('x')?;
    let (h_str, rest) = rest.split_once('/')?;
    let (_hmm, rest) = rest.split_once('+')?;
    let (x_str, y_str) = rest.split_once('+')?;
    let width = w_str.parse::<u32>().ok()?;
    let height = h_str.parse::<u32>().ok()?;
    let x = x_str.parse::<i32>().ok()?;
    let y = y_str.parse::<i32>().ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    let name = name_tok.trim_start_matches(['+', '*']).to_string();
    Some((
        index,
        MonitorInfo {
            name,
            width,
            height,
            x,
            y,
        },
    ))
}

fn monitors() -> Vec<MonitorInfo> {
    let cell = MONITORS.get_or_init(|| {
        Mutex::new((
            Instant::now() - Duration::from_secs(3600),
            Vec::new(),
        ))
    });
    let mut guard = cell.lock().unwrap();
    if !guard.1.is_empty() && guard.0.elapsed() < MONITOR_TTL {
        return guard.1.clone();
    }
    let mut list: Vec<MonitorInfo> = Vec::new();
    if let Some(out) = run_quiet("xrandr", &["--listmonitors"]) {
        for line in out.lines() {
            if let Some((idx, info)) = parse_monitor_line(line) {
                let idx = idx as usize;
                if idx == list.len() {
                    list.push(info);
                } else if idx < list.len() {
                    list[idx] = info;
                } else {
                    list.push(info);
                }
            }
        }
    }
    if list.is_empty() {
        // xrandr missing or failed: one logical screen. width 0 tells
        // capture_input_args to let x11grab take the full root window.
        list.push(MonitorInfo {
            name: String::new(),
            width: 0,
            height: 0,
            x: 0,
            y: 0,
        });
    }
    *guard = (Instant::now(), list.clone());
    list
}

pub fn monitor_count() -> u32 {
    if linux_wayland::wayland_session() {
        // Portal ScreenCast records a single chosen monitor; the picker has
        // exactly one entry.
        return 1;
    }
    monitors().len().max(1) as u32
}

/// Short label for a monitor picker entry, e.g. "Display 1 · DP-1".
pub fn monitor_label(index: u32) -> String {
    if linux_wayland::wayland_session() {
        return format!("Display {} \u{00b7} System screen share", index + 1);
    }
    let list = monitors();
    if let Some(m) = list.get(index as usize) {
        if !m.name.is_empty() {
            return format!("Display {} · {}", index + 1, m.name);
        }
    }
    format!("Display {}", index + 1)
}

/// Human-readable caveat about the session type, shown as a banner in the
/// wizard and Settings. Wayland uses the XDG portals and X11 uses x11grab /
/// XGrabKey, so only a session with no display server at all warns.
pub fn session_warning() -> Option<String> {
    linux_wayland::session_warning()
}

// ---------------------------------------------------------------- foreground app

fn process_comm(pid: u32) -> Option<String> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let name = text.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

static FG_LABEL: OnceLock<Arc<Mutex<String>>> = OnceLock::new();
static FG_STARTED: Once = Once::new();

fn foreground_cell() -> &'static Arc<Mutex<String>> {
    FG_LABEL.get_or_init(|| Arc::new(Mutex::new("Desktop".into())))
}

/// Executable name of the focused window, used to label clips. A background
/// X11 thread refreshes the cached value every 350 ms through Xlib, so no
/// `xprop` process is spawned per clip. Desktop shells, file managers and
/// Starry itself fall back to "Desktop".
pub fn foreground_game_label() -> String {
    FG_STARTED.call_once(|| {
        let cell = foreground_cell().clone();
        let _ = thread::spawn(move || foreground_watch_loop(cell));
    });
    match foreground_cell().lock() {
        Ok(g) => g.clone(),
        Err(_) => "Desktop".into(),
    }
}

fn foreground_watch_loop(cell: Arc<Mutex<String>>) {
    let opened = Xlib::open().ok().and_then(|xlib| {
        let dpy = unsafe { (xlib.XOpenDisplay)(std::ptr::null()) };
        if dpy.is_null() {
            None
        } else {
            Some((xlib, dpy))
        }
    });
    let Some((xlib, dpy)) = opened else {
        return;
    };
    ensure_x_error_handler(&xlib);
    let mut last = String::from("Desktop");
    loop {
        let label = unsafe { focused_label(&xlib, dpy) };
        if label != last {
            last = label.clone();
            if let Ok(mut g) = cell.lock() {
                *g = label;
            }
        }
        thread::sleep(Duration::from_millis(350));
    }
}

/// Read `_NET_ACTIVE_WINDOW` (falling back to the input focus), then resolve
/// `_NET_WM_PID` to `/proc/<pid>/comm`, or `WM_CLASS` when the pid is absent.
unsafe fn focused_label(xlib: &Xlib, dpy: *mut xlib::Display) -> String {
    let root = (xlib.XDefaultRootWindow)(dpy);
    let atom = |name: &str| -> xlib::Atom {
        match CString::new(name) {
            Ok(c) => (xlib.XInternAtom)(dpy, c.as_ptr(), 1),
            Err(_) => 0,
        }
    };
    let active_atom = atom("_NET_ACTIVE_WINDOW");
    let pid_atom = atom("_NET_WM_PID");

    let mut win: xlib::Window = 0;
    if active_atom != 0 {
        let mut actual_type: xlib::Atom = 0;
        let mut actual_format: c_int = 0;
        let mut nitems: std::os::raw::c_ulong = 0;
        let mut bytes_after: std::os::raw::c_ulong = 0;
        let mut data: *mut u8 = std::ptr::null_mut();
        let status = (xlib.XGetWindowProperty)(
            dpy,
            root,
            active_atom,
            0,
            1,
            0,
            xlib::XA_WINDOW,
            &mut actual_type,
            &mut actual_format,
            &mut nitems,
            &mut bytes_after,
            &mut data,
        );
        if status == 0 && !data.is_null() {
            if nitems >= 1 && actual_format == 32 {
                // Format-32 property data arrives as an array of C longs.
                win = *(data as *const xlib::Window);
            }
            (xlib.XFree)(data as *mut c_void);
        }
    }
    if win == 0 {
        let mut focus: xlib::Window = 0;
        let mut revert: c_int = 0;
        (xlib.XGetInputFocus)(dpy, &mut focus, &mut revert);
        // 0 = None, 1 = PointerRoot: no single window owns the focus.
        if focus > 1 {
            win = focus;
        }
    }
    if win == 0 {
        return "Desktop".into();
    }

    let mut name = String::new();
    if pid_atom != 0 {
        let mut actual_type: xlib::Atom = 0;
        let mut actual_format: c_int = 0;
        let mut nitems: std::os::raw::c_ulong = 0;
        let mut bytes_after: std::os::raw::c_ulong = 0;
        let mut data: *mut u8 = std::ptr::null_mut();
        let status = (xlib.XGetWindowProperty)(
            dpy,
            win,
            pid_atom,
            0,
            1,
            0,
            xlib::XA_CARDINAL,
            &mut actual_type,
            &mut actual_format,
            &mut nitems,
            &mut bytes_after,
            &mut data,
        );
        if status == 0 && !data.is_null() {
            if nitems >= 1 && actual_format == 32 {
                let pid = *(data as *const std::os::raw::c_long) as u32;
                if pid != 0 {
                    if let Some(comm) = process_comm(pid) {
                        name = comm;
                    }
                }
            }
            (xlib.XFree)(data as *mut c_void);
        }
    }
    if name.is_empty() {
        let mut hint: xlib::XClassHint = std::mem::zeroed();
        if (xlib.XGetClassHint)(dpy, win, &mut hint) != 0 {
            let read = |ptr: *mut std::os::raw::c_char| -> String {
                if ptr.is_null() {
                    return String::new();
                }
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            };
            let res_name = read(hint.res_name);
            let res_class = read(hint.res_class);
            if !hint.res_name.is_null() {
                (xlib.XFree)(hint.res_name as *mut c_void);
            }
            if !hint.res_class.is_null() {
                (xlib.XFree)(hint.res_class as *mut c_void);
            }
            name = if !res_class.is_empty() {
                res_class
            } else {
                res_name
            };
        }
    }

    let lower = name.to_ascii_lowercase();
    let desktop_like = lower.is_empty()
        || lower == "starry"
        || lower == "desktop"
        || lower == "xprop"
        || lower.contains("gnome-shell")
        || lower.contains("plasmashell")
        || lower.contains("kwin")
        || lower.contains("xfdesktop")
        || lower.contains("cinnamon")
        || lower.contains("mate-panel")
        || lower.contains("nautilus")
        || lower.contains("nemo")
        || lower.contains("dolphin")
        || lower.contains("thunar")
        || lower.contains("pcmanfm");
    if desktop_like {
        "Desktop".into()
    } else {
        name
    }
}

// ---------------------------------------------------------------- process metrics

#[derive(Clone, Copy, Debug, Default)]
pub struct Metrics {
    /// Total CPU of Starry + its ffmpeg child as a percentage of all logical CPUs.
    pub cpu_pct: f32,
    pub own_ram_mb: f32,
    pub ffmpeg_ram_mb: f32,
}

impl Metrics {
    pub fn total_ram_mb(&self) -> f32 {
        self.own_ram_mb + self.ffmpeg_ram_mb
    }
}

fn clock_ticks() -> f64 {
    static HZ: OnceLock<f64> = OnceLock::new();
    *HZ.get_or_init(|| {
        let v = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if v > 0 {
            v as f64
        } else {
            100.0
        }
    })
}

fn page_bytes() -> f64 {
    static PS: OnceLock<f64> = OnceLock::new();
    *PS.get_or_init(|| {
        let v = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if v > 0 {
            v as f64
        } else {
            4096.0
        }
    })
}

/// User + system CPU seconds from `/proc/<pid>/stat` (fields 14 + 15).
fn proc_cpu_seconds(pid: u32) -> Option<f64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The comm field can contain spaces and parentheses; everything after the
    // last ')' starts at field 3 (state), so utime/stime are indexes 11 and 12.
    let rest = text.rsplit_once(')')?.1;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some((utime + stime) as f64 / clock_ticks())
}

/// Resident set size in MB from `/proc/<pid>/statm` (second field, in pages).
fn proc_rss_mb(pid: u32) -> f32 {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/statm")) else {
        return 0.0;
    };
    let pages: u64 = text
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    (pages as f64 * page_bytes() / (1024.0 * 1024.0)) as f32
}

pub struct ResourceSampler {
    cpus: f64,
    last_at: Option<Instant>,
    last_own_cpu: f64,
    last_ff_cpu: f64,
}

impl ResourceSampler {
    pub fn new() -> Self {
        Self {
            cpus: thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1) as f64,
            last_at: None,
            last_own_cpu: 0.0,
            last_ff_cpu: 0.0,
        }
    }

    pub fn sample(&mut self, ffmpeg_pid: Option<u32>) -> Metrics {
        let now = Instant::now();
        let own_pid = std::process::id();
        let own_cpu = proc_cpu_seconds(own_pid).unwrap_or(0.0);
        let own_ram = proc_rss_mb(own_pid);
        let ff_cpu = ffmpeg_pid.and_then(proc_cpu_seconds).unwrap_or(0.0);
        let ff_ram = ffmpeg_pid.map(proc_rss_mb).unwrap_or(0.0);

        let mut cpu_pct = 0.0f32;
        if let Some(t0) = self.last_at {
            let dt = now.duration_since(t0).as_secs_f64();
            if dt > 0.05 {
                let d_own = (own_cpu - self.last_own_cpu).max(0.0);
                let d_ff = (ff_cpu - self.last_ff_cpu).max(0.0);
                cpu_pct = ((d_own + d_ff) / dt / self.cpus * 100.0) as f32;
                self.last_at = Some(now);
                self.last_own_cpu = own_cpu;
                self.last_ff_cpu = ff_cpu;
            }
        } else {
            self.last_at = Some(now);
            self.last_own_cpu = own_cpu;
            self.last_ff_cpu = ff_cpu;
        }
        let _ = ffmpeg_pid;
        Metrics {
            cpu_pct,
            own_ram_mb: own_ram,
            ffmpeg_ram_mb: ff_ram,
        }
    }
}

// ---------------------------------------------------------------- shell helpers

fn launch_detached(program: &str, arg: &std::ffi::OsStr) {
    let _ = Command::new(program)
        .arg(arg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

pub fn open_url(url: &str) {
    launch_detached("xdg-open", std::ffi::OsStr::new(url));
}

/// No portable "select this file" on Linux; open the containing folder.
pub fn show_in_folder(path: &Path) {
    if let Some(parent) = path.parent() {
        open_folder(parent);
    }
}

pub fn open_folder(path: &Path) {
    launch_detached("xdg-open", path.as_os_str());
}

// ---------------------------------------------------------------- ffmpeg discovery

pub fn find_ffmpeg(configured: Option<&str>) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = configured {
        if !p.trim().is_empty() {
            candidates.push(PathBuf::from(p));
        }
    }
    if let Some(p) = std::env::var_os("STARRY_FFMPEG") {
        candidates.push(PathBuf::from(p));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(FFMPEG_EXE));
            candidates.push(dir.join("tools").join(FFMPEG_EXE));
            candidates.push(dir.join("ffmpeg").join("bin").join(FFMPEG_EXE));
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        candidates.push(home.join(".local").join("bin").join(FFMPEG_EXE));
        candidates.push(home.join(".nix-profile").join("bin").join(FFMPEG_EXE));
    }
    for dir in ["/usr/bin", "/usr/local/bin", "/snap/bin", "/bin"] {
        candidates.push(Path::new(dir).join(FFMPEG_EXE));
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            candidates.push(dir.join(FFMPEG_EXE));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

// ---------------------------------------------------------------- capture input

/// FFmpeg arguments for capturing one X11 / XWayland monitor with x11grab,
/// letterboxed to 1920×1080 nv12. `monitor` indexes the cached `xrandr
/// --listmonitors` layout; out-of-range values clamp to the first monitor and
/// a missing xrandr falls back to the whole root window.
pub fn capture_input_args(monitor: u32, _encoder: &str) -> Vec<String> {
    let display = std::env::var("DISPLAY")
        .ok()
        .filter(|d| !d.trim().is_empty())
        .unwrap_or_else(|| ":0".into());
    let list = monitors();
    let m = list.get(monitor as usize).or_else(|| list.first());
    // No input-side -thread_queue_size: FFmpeg 9 made it a muxer-only option
    // and rejects it before -i ("cannot be applied to input url"). Older
    // FFmpeg versions accepted it, so leaving it out is the portable choice.
    let mut args: Vec<String> = vec![
        "-f".into(),
        "x11grab".into(),
        "-framerate".into(),
        "60".into(),
        "-draw_mouse".into(),
        "1".into(),
    ];
    let mut input = format!("{display}+0,0");
    if let Some(m) = m {
        if m.width > 0 && m.height > 0 {
            args.push("-video_size".into());
            args.push(format!("{}x{}", m.width, m.height));
            input = format!("{display}+{},{}", m.x, m.y);
        }
    }
    args.push("-i".into());
    args.push(input);
    args.push("-vf".into());
    args.push(
        "scale=1920:1080:flags=fast_bilinear:force_original_aspect_ratio=decrease,\
pad=1920:1080:(ow-iw)/2:(oh-ih)/2:color=black,format=nv12"
            .into(),
    );
    args
}

/// Capture input for the current session: a portal ScreenCast + PipeWire
/// feeder on Wayland, x11grab arguments on X11 / XWayland.
pub fn capture_input(monitor: u32, encoder: &str) -> Result<CaptureInput, String> {
    if linux_wayland::wayland_session() {
        return linux_wayland::portal_capture_input(monitor, encoder);
    }
    Ok(CaptureInput {
        args: capture_input_args(monitor, encoder),
        feeder: None,
    })
}

/// Wizard capture test: same as `capture_input`, but a portal capture keeps
/// its ScreenCast session cached briefly after the test ends so the real
/// capture can reuse it without showing the screen-share picker again.
pub fn capture_input_test(monitor: u32, encoder: &str) -> Result<CaptureInput, String> {
    if linux_wayland::wayland_session() {
        return linux_wayland::portal_capture_input_test(monitor, encoder);
    }
    capture_input(monitor, encoder)
}

// ---------------------------------------------------------------- autostart (XDG)

fn autostart_path() -> PathBuf {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => PathBuf::from(
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(".")),
        )
        .join(".config"),
    };
    base.join("autostart").join("starry.desktop")
}

/// Desktop Entry `Exec` quoting: wrap in double quotes and escape the four
/// characters the spec reserves inside quoted arguments.
fn desktop_exec_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' | '`' | '$' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// True when the XDG autostart entry exists.
pub fn autostart_enabled() -> bool {
    autostart_path().is_file()
}

/// Write or remove `~/.config/autostart/starry.desktop`.
pub fn set_autostart(enabled: bool) -> Result<(), String> {
    let path = autostart_path();
    if enabled {
        let exe = std::env::current_exe().map_err(|e| format!("locate Starry: {e}"))?;
        let content = format!(
            "[Desktop Entry]\nType=Application\nName=Starry\nComment=1080p60 instant replay clipper\nExec={}\nTerminal=false\nCategories=Utility;AudioVideo;\nX-GNOME-Autostart-enabled=true\n",
            desktop_exec_quote(&exe.to_string_lossy())
        );
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create autostart folder: {e}"))?;
        }
        std::fs::write(&path, content).map_err(|e| format!("write {}: {e}", path.display()))
    } else {
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("remove {}: {e}", path.display())),
        }
    }
}

// ---------------------------------------------------------------- fonts

pub struct SystemFonts {
    pub sans: Option<Vec<u8>>,
    pub semibold: Option<Vec<u8>>,
    pub mono: Option<Vec<u8>>,
}

/// Find the first readable font file matching `basenames`: common distro
/// directories first, then a bounded walk of the system font roots.
fn find_font(basenames: &[&str]) -> Option<Vec<u8>> {
    let dirs = [
        "/usr/share/fonts/truetype/dejavu",
        "/usr/share/fonts/TTF",
        "/usr/share/fonts/dejavu",
        "/usr/share/fonts/dejavu-sans",
        "/usr/share/fonts/truetype/liberation",
        "/usr/share/fonts/liberation-sans",
        "/usr/share/fonts/liberation",
        "/usr/share/fonts/truetype/noto",
        "/usr/share/fonts/noto",
        "/usr/share/fonts/truetype/ubuntu",
        "/usr/share/fonts/ubuntu",
        "/usr/local/share/fonts",
    ];
    for dir in dirs {
        for name in basenames {
            let p = Path::new(dir).join(name);
            if p.is_file() {
                if let Ok(bytes) = std::fs::read(&p) {
                    return Some(bytes);
                }
            }
        }
    }
    let roots = ["/usr/share/fonts", "/usr/local/share/fonts", "/run/host/fonts"];
    let mut stack: Vec<(PathBuf, u32)> = roots
        .iter()
        .map(|r| (PathBuf::from(r), 0))
        .filter(|(p, _)| p.is_dir())
        .collect();
    let mut budget = 6000u32;
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            if budget == 0 {
                return None;
            }
            budget -= 1;
            let p = ent.path();
            if p.is_dir() {
                if depth < 5 {
                    stack.push((p, depth + 1));
                }
            } else if let Some(fname) = p.file_name().and_then(|f| f.to_str()) {
                if basenames.iter().any(|b| b.eq_ignore_ascii_case(fname)) {
                    if let Ok(bytes) = std::fs::read(&p) {
                        return Some(bytes);
                    }
                }
            }
        }
    }
    None
}

/// DejaVu / Liberation / Noto sans + bold + mono if installed. Missing files
/// leave egui's bundled fonts in place.
pub fn system_fonts() -> SystemFonts {
    SystemFonts {
        sans: find_font(&[
            "DejaVuSans.ttf",
            "LiberationSans-Regular.ttf",
            "NotoSans-Regular.ttf",
            "Ubuntu-R.ttf",
        ]),
        semibold: find_font(&[
            "DejaVuSans-Bold.ttf",
            "LiberationSans-Bold.ttf",
            "NotoSans-SemiBold.ttf",
            "NotoSans-Bold.ttf",
            "Ubuntu-B.ttf",
        ]),
        mono: find_font(&[
            "DejaVuSansMono.ttf",
            "LiberationMono-Regular.ttf",
            "NotoSansMono-Regular.ttf",
            "UbuntuMono-R.ttf",
        ]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_primary_monitor_row() {
        let line = " 0: +*DP-1 2560/597x1440/336+0+0  DP-1";
        let (idx, m) = parse_monitor_line(line).expect("row should parse");
        assert_eq!(idx, 0);
        assert_eq!(m.name, "DP-1");
        assert_eq!((m.width, m.height), (2560, 1440));
        assert_eq!((m.x, m.y), (0, 0));
    }

    #[test]
    fn parses_secondary_monitor_with_negative_offset() {
        let line = " 1: +HDMI-1 1920/527x1080/296+-1920+0  HDMI-1";
        let (idx, m) = parse_monitor_line(line).expect("negative origin should parse");
        assert_eq!(idx, 1);
        assert_eq!(m.name, "HDMI-1");
        assert_eq!((m.width, m.height), (1920, 1080));
        assert_eq!((m.x, m.y), (-1920, 0));
    }

    #[test]
    fn rejects_header_and_malformed_rows() {
        assert!(parse_monitor_line("Monitors: 1").is_none());
        assert!(parse_monitor_line(" 0: +*DP-1 unknown").is_none());
        assert!(parse_monitor_line(" 0: +*DP-1 0/0x1440/336+0+0 DP-1").is_none());
    }

    #[test]
    fn capture_args_keep_input_options_before_input() {
        let args = capture_input_args(0, "libx264");
        let i = args.iter().position(|a| a == "-i").expect("-i present");
        // The token right after -i is the input URL (":0", ":0+0,0", ...).
        assert!(args[i + 1].starts_with(':'), "input URL follows -i: {:?}", args[i + 1]);
        assert!(args[..i].windows(2).any(|w| w[0] == "-f" && w[1] == "x11grab"));
        assert!(
            !args.iter().any(|a| a == "-thread_queue_size"),
            "FFmpeg 9 treats thread_queue_size as muxer-only and rejects it before -i"
        );
    }
}
