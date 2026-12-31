use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, LPARAM, WPARAM};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, GetProcessTimes, OpenProcess,
    QueryFullProcessImageNameW, SetProcessWorkingSetSize, PROCESS_NAME_WIN32,
    PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MOD_WIN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindowThreadProcessId, MSG, PM_NOREMOVE,
    PeekMessageW, PostThreadMessageW, SM_CMONITORS, SM_CXSCREEN, SM_CYSCREEN, WM_APP, WM_HOTKEY,
};

pub const NO_WINDOW: u32 = 0x0800_0000;

pub fn qpc_now() -> i64 {
    unsafe {
        let mut v = 0i64;
        let _ = QueryPerformanceCounter(&mut v);
        v
    }
}

pub fn qpc_freq() -> i64 {
    unsafe {
        let mut v = 0i64;
        let _ = QueryPerformanceFrequency(&mut v);
        v.max(1)
    }
}

/// Ask Windows to page out the cold part of a working set. Pages that stay
/// hot (capture buffers, the audio ring) fault straight back in; one-time
/// init pages in the GPU driver and encoder are not touched again, which is
/// most of what a long-running ffmpeg session carries around. `None` trims
/// this process, `Some(pid)` trims that child. Failure is harmless.
pub fn trim_working_set(pid: Option<u32>) {
    unsafe {
        let (handle, owned) = match pid {
            Some(pid) => match OpenProcess(
                PROCESS_SET_QUOTA | PROCESS_QUERY_INFORMATION,
                false,
                pid,
            ) {
                Ok(h) => (h, true),
                Err(_) => return,
            },
            None => (GetCurrentProcess(), false),
        };
        let _ = SetProcessWorkingSetSize(handle, usize::MAX, usize::MAX);
        if owned {
            let _ = CloseHandle(handle);
        }
    }
}

// ---------------------------------------------------------------- chords

/// Virtual-key codes for the named keys a chord may end with. Letters use
/// their ASCII uppercase code and digits their ASCII code; both equal the VK.
const KEY_TABLE: &[(&str, u32)] = &[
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
    pub fn modifier_bits(&self) -> u32 {
        let mut m = 0u32;
        if self.ctrl {
            m |= MOD_CONTROL.0;
        }
        if self.alt {
            m |= MOD_ALT.0;
        }
        if self.shift {
            m |= MOD_SHIFT.0;
        }
        if self.win {
            m |= MOD_WIN.0;
        }
        m
    }

    pub fn has_modifier(&self) -> bool {
        self.ctrl || self.alt || self.shift || self.win
    }

    pub fn is_function_key(&self) -> bool {
        (0x70..=0x87).contains(&self.vk)
    }
}

fn vk_from_name(name: &str) -> Option<u32> {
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
        .map(|(_, vk)| *vk)
}

fn key_name_from_vk(vk: u32) -> String {
    if (0x70..=0x87).contains(&vk) {
        return format!("F{}", vk - 0x70 + 1);
    }
    if (b'A' as u32..=b'Z' as u32).contains(&vk) {
        return ((vk as u8) as char).to_string();
    }
    if (b'0' as u32..=b'9' as u32).contains(&vk) {
        return ((vk as u8) as char).to_string();
    }
    for (name, code) in KEY_TABLE {
        if *code == vk {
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
    format!("VK{vk:02X}")
}

/// Parse `[Ctrl+][Alt+][Shift+][Win+]KEY`. Modifiers may come in any order;
/// the key must be the last token. A chord without any modifier is accepted
/// only for F1–F24 so ordinary typing never gets swallowed system-wide.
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
    let vk = vk_from_name(key_part).ok_or_else(|| format!("Unknown key \"{key_part}\""))?;
    chord.vk = vk;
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
        out.push_str("Win+");
    }
    out.push_str(&key_name_from_vk(c.vk));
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
pub fn chord_from_parts(ctrl: bool, alt: bool, shift: bool, win: bool, key: &str) -> Result<String, String> {
    let vk = vk_from_name(key).ok_or_else(|| "Unsupported key".to_string())?;
    let chord = Chord {
        ctrl,
        alt,
        shift,
        win,
        vk,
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

    pub fn id(self) -> i32 {
        self.index() as i32 + 1
    }

    pub fn index(self) -> usize {
        match self {
            Hotkey::Clip(i) => i.min(2),
            Hotkey::ToggleLong => 3,
        }
    }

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
    /// One state per `Hotkey::ALL` entry.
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

const WM_APP_HOTKEY_CMD: u32 = WM_APP + 1;

pub struct HotkeyHandle {
    tx: Sender<HotkeyCmd>,
    thread_id: u32,
    join: Option<thread::JoinHandle<()>>,
}

impl HotkeyHandle {
    pub fn send(&self, cmd: HotkeyCmd) {
        if self.tx.send(cmd).is_err() {
            return;
        }
        // The queue exists before thread_id was published; a failure here means the
        // listener thread already exited, so there is nobody left to wake.
        for _ in 0..3 {
            let posted = unsafe {
                PostThreadMessageW(self.thread_id, WM_APP_HOTKEY_CMD, WPARAM(0), LPARAM(0))
            };
            if posted.is_ok() {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Drop for HotkeyHandle {
    fn drop(&mut self) {
        self.send(HotkeyCmd::Shutdown);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// Apply `bindings` to the thread's message queue. Any previously registered
/// ids must already be unregistered by the caller. Returns the ids that are
/// now registered (empty while suspended).
fn apply_bindings(
    bindings: &[(Hotkey, String)],
    suspended: bool,
    st: &Arc<Mutex<HotkeyStatus>>,
) -> Vec<i32> {
    let mut registered = Vec::new();
    let mut states = [HotkeyState::Failed; Hotkey::COUNT];
    if suspended {
        states = [HotkeyState::Paused; Hotkey::COUNT];
    } else {
        for (hk, chord_text) in bindings {
            let idx = hk.index();
            if chord_text.trim().is_empty() {
                states[idx] = HotkeyState::Pending;
                continue;
            }
            match parse_chord(chord_text) {
                Ok(chord) => {
                    let mods = HOT_KEY_MODIFIERS(chord.modifier_bits() | MOD_NOREPEAT.0);
                    match unsafe { RegisterHotKey(None, hk.id(), mods, chord.vk) } {
                        Ok(()) => {
                            states[idx] = HotkeyState::Active;
                            registered.push(hk.id());
                        }
                        Err(_) => states[idx] = HotkeyState::Failed,
                    }
                }
                Err(_) => states[idx] = HotkeyState::Failed,
            }
        }
    }
    let mut guard = st.lock().unwrap();
    guard.state = states;
    guard.ready = true;
    guard.suspended = suspended;
    registered
}

fn unregister_all(registered: &mut Vec<i32>) {
    for id in registered.drain(..) {
        let _ = unsafe { UnregisterHotKey(None, id) };
    }
}

/// Registers global hotkeys on a dedicated message-loop thread. The returned
/// handle rebinds, suspends and shuts the thread down; the status is shared
/// with the UI for per-action registration results.
pub fn spawn_hotkey_thread(
    tx: Sender<Hotkey>,
    initial: Vec<(Hotkey, String)>,
    status: Arc<Mutex<HotkeyStatus>>,
) -> HotkeyHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel::<HotkeyCmd>();
    let (id_tx, id_rx) = mpsc::channel::<u32>();
    let st = status;
    let join = thread::spawn(move || {
        let mut msg = MSG::default();
        // Create the message queue before publishing the thread id so
        // PostThreadMessageW from the UI thread always has a queue to land in.
        unsafe {
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        }
        let thread_id = unsafe { GetCurrentThreadId() };
        if id_tx.send(thread_id).is_err() {
            return;
        }

        let mut bindings = initial;
        let mut registered = apply_bindings(&bindings, false, &st);
        let mut suspended = false;
        let mut running = true;

        while running {
            let got = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if !got.as_bool() {
                break;
            }
            if msg.message == WM_HOTKEY {
                let id = msg.wParam.0 as i32;
                if !suspended {
                    if let Some(hk) = Hotkey::from_id(id) {
                        let _ = tx.send(hk);
                    }
                }
            } else if msg.message == WM_APP_HOTKEY_CMD {
                while let Ok(cmd) = cmd_rx.try_recv() {
                    match cmd {
                        HotkeyCmd::Bind(new_bindings) => {
                            unregister_all(&mut registered);
                            bindings = new_bindings;
                            registered = apply_bindings(&bindings, suspended, &st);
                        }
                        HotkeyCmd::Suspend => {
                            if !suspended {
                                suspended = true;
                                unregister_all(&mut registered);
                                let mut guard = st.lock().unwrap();
                                guard.suspended = true;
                                for s in guard.state.iter_mut() {
                                    if *s == HotkeyState::Active {
                                        *s = HotkeyState::Paused;
                                    }
                                }
                            }
                        }
                        HotkeyCmd::Resume => {
                            if suspended {
                                suspended = false;
                                registered = apply_bindings(&bindings, suspended, &st);
                            }
                        }
                        HotkeyCmd::Shutdown => {
                            running = false;
                        }
                    }
                }
            }
        }
        unregister_all(&mut registered);
    });

    // The queue exists within a few milliseconds of spawn; wait for the id.
    let thread_id = id_rx.recv_timeout(Duration::from_secs(2)).unwrap_or(0);
    if thread_id == 0 {
        // Thread never came up; commands become no-ops and Drop still joins.
    }
    HotkeyHandle {
        tx: cmd_tx,
        thread_id,
        join: Some(join),
    }
}

// ---------------------------------------------------------------- display

pub fn monitor_count() -> u32 {
    unsafe { GetSystemMetrics(SM_CMONITORS).max(1) as u32 }
}

#[allow(dead_code)]
pub fn primary_resolution() -> (i32, i32) {
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

/// File stem of the foreground process, used to label clips. Starry, Explorer
/// and empty names fall back to "Desktop".
pub fn foreground_game_label() -> String {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return "Desktop".into();
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return "Desktop".into();
        }
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return "Desktop".into();
        };
        let mut buf = [0u16; 600];
        let mut len = buf.len() as u32;
        let name = if QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok()
        {
            let full = String::from_utf16_lossy(&buf[..len as usize]);
            Path::new(&full)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let _ = CloseHandle(handle);
        let lower = name.to_ascii_lowercase();
        if lower.is_empty() || lower == "starry" || lower == "explorer" {
            "Desktop".into()
        } else {
            name
        }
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

fn filetime_secs(ft: FILETIME) -> f64 {
    (((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64) as f64 * 1e-7
}

fn cpu_seconds(handle: HANDLE) -> Option<f64> {
    unsafe {
        let (mut c, mut e, mut k, mut u) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        GetProcessTimes(handle, &mut c, &mut e, &mut k, &mut u).ok()?;
        Some(filetime_secs(k) + filetime_secs(u))
    }
}

fn working_set_mb(handle: HANDLE) -> f32 {
    unsafe {
        let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if GetProcessMemoryInfo(handle, &mut pmc, pmc.cb).is_ok() {
            pmc.WorkingSetSize as f32 / (1024.0 * 1024.0)
        } else {
            0.0
        }
    }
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
            cpus: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1) as f64,
            last_at: None,
            last_own_cpu: 0.0,
            last_ff_cpu: 0.0,
        }
    }

    pub fn sample(&mut self, ffmpeg_pid: Option<u32>) -> Metrics {
        let now = Instant::now();
        let own_h = unsafe { GetCurrentProcess() };
        let own_cpu = cpu_seconds(own_h).unwrap_or(0.0);
        let own_ram = working_set_mb(own_h);

        let ff_h = ffmpeg_pid.and_then(|pid| unsafe {
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()
        });
        let ff_cpu = ff_h.and_then(cpu_seconds).unwrap_or(0.0);
        let ff_ram = ff_h.map(working_set_mb).unwrap_or(0.0);
        if let Some(h) = ff_h {
            unsafe {
                let _ = CloseHandle(h);
            }
        }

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

pub fn open_with_default(path: &Path) {
    let _ = Command::new("cmd")
        .args(["/C", "start", ""])
        .arg(path)
        .spawn();
}

pub fn show_in_folder(path: &Path) {
    let arg = format!("/select,\"{}\"", path.display());
    let _ = Command::new("explorer").arg(arg).spawn();
}

pub fn open_folder(path: &Path) {
    let _ = Command::new("explorer").arg(path).spawn();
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
            candidates.push(dir.join("ffmpeg.exe"));
            candidates.push(dir.join("tools").join("ffmpeg.exe"));
            candidates.push(dir.join("ffmpeg").join("bin").join("ffmpeg.exe"));
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            candidates.push(dir.join("ffmpeg.exe"));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}
