use crate::config::{APP_ID, APP_NAME};
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, GlobalFree, HANDLE, HWND, WAIT_OBJECT_0,
};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentProcessId, SetEvent, WaitForSingleObject,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, SendInput,
    VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetClassNameW, GetForegroundWindow, GetWindowLongPtrW, GetWindowThreadProcessId, IsIconic, IsWindow,
    SW_HIDE, SW_RESTORE, SW_SHOW, SetForegroundWindow, SetWindowLongPtrW, ShowWindow, ShowWindowAsync, WS_EX_APPWINDOW,
    WS_EX_TOOLWINDOW,
};

const CF_UNICODETEXT: u32 = 13;
const BATCH_CHARS: usize = 32;

pub fn set_keep_screen_on(enabled: bool) -> bool {
    let flags = if enabled {
        ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    unsafe { SetThreadExecutionState(flags) != 0 }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn activation_event() -> Vec<u16> {
    wide(&format!("Local\\{APP_ID}.activate"))
}

pub struct InstanceGuard(HANDLE, HANDLE);

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
        unsafe { CloseHandle(self.1) };
    }
}

pub fn single_instance() -> Option<InstanceGuard> {
    let event_name = activation_event();
    let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, event_name.as_ptr()) };
    let name = wide(&format!("Local\\{APP_ID}.single-instance"));
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        return Some(InstanceGuard(handle, event));
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe { SetEvent(event) };
        unsafe { CloseHandle(event) };
        unsafe { CloseHandle(handle) };
        return None;
    }
    Some(InstanceGuard(handle, event))
}

pub struct Activation {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Activation {
    pub fn new(on_open: impl Fn() + Send + 'static) -> Option<Self> {
        let name = activation_event();
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) };
        if event.is_null() {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let event_id = event as isize;
        let thread = std::thread::Builder::new()
            .name("fi-whisper-activate".into())
            .spawn(move || {
                while !stopping.load(Ordering::SeqCst) {
                    if unsafe { WaitForSingleObject(event_id as HANDLE, 100) } == WAIT_OBJECT_0
                        && !stopping.load(Ordering::SeqCst)
                    {
                        on_open();
                    }
                }
                unsafe { CloseHandle(event_id as HANDLE) };
            });
        match thread {
            Ok(thread) => Some(Self {
                stop,
                thread: Some(thread),
            }),
            Err(_) => {
                unsafe { CloseHandle(event) };
                None
            }
        }
    }
}

impl Drop for Activation {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub fn monitor_work_area(hwnd: isize) -> Option<windows_sys::Win32::Foundation::RECT> {
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    let monitor = unsafe { MonitorFromWindow(hwnd as HWND, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    (unsafe { GetMonitorInfoW(monitor, &mut info) } != 0).then_some(info.rcWork)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub hwnd: isize,
    pub pid: u32,
}

fn window_target(hwnd: HWND) -> Option<Target> {
    if hwnd.is_null() {
        return None;
    }
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    Some(Target {
        hwnd: hwnd as isize,
        pid,
    })
}

fn is_shell(hwnd: HWND) -> bool {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    let class = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
    matches!(
        class.as_str(),
        "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    )
}

pub fn foreground_target() -> Option<Target> {
    let hwnd = unsafe { GetForegroundWindow() };
    let target = window_target(hwnd)?;
    (target.pid != unsafe { GetCurrentProcessId() } && !is_shell(hwnd)).then_some(target)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blocked {
    NoTarget,
    TargetChanged,
}

pub fn may_insert(start: Option<Target>, now: Option<Target>) -> Result<Target, Blocked> {
    let start = start.ok_or(Blocked::NoTarget)?;
    if now == Some(start) {
        Ok(start)
    } else {
        Err(Blocked::TargetChanged)
    }
}

fn current_target_valid(target: Target) -> Option<Target> {
    let hwnd = target.hwnd as HWND;
    if unsafe { IsWindow(hwnd) } == 0 {
        return None;
    }
    window_target(unsafe { GetForegroundWindow() })
}

fn modifiers_down() -> bool {
    [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN]
        .iter()
        .any(|&vk| unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000 != 0)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Inserted {
    Done,
    Blocked(String),
    Partial { sent: usize, total: usize },
}

pub fn insert_text(target: Target, text: &str, cancelled: &AtomicBool) -> Inserted {
    let deadline = Instant::now() + Duration::from_millis(1500);
    while modifiers_down() {
        if cancelled.load(Ordering::SeqCst) {
            return Inserted::Blocked("Aplikasi ditutup.".into());
        }
        if Instant::now() > deadline {
            return Inserted::Blocked("Tombol modifier masih ditekan.".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    insert_batches(target, text, cancelled, current_target_valid, |inputs| unsafe {
        SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) as usize
    })
}

fn insert_batches(
    target: Target,
    text: &str,
    cancelled: &AtomicBool,
    mut foreground: impl FnMut(Target) -> Option<Target>,
    mut send: impl FnMut(&[INPUT]) -> usize,
) -> Inserted {
    let chars: Vec<char> = text
        .chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect();
    let total = chars.len();
    let mut sent = 0;
    for batch in chars.chunks(BATCH_CHARS) {
        if cancelled.load(Ordering::SeqCst) {
            return if sent == 0 {
                Inserted::Blocked("Aplikasi ditutup.".into())
            } else {
                Inserted::Partial { sent, total }
            };
        }
        if let Err(reason) = may_insert(Some(target), foreground(target)) {
            return if sent == 0 {
                Inserted::Blocked(match reason {
                    Blocked::NoTarget => "Target tidak tersedia.".into(),
                    Blocked::TargetChanged => "Jendela tujuan berubah atau tertutup.".into(),
                })
            } else {
                Inserted::Partial { sent, total }
            };
        }
        let inputs = unicode_inputs(batch);
        let accepted = send(&inputs);
        if accepted != inputs.len() {
            return if sent == 0 && accepted == 0 {
                Inserted::Blocked(
                    "Windows menolak input (mungkin aplikasi tujuan berjalan sebagai administrator).".into(),
                )
            } else {
                Inserted::Partial { sent, total }
            };
        }
        sent += batch.len();
        if sent < total {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    Inserted::Done
}

pub fn unicode_inputs(chars: &[char]) -> Vec<INPUT> {
    let mut buf = [0u16; 2];
    let mut inputs = Vec::with_capacity(chars.len() * 4);
    for c in chars {
        for &unit in c.encode_utf16(&mut buf).iter() {
            for flags in [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP] {
                inputs.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: 0,
                            wScan: unit,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
            }
        }
    }
    inputs
}

pub struct StartupWindow {
    hwnd: isize,
    frame: u64,
}

impl StartupWindow {
    pub fn new(hwnd: isize, frame: u64) -> Option<Self> {
        set_cloaked(hwnd, true).then_some(Self { hwnd, frame })
    }

    pub fn ready(&self, ctx: &eframe::egui::Context) -> bool {
        if ctx.cumulative_frame_nr() > self.frame {
            return true;
        }
        ctx.send_viewport_cmd(eframe::egui::ViewportCommand::RequestPaintWhileHidden);
        ctx.request_repaint();
        false
    }
}

impl Drop for StartupWindow {
    fn drop(&mut self) {
        set_cloaked(self.hwnd, false);
    }
}

fn set_cloaked(hwnd: isize, cloaked: bool) -> bool {
    let value = i32::from(cloaked);
    unsafe {
        DwmSetWindowAttribute(
            hwnd as HWND,
            DWMWA_CLOAK as u32,
            (&raw const value).cast(),
            size_of::<i32>() as u32,
        ) >= 0
    }
}

pub fn request_show_window(hwnd: isize) {
    set_cloaked(hwnd, true);
    let hwnd = hwnd as HWND;
    unsafe {
        ShowWindowAsync(hwnd, if IsIconic(hwnd) != 0 { SW_RESTORE } else { SW_SHOW });
    }
}

pub fn show_window(hwnd: isize) {
    let hwnd = hwnd as HWND;
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(
            hwnd,
            GWL_EXSTYLE,
            (style & !(WS_EX_TOOLWINDOW as isize)) | WS_EX_APPWINDOW as isize,
        );
        ShowWindow(hwnd, if IsIconic(hwnd) != 0 { SW_RESTORE } else { SW_SHOW });
        SetForegroundWindow(hwnd);
    }
}

pub fn hide_window(hwnd: isize) {
    unsafe {
        ShowWindow(hwnd as HWND, SW_HIDE);
    }
}

#[cfg(any(feature = "cuda", feature = "qwen-cuda"))]
fn cuda_dll(name: &'static str) -> Result<std::path::PathBuf, &'static str> {
    let exe = std::env::current_exe().map_err(|_| name)?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::iter::once(exe.with_file_name(name))
        .chain(
            std::env::split_paths(&path)
                .filter(|p| p.is_absolute())
                .map(|p| p.join(name)),
        )
        .find(|p| p.is_file())
        .ok_or(name)
}

#[cfg(any(feature = "cuda", feature = "qwen-cuda"))]
const BLAS_DLLS: [&str; 2] = ["cublasLt64_13.dll", "cublas64_13.dll"];

#[cfg(feature = "cuda")]
pub fn check_blas_files() -> Result<(), &'static str> {
    for name in BLAS_DLLS {
        cuda_dll(name)?;
    }
    Ok(())
}

#[cfg(any(feature = "cuda", feature = "qwen-cuda"))]
pub fn cuda_runtime(qwen: bool) -> Result<(), &'static str> {
    use std::os::windows::ffi::OsStrExt;
    use std::sync::OnceLock;
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };

    fn load(name: &'static str) -> Result<(), &'static str> {
        let file: Vec<u16> = cuda_dll(name)?.as_os_str().encode_wide().chain([0]).collect();
        let flags = LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32;
        let module = unsafe { LoadLibraryExW(file.as_ptr(), std::ptr::null_mut(), flags) };
        if module.is_null() { Err(name) } else { Ok(()) }
    }

    static BLAS: OnceLock<Result<(), &str>> = OnceLock::new();
    static RAND: OnceLock<Result<(), &str>> = OnceLock::new();
    (*BLAS.get_or_init(|| BLAS_DLLS.into_iter().try_for_each(load)))?;
    if qwen {
        (*RAND.get_or_init(|| load("curand64_10.dll")))?;
    }
    Ok(())
}

pub fn trim_idle_memory() {
    unsafe {
        windows_sys::Win32::System::ProcessStatus::EmptyWorkingSet(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
        );
    }
}

pub fn copy_text(owner: isize, text: &str) -> Result<(), String> {
    unsafe {
        if OpenClipboard(owner as HWND) == 0 {
            return Err("Clipboard sedang dipakai aplikasi lain.".into());
        }
        let result = (|| {
            if EmptyClipboard() == 0 {
                return Err("Clipboard tidak dapat dikosongkan.".to_owned());
            }
            set_data(CF_UNICODETEXT, &wide(text))?;
            for name in ["CanIncludeInClipboardHistory", "CanUploadToCloudClipboard"] {
                let format = RegisterClipboardFormatW(wide(name).as_ptr());
                set_data(format, &[0u16, 0u16])?;
            }
            let format = RegisterClipboardFormatW(wide("ExcludeClipboardContentFromMonitorProcessing").as_ptr());
            set_data(format, &[0u16, 0u16])
        })();
        CloseClipboard();
        result
    }
}

unsafe fn set_data(format: u32, data: &[u16]) -> Result<(), String> {
    let bytes = std::mem::size_of_val(data);
    unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if mem.is_null() {
            return Err("Memori clipboard tidak cukup.".into());
        }
        let ptr = GlobalLock(mem) as *mut u16;
        if ptr.is_null() {
            GlobalFree(mem);
            return Err("Memori clipboard tidak dapat dikunci.".into());
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        GlobalUnlock(mem);
        if SetClipboardData(format, mem).is_null() {
            GlobalFree(mem);
            return Err("Teks tidak dapat disalin.".into());
        }
    }
    Ok(())
}

type HotkeyCallback = dyn Fn(bool) + Send + Sync;
struct HotkeyBinding {
    id: u32,
    pressed: bool,
    callback: Weak<HotkeyCallback>,
}

static HOTKEY_CALLBACK: Mutex<Option<HotkeyBinding>> = Mutex::new(None);

fn hotkey_event(e: GlobalHotKeyEvent) {
    let mut binding = HOTKEY_CALLBACK.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(active) = binding.as_mut()
        && active.id == e.id
        && let Some(callback) = active.callback.upgrade()
    {
        active.pressed = e.state() == HotKeyState::Pressed;
        callback(active.pressed);
    }
}

pub struct Hotkeys {
    manager: GlobalHotKeyManager,
    pub active: Option<(HotKey, String)>,
    callback: Arc<HotkeyCallback>,
}

impl Hotkeys {
    pub fn new(on_event: impl Fn(bool) + Send + Sync + 'static) -> Result<Self, String> {
        let manager = GlobalHotKeyManager::new().map_err(|e| format!("Shortcut global tidak tersedia: {e}"))?;
        let callback: Arc<HotkeyCallback> = Arc::new(on_event);
        GlobalHotKeyEvent::set_event_handler(Some(hotkey_event));
        Ok(Self {
            manager,
            active: None,
            callback,
        })
    }

    pub fn set(&mut self, text: &str) -> Result<(), String> {
        let hotkey: HotKey = text
            .trim()
            .parse()
            .map_err(|e| format!("Format shortcut tidak dikenali: {e}"))?;
        if self.active.as_ref().is_some_and(|(h, _)| *h == hotkey) {
            return Ok(());
        }
        let mut binding = HOTKEY_CALLBACK.lock().unwrap_or_else(PoisonError::into_inner);
        if self.active.is_some() && binding.as_ref().is_some_and(|active| active.pressed) {
            return Err("Lepaskan shortcut sebelum menggantinya.".into());
        }
        self.manager.register(hotkey).map_err(|_| {
            format!(
                "Shortcut {} sudah dipakai aplikasi lain atau ditolak Windows.",
                text.trim()
            )
        })?;
        if let Some((old, _)) = self.active.take() {
            let _ = self.manager.unregister(old);
        }
        *binding = Some(HotkeyBinding {
            id: hotkey.id(),
            pressed: false,
            callback: Arc::downgrade(&self.callback),
        });
        self.active = Some((hotkey, text.trim().to_owned()));
        Ok(())
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        if let Some((hotkey, _)) = self.active.take() {
            let _ = self.manager.unregister(hotkey);
        }
    }
}

pub enum TrayAction {
    Open,
    Cancel,
    Quit,
}

pub struct Tray {
    items: [MenuItem; 3],
    _icon: TrayIcon,
    _callback: Arc<TrayCallback>,
}

struct TrayCallback {
    ids: [MenuId; 3],
    action: Box<dyn Fn(TrayAction) + Send + Sync>,
}

static TRAY_CALLBACK: Mutex<Option<Weak<TrayCallback>>> = Mutex::new(None);

fn menu_event(e: MenuEvent) {
    let callback = TRAY_CALLBACK
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(Weak::upgrade);
    if let Some(callback) = callback {
        if e.id == callback.ids[0] {
            (callback.action)(TrayAction::Open)
        } else if e.id == callback.ids[1] {
            (callback.action)(TrayAction::Cancel)
        } else if e.id == callback.ids[2] {
            (callback.action)(TrayAction::Quit)
        }
    }
}

fn tray_event(e: TrayIconEvent) {
    let callback = TRAY_CALLBACK
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(Weak::upgrade);
    if let TrayIconEvent::Click {
        button: MouseButton::Left,
        button_state: MouseButtonState::Up,
        ..
    } = e
        && let Some(callback) = callback
    {
        (callback.action)(TrayAction::Open)
    }
}

pub fn create_tray(on_action: impl Fn(TrayAction) + Send + Sync + 'static) -> Result<Tray, String> {
    let open = MenuItem::new(format!("Buka {APP_NAME}"), true, None);
    let cancel = MenuItem::new("Batalkan rekaman/proses", true, None);
    let quit = MenuItem::new("Keluar", true, None);
    let ids: [MenuId; 3] = [open.id().clone(), cancel.id().clone(), quit.id().clone()];
    let menu =
        Menu::with_items(&[&open, &cancel, &PredefinedMenuItem::separator(), &quit]).map_err(|e| e.to_string())?;
    let icon = TrayIconBuilder::new()
        .with_tooltip(APP_NAME)
        .with_icon(tray_icon_image()?)
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()
        .map_err(|e| format!("Ikon tray gagal dibuat: {e}"))?;
    let callback = Arc::new(TrayCallback {
        ids,
        action: Box::new(on_action),
    });
    *TRAY_CALLBACK.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::downgrade(&callback));
    MenuEvent::set_event_handler(Some(menu_event));
    TrayIconEvent::set_event_handler(Some(tray_event));
    Ok(Tray {
        items: [open, cancel, quit],
        _icon: icon,
        _callback: callback,
    })
}

fn tray_icon_image() -> Result<tray_icon::Icon, String> {
    let n = crate::theme::LOGO_SIZE as u32;
    tray_icon::Icon::from_rgba(crate::theme::LOGO_RGBA.to_vec(), n, n)
        .map_err(|e| format!("Ikon tray tidak valid: {e}"))
}

pub fn utc_year_month() -> (u16, u16) {
    let mut t = windows_sys::Win32::Foundation::SYSTEMTIME::default();
    unsafe {
        windows_sys::Win32::System::SystemInformation::GetSystemTime(&mut t);
    }
    (t.wYear, t.wMonth)
}

pub fn set_auto_startup(enabled: bool) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::*;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let command = wide(&format!("\"{}\" --tray", exe.display()));
    let mut key = std::ptr::null_mut();
    let result = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run").as_ptr(),
            0,
            std::ptr::null(),
            0,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        )
    };
    if result != 0 {
        return Err(format!("Auto-startup gagal: {result}"));
    }
    let result = unsafe {
        let result = if enabled {
            RegSetValueExW(
                key,
                wide(APP_ID).as_ptr(),
                0,
                REG_SZ,
                command.as_ptr().cast(),
                (command.len() * 2) as u32,
            )
        } else {
            RegDeleteValueW(key, wide(APP_ID).as_ptr())
        };
        RegCloseKey(key);
        result
    };
    if result == 0 || (!enabled && result == 2) {
        Ok(())
    } else {
        Err(format!("Auto-startup gagal: {result}"))
    }
}

impl Tray {
    pub fn set_english(&self, english: bool) {
        let open = format!("{} {APP_NAME}", if english { "Open" } else { "Buka" });
        let labels = if english {
            [open.as_str(), "Cancel recording/processing", "Quit"]
        } else {
            [open.as_str(), "Batalkan rekaman/proses", "Keluar"]
        };
        for (item, label) in self.items.iter().zip(labels) {
            item.set_text(label);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn keep_screen_on_sets_and_clears_windows_idle_requests() {
        assert!(super::set_keep_screen_on(true));
        let flags = super::ES_CONTINUOUS | super::ES_DISPLAY_REQUIRED | super::ES_SYSTEM_REQUIRED;
        assert_eq!(unsafe { super::SetThreadExecutionState(flags) }, flags);
        assert!(super::set_keep_screen_on(false));
        assert_eq!(
            unsafe { super::SetThreadExecutionState(super::ES_CONTINUOUS) },
            super::ES_CONTINUOUS
        );
    }

    use super::*;

    #[test]
    fn startup_and_reopen_wait_for_complete_frame_including_discarded_passes() {
        use eframe::egui::{Context, RawInput, ViewportCommand, ViewportId};

        assert!(StartupWindow::new(0, 0).is_none());
        let ctx = Context::default();
        for _ in 0..3 {
            let startup = StartupWindow {
                hwnd: 0,
                frame: ctx.cumulative_frame_nr(),
            };
            let logic = ctx.run_logic(&RawInput::default(), |ctx| assert!(!startup.ready(ctx)));
            assert!(logic.viewport_commands[&ViewportId::ROOT].contains(&ViewportCommand::RequestPaintWhileHidden));
            let mut passes = 0;
            let _ = ctx.run_ui(RawInput::default(), |ui| {
                assert!(!startup.ready(ui.ctx()));
                passes += 1;
                ui.label("Uji");
                if passes == 1 {
                    ui.ctx().request_discard("uji multipass");
                }
            });
            assert_eq!(passes, 2);
            assert!(startup.ready(&ctx));
        }
    }

    #[test]
    fn callbacks_release_targets_and_hotkeys_can_be_recreated() {
        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        for expected in 1..=2 {
            let target = Arc::clone(&calls);
            let mut hotkeys = Hotkeys::new(move |_| {
                target.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap();
            hotkeys.set("Ctrl+Alt+F23").unwrap();
            let old = hotkeys.active.as_ref().unwrap().0.id();
            hotkey_event(GlobalHotKeyEvent {
                id: old,
                state: HotKeyState::Pressed,
            });
            assert!(hotkeys.set("Ctrl+Alt+F24").is_err());
            hotkey_event(GlobalHotKeyEvent {
                id: old,
                state: HotKeyState::Released,
            });
            hotkeys.set("Ctrl+Alt+F24").unwrap();
            hotkey_event(GlobalHotKeyEvent {
                id: old,
                state: HotKeyState::Released,
            });
            hotkey_event(GlobalHotKeyEvent {
                id: hotkeys.active.as_ref().unwrap().0.id(),
                state: HotKeyState::Released,
            });
            assert_eq!(calls.load(Ordering::SeqCst), 3 * expected);
            drop(hotkeys);
            assert_eq!(Arc::strong_count(&calls), 1);
        }
        let target = Arc::clone(&calls);
        let callback = Arc::new(TrayCallback {
            ids: [MenuId::new("open"), MenuId::new("cancel"), MenuId::new("quit")],
            action: Box::new(move |_| {
                target.fetch_add(1, Ordering::SeqCst);
            }),
        });
        *TRAY_CALLBACK.lock().unwrap() = Some(Arc::downgrade(&callback));
        menu_event(MenuEvent {
            id: MenuId::new("open"),
        });
        assert_eq!(calls.load(Ordering::SeqCst), 7);
        drop(callback);
        menu_event(MenuEvent {
            id: MenuId::new("open"),
        });
        assert_eq!(calls.load(Ordering::SeqCst), 7);
        assert_eq!(Arc::strong_count(&calls), 1);
    }

    #[test]
    fn insertion_guards_and_unicode() {
        let result = insert_text(Target { hwnd: 0, pid: 0 }, "uji", &AtomicBool::new(true));
        assert_eq!(result, Inserted::Blocked("Aplikasi ditutup.".into()));

        let a = Target { hwnd: 1, pid: 10 };
        let b = Target { hwnd: 2, pid: 10 };
        assert_eq!(may_insert(Some(a), Some(a)), Ok(a));
        assert_eq!(may_insert(Some(a), Some(b)), Err(Blocked::TargetChanged));
        assert_eq!(may_insert(Some(a), None), Err(Blocked::TargetChanged));
        assert_eq!(may_insert(None, Some(a)), Err(Blocked::NoTarget));

        let inputs = unicode_inputs(&['é', '😀']);
        assert_eq!(inputs.len(), 6);
        let units: Vec<u16> = inputs.iter().map(|i| unsafe { i.Anonymous.ki.wScan }).collect();
        assert_eq!(units, [0xE9, 0xE9, 0xD83D, 0xD83D, 0xDE00, 0xDE00]);
        assert!(inputs.iter().all(|i| unsafe { i.Anonymous.ki.wVk } == 0));
        let flags: Vec<u32> = inputs.iter().map(|i| unsafe { i.Anonymous.ki.dwFlags }).collect();
        assert_eq!(flags[0], KEYEVENTF_UNICODE);
        assert_eq!(flags[1], KEYEVENTF_UNICODE | KEYEVENTF_KEYUP);
    }

    #[test]
    fn changed_window_stops_between_batches() {
        let target = Target { hwnd: 1, pid: 2 };
        let mut checks = 0;
        let mut sends = 0;
        let result = insert_batches(
            target,
            &"x".repeat(BATCH_CHARS + 1),
            &AtomicBool::new(false),
            |_| {
                checks += 1;
                (checks == 1).then_some(target)
            },
            |inputs| {
                sends += 1;
                inputs.len()
            },
        );
        assert_eq!(sends, 1);
        assert_eq!(
            result,
            Inserted::Partial {
                sent: BATCH_CHARS,
                total: BATCH_CHARS + 1
            }
        );
    }

    #[test]
    fn partial_send_is_never_retried_and_shutdown_stops_next_batch() {
        let target = Target { hwnd: 1, pid: 2 };
        let cancelled = AtomicBool::new(false);
        let mut sends = 0;
        let result = insert_batches(
            target,
            "abc",
            &cancelled,
            |_| Some(target),
            |_| {
                sends += 1;
                1
            },
        );
        assert_eq!(sends, 1);
        assert_eq!(result, Inserted::Partial { sent: 0, total: 3 });
        let result = insert_batches(
            target,
            &"x".repeat(BATCH_CHARS + 1),
            &cancelled,
            |_| Some(target),
            |inputs| {
                cancelled.store(true, Ordering::SeqCst);
                inputs.len()
            },
        );
        assert_eq!(
            result,
            Inserted::Partial {
                sent: BATCH_CHARS,
                total: BATCH_CHARS + 1
            }
        );
    }
}
