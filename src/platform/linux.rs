//! Linux backend: X11 / XWayland global hotkeys via XGrabKey, /proc process
//! metrics, xprop game labels, xdg-open shell helpers, XDG autostart and
//! system font discovery. Capture uses FFmpeg's x11grab and audio comes from
//! the PulseAudio/PipeWire monitor (see `audio.rs`).

use std::ffi::{c_void, CString};
use std::os::raw::{c_int, c_uint};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use x11_dl::xlib::{self, Xlib};

use super::{
    parse_chord, Chord, Hotkey, HotkeyCmd, HotkeyState, HotkeyStatus, TrayEvent, TrayHandle,
    TrayInfo,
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

/// X11 keysym name for an abstract key id (see `platform::KEY_TABLE`).
fn keysym_name(id: u32) -> Option<String> {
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
    tx: Sender<HotkeyCmd>,
    join: Option<JoinHandle<()>>,
}

impl HotkeyHandle {
    pub fn send(&self, cmd: HotkeyCmd) {
        let _ = self.tx.send(cmd);
    }
}

impl Drop for HotkeyHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(HotkeyCmd::Shutdown);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// Registers global hotkeys on a dedicated X11 thread. The handle rebinds,
/// suspends and shuts the thread down; per-action results land in `status`.
pub fn spawn_hotkey_thread(
    tx: Sender<Hotkey>,
    initial: Vec<(Hotkey, String)>,
    status: Arc<Mutex<HotkeyStatus>>,
) -> HotkeyHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel::<HotkeyCmd>();
    let st = status;
    let join = thread::spawn(move || {
        let xlib = match Xlib::open() {
            Ok(l) => l,
            Err(_) => {
                let mut guard = st.lock().unwrap();
                guard.state = [HotkeyState::Failed; Hotkey::COUNT];
                guard.ready = true;
                return;
            }
        };
        let dpy = unsafe { (xlib.XOpenDisplay)(std::ptr::null()) };
        if dpy.is_null() {
            let mut guard = st.lock().unwrap();
            guard.state = [HotkeyState::Failed; Hotkey::COUNT];
            guard.ready = true;
            return;
        }
        unsafe {
            let prev = (xlib.XSetErrorHandler)(Some(on_x_error));
            PREV_X_ERROR.store(
                prev.map(|f| f as *const () as *mut c_void)
                    .unwrap_or(std::ptr::null_mut()),
                Ordering::SeqCst,
            );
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
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => {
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
                    if ev.type_ == xlib::KeyPress {
                        let key = &ev.key;
                        let state = (key.state & !lock_mask) as c_uint;
                        let code = key.keycode as u8;
                        if let Some(reg) = g
                            .grabs
                            .iter()
                            .find(|r| r.keycode == code && r.mods == state)
                        {
                            if !suspended {
                                let _ = tx.send(reg.hk);
                            }
                        }
                    }
                }
                thread::sleep(Duration::from_millis(8));
            }
            g.ungrab_all();
            let _ = (xlib.XCloseDisplay)(dpy);
        }
    });
    HotkeyHandle {
        tx: cmd_tx,
        join: Some(join),
    }
}

// ---------------------------------------------------------------- tray

/// Linux has no tray icon in this build; the app hides tray-only settings
/// when `TRAY_SUPPORTED` is false.
pub fn spawn_tray(_initial: TrayInfo) -> Option<(TrayHandle, Receiver<TrayEvent>)> {
    None
}

// ---------------------------------------------------------------- display / foreground app

/// x11grab captures the whole X screen, so there is one logical display.
pub fn monitor_count() -> u32 {
    1
}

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

fn process_comm(pid: u32) -> Option<String> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let name = text.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// Executable name of the focused window, used to label clips. Desktop shells,
/// file managers and Starry itself fall back to "Desktop".
pub fn foreground_game_label() -> String {
    let Some(root_props) = run_quiet("xprop", &["-root", "_NET_ACTIVE_WINDOW"]) else {
        return "Desktop".into();
    };
    let Some(win) = root_props
        .split_once("window id #")
        .map(|(_, rest)| rest.trim().trim_end_matches(',').trim())
    else {
        return "Desktop".into();
    };
    if win.is_empty() || win == "0x0" {
        return "Desktop".into();
    }
    let Some(props) = run_quiet("xprop", &["-id", win, "_NET_WM_PID", "WM_CLASS"]) else {
        return "Desktop".into();
    };
    let mut name = String::new();
    if let Some(line) = props.lines().find(|l| l.starts_with("_NET_WM_PID")) {
        if let Some(pid) = line
            .split_once('=')
            .and_then(|(_, v)| v.trim().parse::<u32>().ok())
        {
            if let Some(comm) = process_comm(pid) {
                name = comm;
            }
        }
    }
    if name.is_empty() {
        if let Some(line) = props.lines().find(|l| l.starts_with("WM_CLASS")) {
            if let Some((_, vals)) = line.split_once('=') {
                let parts: Vec<&str> = vals
                    .split(',')
                    .map(|s| s.trim().trim_matches('"'))
                    .filter(|s| !s.is_empty())
                    .collect();
                if let Some(last) = parts.last() {
                    name = (*last).to_string();
                }
            }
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

pub fn open_with_default(path: &Path) {
    launch_detached("xdg-open", path.as_os_str());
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

/// FFmpeg arguments for capturing the X11 / XWayland screen with x11grab,
/// letterboxed to 1920×1080 nv12. `monitor` is unused: x11grab captures the
/// whole X screen (which on XWayland is the combined desktop).
pub fn capture_input_args(_monitor: u32, _encoder: &str) -> Vec<String> {
    let display = std::env::var("DISPLAY")
        .ok()
        .filter(|d| !d.trim().is_empty())
        .unwrap_or_else(|| ":0".into());
    vec![
        "-f".into(),
        "x11grab".into(),
        "-framerate".into(),
        "60".into(),
        "-i".into(),
        format!("{display}+0,0"),
        "-vf".into(),
        "scale=1920:1080:flags=fast_bilinear:force_original_aspect_ratio=decrease,\
pad=1920:1080:(ow-iw)/2:(oh-ih)/2:color=black,format=nv12"
            .into(),
    ]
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
