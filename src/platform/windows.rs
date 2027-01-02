// Windows backend: RegisterHotKey, Shell_NotifyIcon tray, QPC clock, Win32
// process metrics, Windows shell helpers and FFmpeg discovery.

use std::ffi::c_void;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use std::os::windows::process::CommandExt;

use windows::core::{GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, FILETIME, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, EnumDisplayDevicesW, EnumDisplaySettingsW, GetDC,
    ReleaseDC, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DEVMODEW, DIB_RGB_COLORS, DISPLAY_DEVICEW,
    DISPLAY_DEVICE_ACTIVE, ENUM_CURRENT_SETTINGS, HBITMAP, HDC, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW,
    SetProcessWorkingSetSize, CREATE_NO_WINDOW, PROCESS_NAME_WIN32, PROCESS_QUERY_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MOD_WIN,
};
use windows::Win32::UI::Shell::{
    ITaskbarList, Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD,
    NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, GetCursorPos, GetForegroundWindow, GetMessageW,
    GetSystemMetrics, GetWindowThreadProcessId, LoadIconW, PeekMessageW, PostMessageW,
    PostQuitMessage, PostThreadMessageW, RegisterClassExW, SetForegroundWindow, ShowWindow,
    TrackPopupMenu, UnregisterClassW, HICON, ICONINFO, MF_SEPARATOR, MF_STRING, MSG, PM_NOREMOVE,
    SM_CMONITORS, SM_CXSCREEN, SM_CYSCREEN, SW_RESTORE, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP,
    WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL,
    WM_RBUTTONUP, WNDCLASSEXW, WS_OVERLAPPED, IDI_APPLICATION,
};

use super::{
    parse_chord, CaptureInput, Chord, Hotkey, HotkeyCmd, HotkeyState, HotkeyStatus, TrayCmd,
    TrayEvent, TrayHandle, TrayInfo, WakeFn,
};

pub const FFMPEG_EXE: &str = "ffmpeg.exe";
pub const FFPROBE_EXE: &str = "ffprobe.exe";
pub const FFPLAY_EXE: &str = "ffplay.exe";
pub const ENCODER_CANDIDATES: &[&str] = &["h264_amf", "h264_nvenc", "h264_qsv", "libx264"];
pub const TRAY_SUPPORTED: bool = true;
pub const PLATFORM_NAME: &str = "Windows";

pub fn hide_console(cmd: &mut Command) {
    cmd.creation_flags(CREATE_NO_WINDOW.0);
}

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

// ---------------------------------------------------------------- chords (native bits)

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
}

// ---------------------------------------------------------------- hotkeys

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
    wake: WakeFn,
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
                        if tx.send(hk).is_ok() {
                            wake();
                        }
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
    HotkeyHandle {
        tx: cmd_tx,
        thread_id,
        join: Some(join),
    }
}

// ---------------------------------------------------------------- tray

const TRAY_WINDOW_CLASS: &str = "StarryTrayWindow";
const WM_TRAY_CALLBACK: u32 = WM_APP + 100;
const WM_TRAY_WAKE: u32 = WM_APP + 101;
const TRAY_ICON_ID: u32 = 1;

const CMD_OPEN: i32 = 1;
const CMD_CLIP_BASE: i32 = 10;
const CMD_RECORD: i32 = 20;
const CMD_QUIT: i32 = 30;

static TRAY_INFO_CELL: OnceLock<Mutex<TrayInfo>> = OnceLock::new();
static TRAY_TX_CELL: OnceLock<Mutex<Option<Sender<TrayEvent>>>> = OnceLock::new();
static TRAY_WAKE_CELL: OnceLock<Mutex<Option<WakeFn>>> = OnceLock::new();

fn tray_info_cell() -> &'static Mutex<TrayInfo> {
    TRAY_INFO_CELL.get_or_init(|| Mutex::new(TrayInfo::default()))
}

fn tray_tx_cell() -> &'static Mutex<Option<Sender<TrayEvent>>> {
    TRAY_TX_CELL.get_or_init(|| Mutex::new(None))
}

/// Forward a tray click to the app's event loop right away.
fn wake_from_tray() {
    let cb = TRAY_WAKE_CELL
        .get()
        .and_then(|m| m.lock().ok())
        .and_then(|g| g.clone());
    if let Some(cb) = cb {
        cb();
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn copy_wide<const N: usize>(dst: &mut [u16; N], text: &str) {
    for slot in dst.iter_mut() {
        *slot = 0;
    }
    for (slot, unit) in dst.iter_mut().zip(text.encode_utf16()) {
        *slot = unit;
    }
    if let Some(last) = dst.last_mut() {
        *last = 0;
    }
}

fn popup_menu(hwnd: HWND) {
    let info = tray_info_cell().lock().map(|g| g.clone()).unwrap_or_default();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let add = |id: usize, label: &str| {
            let text = wide(label);
            let _ = AppendMenuW(menu, MF_STRING, id, PWSTR(text.as_ptr() as *mut u16));
        };
        add(CMD_OPEN as usize, "Open Starry");
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PWSTR(std::ptr::null_mut()));
        for (i, label) in info.clip_labels.iter().enumerate() {
            add((CMD_CLIP_BASE as usize) + i, label);
        }
        add(CMD_RECORD as usize, &info.record_label);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PWSTR(std::ptr::null_mut()));
        add(CMD_QUIT as usize, "Quit Starry");

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // Required for the menu to close when the user clicks elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        )
        .0;
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);

        let event = match chosen {
            CMD_OPEN => Some(TrayEvent::Show),
            CMD_RECORD => Some(TrayEvent::ToggleLong),
            CMD_QUIT => Some(TrayEvent::Quit),
            c if (CMD_CLIP_BASE..CMD_CLIP_BASE + 3).contains(&c) => {
                Some(TrayEvent::SaveClip((c - CMD_CLIP_BASE) as usize))
            }
            _ => None,
        };
        if let Some(ev) = event {
            if let Some(tx) = tray_tx_cell().lock().ok().and_then(|g| g.clone()) {
                if tx.send(ev).is_ok() {
                    wake_from_tray();
                }
            }
        }
    }
}

unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAY_CALLBACK => {
            let mouse = lparam.0 as u32;
            if mouse == WM_LBUTTONUP || mouse == WM_LBUTTONDBLCLK {
                if let Some(tx) = tray_tx_cell().lock().ok().and_then(|g| g.clone()) {
                    if tx.send(TrayEvent::Show).is_ok() {
                        wake_from_tray();
                    }
                }
            } else if mouse == WM_RBUTTONUP || mouse == WM_CONTEXTMENU {
                popup_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Build the 32×32 tray icon (BGRA, straight alpha) from the shared star art.
fn tray_icon_bgra() -> Vec<u8> {
    let rgba = super::star_icon_rgba(32);
    let mut out = Vec::with_capacity(rgba.len());
    for px in rgba.chunks_exact(4) {
        out.push(px[2]);
        out.push(px[1]);
        out.push(px[0]);
        out.push(px[3]);
    }
    out
}

unsafe fn create_tray_icon() -> Option<HICON> {
    let pixels = tray_icon_bgra();
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: 32,
            biHeight: -32, // top-down rows
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: Default::default(),
    };
    let hdc: HDC = GetDC(None);
    let mut bits: *mut c_void = std::ptr::null_mut();
    let color: HBITMAP =
        match CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) => b,
            Err(_) => {
                ReleaseDC(None, hdc);
                return None;
            }
        };
    ReleaseDC(None, hdc);
    if bits.is_null() {
        let _ = DeleteObject(HGDIOBJ(color.0));
        return None;
    }
    std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u8, pixels.len());
    let mask = CreateBitmap(32, 32, 1, 1, None);
    let info = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask,
        hbmColor: color,
    };
    let icon = CreateIconIndirect(&info).ok();
    let _ = DeleteObject(HGDIOBJ(mask.0));
    let _ = DeleteObject(HGDIOBJ(color.0));
    if icon.is_none() {
        // Fall back to the stock application icon so the tray entry still shows.
        let fallback = LoadIconW(None, IDI_APPLICATION).ok();
        return fallback;
    }
    icon
}

/// Spawns the notification-area icon on its own thread. Returns the handle
/// (for tooltip/menu updates and clean removal) plus the event receiver.
pub fn spawn_tray(initial: TrayInfo, wake: WakeFn) -> Option<(TrayHandle, Receiver<TrayEvent>)> {
    if let Ok(mut g) = tray_info_cell().lock() {
        *g = initial.clone();
    }
    if let Ok(mut g) = TRAY_WAKE_CELL.get_or_init(|| Mutex::new(None)).lock() {
        *g = Some(wake);
    }
    let (ev_tx, ev_rx) = mpsc::channel::<TrayEvent>();
    if let Ok(mut g) = tray_tx_cell().lock() {
        *g = Some(ev_tx);
    }
    let (cmd_tx, cmd_rx) = mpsc::channel::<TrayCmd>();
    let (hwnd_tx, hwnd_rx) = mpsc::channel::<isize>();

    let join = thread::spawn(move || unsafe {
        let hinstance: HINSTANCE = GetModuleHandleW(None).map(|m| HINSTANCE(m.0)).unwrap_or_default();
        let class_name = wide(TRAY_WINDOW_CLASS);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: Default::default(),
            lpfnWndProc: Some(tray_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: HICON::default(),
            hCursor: Default::default(),
            hbrBackground: Default::default(),
            lpszMenuName: windows::core::PCWSTR::null(),
            lpszClassName: windows::core::PCWSTR(class_name.as_ptr()),
            hIconSm: HICON::default(),
        };
        let _ = RegisterClassExW(&wc);
        let title = wide("Starry Tray");
        let hwnd = match CreateWindowExW(
            Default::default(),
            windows::core::PCWSTR(class_name.as_ptr()),
            windows::core::PCWSTR(title.as_ptr()),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        ) {
            Ok(h) => h,
            Err(_) => {
                while let Ok(cmd) = cmd_rx.recv() {
                    if matches!(cmd, TrayCmd::Shutdown) {
                        break;
                    }
                }
                return;
            }
        };
        let _ = hwnd_tx.send(hwnd.0 as isize);

        let icon = create_tray_icon().unwrap_or_default();
        let mut nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY_CALLBACK,
            hIcon: icon,
            ..Default::default()
        };
        {
            let info = tray_info_cell().lock().map(|g| g.clone()).unwrap_or_default();
            copy_wide(&mut nid.szTip, &info.tooltip);
        }
        let added = Shell_NotifyIconW(NIM_ADD, &nid).as_bool();

        let mut msg = MSG::default();
        let mut running = true;
        while running {
            let got = GetMessageW(&mut msg, None, 0, 0);
            if !got.as_bool() {
                break;
            }
            if msg.message == WM_TRAY_WAKE {
                while let Ok(cmd) = cmd_rx.try_recv() {
                    match cmd {
                        TrayCmd::Info(info) => {
                            if let Ok(mut g) = tray_info_cell().lock() {
                                *g = info.clone();
                            }
                            if added {
                                nid.uFlags = NIF_TIP;
                                copy_wide(&mut nid.szTip, &info.tooltip);
                                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
                            }
                        }
                        TrayCmd::Notify(title, text) => {
                            if added {
                                nid.uFlags = NIF_INFO;
                                copy_wide(&mut nid.szInfoTitle, &title);
                                copy_wide(&mut nid.szInfo, &text);
                                nid.dwInfoFlags = NIIF_INFO;
                                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
                                nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
                            }
                        }
                        TrayCmd::Shutdown => {
                            running = false;
                        }
                    }
                }
            }
        }

        if added {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
        let _ = DestroyWindow(hwnd);
        if !icon.is_invalid() {
            let _ = DestroyIcon(icon);
        }
        let _ = UnregisterClassW(windows::core::PCWSTR(class_name.as_ptr()), Some(hinstance));
        if let Ok(mut g) = tray_tx_cell().lock() {
            *g = None;
        }
    });

    let hwnd = hwnd_rx.recv_timeout(Duration::from_secs(2)).unwrap_or(0);
    let post_wake = move || {
        if hwnd != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut c_void)), WM_TRAY_WAKE, WPARAM(0), LPARAM(0));
            }
        }
    };
    let wake_for_quit = post_wake.clone();
    let handle = TrayHandle::new(
        cmd_tx,
        post_wake,
        move || {
            wake_for_quit();
            let _ = join.join();
        },
    );
    Some((handle, ev_rx))
}

// ---------------------------------------------------------------- tray hide/show

/// CLSID_TaskbarList — ITaskbarList lets us drop the main window from the
/// taskbar and Alt+Tab while it stays minimized (and its event loop keeps
/// ticking, so global hotkeys are drained even with the window "in the tray").
const CLSID_TASKBAR_LIST: GUID = GUID::from_u128(0x56fdf344_fd6d_11d0_958a_006097c9a090);

fn taskbar_list() -> Option<ITaskbarList> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let list: ITaskbarList =
            CoCreateInstance(&CLSID_TASKBAR_LIST, None, CLSCTX_ALL).ok()?;
        list.HrInit().ok()?;
        Some(list)
    }
}

/// Hide the main window from the taskbar / Alt+Tab. The window stays alive and
/// minimized so eframe keeps calling `update`, which drains the hotkey channel.
pub fn tray_hide_window(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    if let Some(list) = taskbar_list() {
        unsafe {
            let _ = list.DeleteTab(HWND(hwnd as *mut c_void));
        }
    }
}

/// Put the main window back on the taskbar and bring it to the foreground.
pub fn tray_show_window(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    if let Some(list) = taskbar_list() {
        unsafe {
            let _ = list.AddTab(HWND(hwnd as *mut c_void));
        }
    }
    unsafe {
        let h = HWND(hwnd as *mut c_void);
        let _ = ShowWindow(h, SW_RESTORE);
        let _ = SetForegroundWindow(h);
    }
}

// ---------------------------------------------------------------- display

pub fn monitor_count() -> u32 {
    unsafe { GetSystemMetrics(SM_CMONITORS).max(1) as u32 }
}

/// Short label for a monitor picker entry, e.g. "Display 1 · 2560×1440".
/// Falls back to "Display N" when the display cannot be queried.
///
/// EnumDisplayDevices lists every adapter slot, including disconnected ones
/// (flagged inactive), while capture indexes only attached outputs, so count
/// only active displays when matching the requested index.
pub fn monitor_label(index: u32) -> String {
    let base = format!("Display {}", index + 1);
    unsafe {
        let mut name = None;
        let mut active: u32 = 0;
        for i in 0..32u32 {
            let mut dev = DISPLAY_DEVICEW {
                cb: size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            if !EnumDisplayDevicesW(None, i, &mut dev, 0).as_bool() {
                break;
            }
            if (dev.StateFlags & DISPLAY_DEVICE_ACTIVE).0 == 0 {
                continue;
            }
            if active == index {
                name = Some(dev.DeviceName);
                break;
            }
            active += 1;
        }
        let Some(name) = name else {
            return base;
        };
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if !EnumDisplaySettingsW(PCWSTR(name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode).as_bool() {
            return base;
        }
        let (w, h) = (mode.dmPelsWidth, mode.dmPelsHeight);
        if w == 0 || h == 0 {
            return base;
        }
        format!("{base} · {w}×{h}")
    }
}

/// Windows has no session-type caveat: capture and hotkeys work on the
/// desktop as-is.
pub fn session_warning() -> Option<String> {
    None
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

pub fn open_url(url: &str) {
    let _ = Command::new("cmd").args(["/C", "start", "", url]).spawn();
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
            candidates.push(dir.join(FFMPEG_EXE));
            candidates.push(dir.join("tools").join(FFMPEG_EXE));
            candidates.push(dir.join("ffmpeg").join("bin").join(FFMPEG_EXE));
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            candidates.push(dir.join(FFMPEG_EXE));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

// ---------------------------------------------------------------- capture input

/// True when the AMF GPU scaler (`vpp_amf`) can replace the CPU swscale chain.
/// It only runs on AMD hardware encoders and it stretches rather than
/// letterboxes, so it is used only for the primary monitor when that display
/// already has the 16:9 shape of the 1920x1080 output. Anything else keeps
/// the letterboxing swscale chain. Without the explicit full→studio range and
/// bt709 profile the GPU path crushes darks and shifts colour.
pub fn gpu_scale_chain(encoder: &str, monitor: u32) -> bool {
    if encoder != "h264_amf" || monitor != 0 {
        return false;
    }
    let (w, h) = primary_resolution();
    if w <= 0 || h <= 0 {
        return false;
    }
    let src = w as f64 / h as f64;
    let dst = 1920.0 / 1080.0;
    (src - dst).abs() <= 0.01
}

/// The Windows capture filter chain. Desktop Duplication (GPU) → either the
/// AMF video processor (16:9 AMF) or system memory → 1080p60 letterboxed
/// scale → nv12.
pub fn filter_chain(monitor: u32, encoder: &str) -> String {
    if gpu_scale_chain(encoder, monitor) {
        return format!(
            "ddagrab=output_idx={monitor}:framerate=60:draw_mouse=1,\
vpp_amf=w=1920:h=1080:format=nv12:in_color_range=full:\
out_color_range=studio:color_profile=bt709,hwdownload,format=nv12"
        );
    }
    format!(
        "ddagrab=output_idx={monitor}:framerate=60:draw_mouse=1,hwdownload,format=bgra,\
scale=1920:1080:flags=fast_bilinear:force_original_aspect_ratio=decrease,\
pad=1920:1080:(ow-iw)/2:(oh-ih)/2:color=black,format=nv12"
    )
}

/// FFmpeg arguments that open the capture input (placed before `-an`).
pub fn capture_input_args(monitor: u32, encoder: &str) -> Vec<String> {
    vec![
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        filter_chain(monitor, encoder),
    ]
}

/// Windows captures through ddagrab, so FFmpeg opens the device itself and
/// there is no feeder to pump frames in. Never fails, unlike the Wayland
/// portal path; the `Result` matches the platform signature.
pub fn capture_input(monitor: u32, encoder: &str) -> Result<CaptureInput, String> {
    Ok(CaptureInput {
        args: capture_input_args(monitor, encoder),
        feeder: None,
    })
}

/// Windows has no portal session to keep alive between the wizard test and
/// the real capture; same as `capture_input`.
pub fn capture_input_test(monitor: u32, encoder: &str) -> Result<CaptureInput, String> {
    capture_input(monitor, encoder)
}

// ---------------------------------------------------------------- autostart

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "Starry";

fn hidden_command(program: &str) -> Command {
    let mut c = Command::new(program);
    c.creation_flags(CREATE_NO_WINDOW.0);
    c
}

/// True when the per-user Run entry exists.
pub fn autostart_enabled() -> bool {
    hidden_command("reg.exe")
        .args(["query", RUN_KEY, "/v", RUN_VALUE])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Add or remove the per-user Run entry that launches Starry at sign-in.
pub fn set_autostart(enabled: bool) -> Result<(), String> {
    let status = if enabled {
        let exe = std::env::current_exe().map_err(|e| format!("locate Starry.exe: {e}"))?;
        let quoted = format!("\"{}\"", exe.display());
        hidden_command("reg.exe")
            .args([
                "add",
                RUN_KEY,
                "/v",
                RUN_VALUE,
                "/t",
                "REG_SZ",
                "/d",
                &quoted,
                "/f",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
    } else {
        hidden_command("reg.exe")
            .args(["delete", RUN_KEY, "/v", RUN_VALUE, "/f"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
    };
    match status {
        Ok(s) if s.success() || (!enabled && s.code() == Some(1)) => Ok(()),
        Ok(s) => Err(format!(
            "Windows could not update the startup entry (exit {})",
            s.code().map(|c| c.to_string()).unwrap_or_else(|| "?".into())
        )),
        Err(e) => Err(format!("could not run reg.exe: {e}")),
    }
}

// ---------------------------------------------------------------- fonts

pub struct SystemFonts {
    pub sans: Option<Vec<u8>>,
    pub semibold: Option<Vec<u8>>,
    pub mono: Option<Vec<u8>>,
}

/// Segoe UI + Segoe UI Semibold + Consolas from the Windows font folder.
/// Missing files simply leave egui's bundled fonts in place.
pub fn system_fonts() -> SystemFonts {
    let font_dir = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("Fonts");
    let load = |name: &str| std::fs::read(font_dir.join(name)).ok();
    SystemFonts {
        sans: load("segoeui.ttf"),
        semibold: load("seguisb.ttf"),
        mono: load("consola.ttf"),
    }
}

