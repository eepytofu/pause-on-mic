use std::cell::RefCell;
use std::mem::size_of;
use std::ptr;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, HBITMAP, HGDIOBJ, SelectObject,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Registry::HKEY_CURRENT_USER;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CheckMenuRadioItem, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
    DI_NORMAL, DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW,
    DrawIconEx, GWLP_USERDATA, GetCursorPos, GetMessageW, GetSystemMetrics, GetWindowLongPtrW,
    HICON, ICONINFO, IMAGE_ICON, IsWindow, LR_DEFAULTCOLOR, LoadImageW, MENUITEMINFOW,
    MF_BYCOMMAND, MF_CHECKED, MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MIIM_BITMAP, MSG,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SM_CXSMICON,
    SM_CYSMICON, SW_SHOWNORMAL, SetForegroundWindow, SetMenuItemInfoW, SetWindowLongPtrW,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage,
    WINDOW_EX_STYLE, WM_APP, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_DPICHANGED, WM_ENDSESSION,
    WM_LBUTTONUP, WM_NCDESTROY, WM_NULL, WM_RBUTTONUP, WM_SETTINGCHANGE, WNDCLASSW,
    WS_OVERLAPPEDWINDOW,
};
use windows::core::{PCSTR, PCWSTR, Result};

use crate::com::{
    delete_reg_value, is_win10_1903_or_newer, read_reg_binary, read_reg_dword, read_reg_string,
    to_wide_null, write_reg_dword, write_reg_string,
};
use crate::engine::{
    ActionMode, ControllerHandle, DEFAULT_DUCK_PERCENT, TrayStatus, clamp_duck_percent,
};

const TRAY_ICON_ID: u32 = 1;
const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_APP_REFRESH_TRAY: u32 = WM_APP + 2;

const CMD_OPEN_REPO: usize = 1000;
const CMD_ENABLED: usize = 1001;
const CMD_MODE_PAUSE: usize = 1002;
const CMD_MODE_DUCK: usize = 1003;
const CMD_STARTUP: usize = 1004;
const CMD_QUIT: usize = 1005;
const CMD_DUCK_BASE: usize = 1010;
const DUCK_PRESETS: [u32; 4] = [10, 20, 35, 50];
const REPO_URL: &str = "https://github.com/eepytofu/pause-on-mic";

const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const STARTUP_APPROVED_PATH: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const RUN_VALUE_NAME: &str = "pause-on-mic";
const PREFS_KEY_PATH: &str = r"Software\pause-on-mic";
const PREFS_MODE_VALUE: &str = "Mode";
const PREFS_DUCK_VALUE: &str = "DuckVolume";
const PERSONALIZE_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";

/// Reads the persisted `ActionMode` from HKCU, defaulting to `ActionMode::Pause`.
pub fn load_saved_mode() -> ActionMode {
    read_reg_string(HKEY_CURRENT_USER, PREFS_KEY_PATH, PREFS_MODE_VALUE)
        .and_then(|s| ActionMode::parse(&s))
        .unwrap_or(ActionMode::Pause)
}

fn save_mode(mode: ActionMode) {
    let _ = write_reg_string(
        HKEY_CURRENT_USER,
        PREFS_KEY_PATH,
        PREFS_MODE_VALUE,
        mode.as_str(),
    );
}

/// Reads the persisted Duck volume percentage from HKCU, defaulting to `DEFAULT_DUCK_PERCENT`.
pub fn load_saved_duck_percent() -> u32 {
    read_reg_dword(HKEY_CURRENT_USER, PREFS_KEY_PATH, PREFS_DUCK_VALUE)
        .map(clamp_duck_percent)
        .unwrap_or(DEFAULT_DUCK_PERCENT)
}

fn save_duck_percent(percent: u32) {
    let _ = write_reg_dword(
        HKEY_CURRENT_USER,
        PREFS_KEY_PATH,
        PREFS_DUCK_VALUE,
        clamp_duck_percent(percent),
    );
}

/// Keeps the `Run` registry path pointing at the current executable when a portable
/// binary is moved while `Start with Windows` is already enabled.
pub fn reconcile_startup_path() {
    if !is_startup_enabled() {
        return;
    }
    let Ok(expected) = startup_command() else {
        return;
    };
    if read_reg_string(HKEY_CURRENT_USER, RUN_KEY_PATH, RUN_VALUE_NAME).as_deref()
        != Some(expected.as_str())
    {
        let _ = write_reg_string(HKEY_CURRENT_USER, RUN_KEY_PATH, RUN_VALUE_NAME, &expected);
    }
}

type SetPreferredAppModeFn = unsafe extern "system" fn(i32) -> i32;
type FlushMenuThemesFn = unsafe extern "system" fn();

struct UxThemeProcs {
    set_preferred_app_mode: Option<SetPreferredAppModeFn>,
    flush_menu_themes: Option<FlushMenuThemesFn>,
}

/// Loads `uxtheme.dll` from `System32` at most once per process on Windows 10 1903+ (build >= 18362)
/// and caches undocumented ordinals 135 (`SetPreferredAppMode`) and 136 (`FlushMenuThemes`) so
/// repeated `WM_SETTINGCHANGE` events never leak module refcounts or load a planted local DLL.
fn uxtheme_procs() -> &'static UxThemeProcs {
    static PROCS: OnceLock<UxThemeProcs> = OnceLock::new();
    PROCS.get_or_init(|| {
        if !is_win10_1903_or_newer() {
            return UxThemeProcs {
                set_preferred_app_mode: None,
                flush_menu_themes: None,
            };
        }
        let dll_w = to_wide_null("uxtheme.dll");
        // SAFETY: Loading `uxtheme.dll` strictly from `System32` once for process lifetime.
        let Ok(module) =
            (unsafe { LoadLibraryExW(PCWSTR(dll_w.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) })
        else {
            return UxThemeProcs {
                set_preferred_app_mode: None,
                flush_menu_themes: None,
            };
        };
        // SAFETY: Gated on Windows 10 build >= 18362 above, where undocumented uxtheme ordinal 135
        // is `SetPreferredAppMode(i32) -> i32`.
        let set_preferred_app_mode =
            unsafe { GetProcAddress(module, PCSTR(ptr::without_provenance(135))) }.map(|p| {
                // SAFETY: Non-null function pointer matching `SetPreferredAppMode`'s ABI on build >= 18362.
                unsafe { std::mem::transmute::<_, SetPreferredAppModeFn>(p) }
            });
        // SAFETY: Gated on Windows 10 build >= 18362 above, where undocumented uxtheme ordinal 136
        // is `FlushMenuThemes()`.
        let flush_menu_themes =
            unsafe { GetProcAddress(module, PCSTR(ptr::without_provenance(136))) }.map(|p| {
                // SAFETY: Non-null function pointer matching `FlushMenuThemes`'s ABI on build >= 18362.
                unsafe { std::mem::transmute::<_, FlushMenuThemesFn>(p) }
            });
        UxThemeProcs {
            set_preferred_app_mode,
            flush_menu_themes,
        }
    })
}

/// Opts Win32 popup menus into Windows 10 1903+ / Windows 11 dark-mode theming (`AllowDark` = 1).
fn init_dark_mode_menus() {
    let procs = uxtheme_procs();
    if let Some(set_mode) = procs.set_preferred_app_mode {
        // SAFETY: Passing `AllowDark` (1) on the UI thread before creating popup menus.
        unsafe {
            let _ = set_mode(1);
        }
    }
    flush_menu_themes();
}

fn flush_menu_themes() {
    if let Some(flush) = uxtheme_procs().flush_menu_themes {
        // SAFETY: Refreshing cached Win32 popup menu theme brushes on the UI thread.
        unsafe {
            flush();
        }
    }
}

/// Thread-safe handle allowing the worker thread to request a tray icon/tooltip refresh.
#[derive(Clone, Copy)]
pub struct TrayNotifier {
    hwnd_raw: isize,
}

impl TrayNotifier {
    fn new(hwnd: HWND) -> Self {
        Self {
            hwnd_raw: hwnd.0 as isize,
        }
    }

    pub fn notify_refresh(&self) {
        if self.hwnd_raw != 0 {
            let hwnd = HWND(self.hwnd_raw as *mut core::ffi::c_void);
            // SAFETY: `PostMessageW` is explicitly thread-safe in Win32; invalid/closed
            // windows simply return an error which we ignore.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_APP_REFRESH_TRAY, WPARAM(0), LPARAM(0)) };
        }
    }
}

struct OwnedIcon(HICON);

impl Drop for OwnedIcon {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Icon handle is owned exclusively by this struct.
            let _ = unsafe { DestroyIcon(self.0) };
        }
    }
}

struct OwnedBitmap(HBITMAP);

impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Bitmap handle is owned exclusively by this struct.
            let _ = unsafe { DeleteObject(HGDIOBJ(self.0.0)) };
        }
    }
}

fn window_dpi(hwnd: HWND) -> u32 {
    // SAFETY: Querying live PerMonitorV2 DPI for our own window handle; falls back to 96 on 0.
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 { 96 } else { dpi }
}

fn small_icon_metrics_for_dpi(dpi: u32) -> (i32, i32) {
    // SAFETY: `GetSystemMetricsForDpi` returns live per-DPI small icon dimensions under PerMonitorV2.
    let cx = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi) };
    // SAFETY: `GetSystemMetricsForDpi` returns live per-DPI small icon dimensions under PerMonitorV2.
    let cy = unsafe { GetSystemMetricsForDpi(SM_CYSMICON, dpi) };
    let cx = if cx > 0 {
        cx
    } else {
        // SAFETY: Standard system metric fallback.
        unsafe { GetSystemMetrics(SM_CXSMICON) }
    };
    let cy = if cy > 0 {
        cy
    } else {
        // SAFETY: Standard system metric fallback.
        unsafe { GetSystemMetrics(SM_CYSMICON) }
    };
    (cx.clamp(16, 64), cy.clamp(16, 64))
}

/// Renders the embedded application icon (resource ID 1) into a 32-bpp ARGB bitmap sized
/// for Win32 popup menu items (`MIIM_BITMAP`) at the given DPI.
fn load_menu_app_bitmap(hinstance: HINSTANCE, dpi: u32) -> Option<Rc<OwnedBitmap>> {
    let (cx, cy) = small_icon_metrics_for_dpi(dpi);

    // SAFETY: Resource ID 1 is embedded by `build.rs` (`1 ICON "assets/app.ico"`).
    let raw_icon = unsafe {
        LoadImageW(
            Some(hinstance),
            PCWSTR(ptr::without_provenance(1)),
            IMAGE_ICON,
            cx,
            cy,
            LR_DEFAULTCOLOR,
        )
    }
    .ok()?;
    let icon = OwnedIcon(HICON(raw_icon.0));

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or(0),
            biWidth: cx,
            biHeight: -cy,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits_ptr: *mut core::ffi::c_void = ptr::null_mut();
    // SAFETY: Allocating a zero-initialized 32-bpp top-down DIB for `DrawIconEx`.
    let bmp =
        unsafe { CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) }.ok()?;
    let owned_bmp = OwnedBitmap(bmp);
    if bits_ptr.is_null() {
        return None;
    }

    // SAFETY: Drawing the loaded icon into the DIB via a temporary memory DC, then releasing DC.
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return None;
        }
        let prev = SelectObject(dc, HGDIOBJ(owned_bmp.0.0));
        let _ = DrawIconEx(dc, 0, 0, icon.0, cx, cy, 0, None, DI_NORMAL);
        let _ = SelectObject(dc, prev);
        let _ = DeleteDC(dc);
    }

    Some(Rc::new(owned_bmp))
}

struct WindowGuard(HWND);

impl Drop for WindowGuard {
    fn drop(&mut self) {
        // SAFETY: Only destroy if the window is still live (not already destroyed via WM_DESTROY).
        if unsafe { IsWindow(Some(self.0)) }.as_bool() {
            // SAFETY: Destroying the hidden tray window owned by this thread.
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }
}

fn tray_icon_size_for_dpi(dpi: u32) -> i32 {
    small_icon_metrics_for_dpi(dpi).0
}

struct IconSet {
    light_taskbar: bool,
    icon_size: i32,
    watching: OwnedIcon,
    active: OwnedIcon,
    disabled: OwnedIcon,
}

impl IconSet {
    fn build(light_taskbar: bool, icon_size: i32) -> Result<Self> {
        let fg: [u8; 3] = if light_taskbar {
            [32, 34, 38]
        } else {
            [242, 244, 248]
        };
        let muted_fg: [u8; 3] = if light_taskbar {
            [125, 130, 138]
        } else {
            [135, 140, 150]
        };
        // Matches the terracotta wave ticks in assets/icon.svg.
        let accent: [u8; 3] = [229, 122, 84];

        Ok(Self {
            light_taskbar,
            icon_size,
            watching: create_tray_icon(icon_size, fg, None, false)?,
            active: create_tray_icon(icon_size, fg, Some(accent), false)?,
            disabled: create_tray_icon(icon_size, muted_fg, None, true)?,
        })
    }

    fn icon_for(&self, status: &TrayStatus) -> HICON {
        match status {
            TrayStatus::Watching { .. } => self.watching.0,
            TrayStatus::MicActiveNoMedia { .. }
            | TrayStatus::Paused { .. }
            | TrayStatus::Ducked { .. } => self.active.0,
            TrayStatus::Disabled | TrayStatus::Unavailable => self.disabled.0,
        }
    }
}

struct TrayState {
    hwnd: HWND,
    hinstance: HINSTANCE,
    taskbar_created_msg: u32,
    shared_status: Arc<Mutex<TrayStatus>>,
    controller: Option<ControllerHandle>,
    enabled: bool,
    mode: ActionMode,
    duck_percent: u32,
    icons: IconSet,
    menu_icon: Option<Rc<OwnedBitmap>>,
    icon_added: bool,
}

impl TrayState {
    fn current_status(&self) -> TrayStatus {
        self.shared_status
            .lock()
            .map(|g| g.clone())
            .unwrap_or(TrayStatus::Watching { mode: self.mode })
    }

    fn add_or_update_icon(&mut self, add: bool) {
        let status = self.current_status();
        let tooltip = format_tooltip(&status);
        let mut nid = NOTIFYICONDATAW {
            cbSize: u32::try_from(size_of::<NOTIFYICONDATAW>()).unwrap_or(0),
            hWnd: self.hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY_CALLBACK,
            hIcon: self.icons.icon_for(&status),
            ..Default::default()
        };
        write_wide_buf(&mut nid.szTip, &tooltip);

        let action = if add || !self.icon_added {
            NIM_ADD
        } else {
            NIM_MODIFY
        };
        // SAFETY: Valid `NOTIFYICONDATAW` with initialized `cbSize` and live `hWnd`/`hIcon`.
        let ok = unsafe { Shell_NotifyIconW(action, &nid) }.as_bool();
        if action == NIM_ADD && ok {
            self.icon_added = true;
        }
    }

    fn remove_icon(&mut self) {
        if !self.icon_added {
            return;
        }
        let nid = NOTIFYICONDATAW {
            cbSize: u32::try_from(size_of::<NOTIFYICONDATAW>()).unwrap_or(0),
            hWnd: self.hwnd,
            uID: TRAY_ICON_ID,
            ..Default::default()
        };
        // SAFETY: Removing the tray icon previously added for `self.hwnd` and `TRAY_ICON_ID`.
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
        self.icon_added = false;
    }

    fn refresh_theme_and_dpi(&mut self, flush_themes: bool, dpi_override: Option<u32>) {
        if flush_themes {
            flush_menu_themes();
        }
        let light = system_uses_light_taskbar();
        let dpi = dpi_override.unwrap_or_else(|| window_dpi(self.hwnd));
        let size = tray_icon_size_for_dpi(dpi);
        if size != self.icons.icon_size {
            self.menu_icon = load_menu_app_bitmap(self.hinstance, dpi);
        }
        if (light != self.icons.light_taskbar || size != self.icons.icon_size)
            && let Ok(new_icons) = IconSet::build(light, size)
        {
            self.icons = new_icons;
            self.add_or_update_icon(false);
        }
    }

    fn handle_command(&mut self, cmd_id: usize) -> Option<HWND> {
        match cmd_id {
            CMD_OPEN_REPO => {
                let verb_w = to_wide_null("open");
                let url_w = to_wide_null(REPO_URL);
                // SAFETY: Opening the project's HTTPS URL in the default browser via ShellExecuteW.
                unsafe {
                    let _ = ShellExecuteW(
                        None,
                        PCWSTR(verb_w.as_ptr()),
                        PCWSTR(url_w.as_ptr()),
                        PCWSTR::null(),
                        PCWSTR::null(),
                        SW_SHOWNORMAL,
                    );
                }
                None
            }
            CMD_ENABLED => {
                self.enabled = !self.enabled;
                if let Some(ctrl) = &self.controller {
                    ctrl.set_enabled(self.enabled);
                }
                None
            }
            CMD_MODE_PAUSE => {
                if self.mode != ActionMode::Pause {
                    self.mode = ActionMode::Pause;
                    save_mode(self.mode);
                    if let Some(ctrl) = &self.controller {
                        ctrl.set_mode(self.mode);
                    }
                }
                None
            }
            CMD_MODE_DUCK => {
                if self.mode != ActionMode::Duck {
                    self.mode = ActionMode::Duck;
                    save_mode(self.mode);
                    if let Some(ctrl) = &self.controller {
                        ctrl.set_mode(self.mode);
                    }
                }
                None
            }
            CMD_STARTUP => {
                let target = !is_startup_enabled();
                let _ = set_startup_enabled(target);
                None
            }
            CMD_QUIT => Some(self.hwnd),
            id if (CMD_DUCK_BASE..CMD_DUCK_BASE + DUCK_PRESETS.len()).contains(&id) => {
                let pct = DUCK_PRESETS[id - CMD_DUCK_BASE];
                if self.duck_percent != pct {
                    self.duck_percent = pct;
                    save_duck_percent(pct);
                    if let Some(ctrl) = &self.controller {
                        ctrl.set_duck_percent(pct);
                    }
                }
                None
            }
            _ => None,
        }
    }
}

fn show_context_menu(
    hwnd: HWND,
    enabled: bool,
    mode: ActionMode,
    duck_percent: u32,
    menu_icon: Option<Rc<OwnedBitmap>>,
) {
    let startup_on = is_startup_enabled();
    let duck_submenu_label = format!("Duck volume ({duck_percent}%)");

    // SAFETY: Standard Win32 popup menu construction and tracking on the UI thread.
    // Called without holding any `RefCell` borrow because `TrackPopupMenu` runs a nested
    // modal message loop that re-enters `window_proc`. Holding `Rc<OwnedBitmap>` keeps the
    // `HBITMAP` alive until after `DestroyMenu` even if `WM_DPICHANGED` replaces `state.menu_icon`.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let app_w = to_wide_null("pause-on-mic");
        let enabled_w = to_wide_null("Enabled");
        let pause_w = to_wide_null("Mode: Pause");
        let duck_w = to_wide_null("Mode: Duck");
        let duck_vol_w = to_wide_null(&duck_submenu_label);
        let startup_w = to_wide_null("Start with Windows");
        let quit_w = to_wide_null("Quit");

        let _ = AppendMenuW(menu, MF_STRING, CMD_OPEN_REPO, PCWSTR(app_w.as_ptr()));
        if let Some(bmp) = menu_icon.as_deref() {
            let mii = MENUITEMINFOW {
                cbSize: u32::try_from(size_of::<MENUITEMINFOW>()).unwrap_or(0),
                fMask: MIIM_BITMAP,
                hbmpItem: bmp.0,
                ..Default::default()
            };
            let _ = SetMenuItemInfoW(menu, CMD_OPEN_REPO as u32, false, &mii);
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            menu,
            MF_STRING | if enabled { MF_CHECKED } else { MF_UNCHECKED },
            CMD_ENABLED,
            PCWSTR(enabled_w.as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_MODE_PAUSE, PCWSTR(pause_w.as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, CMD_MODE_DUCK, PCWSTR(duck_w.as_ptr()));
        let checked_cmd = match mode {
            ActionMode::Pause => CMD_MODE_PAUSE as u32,
            ActionMode::Duck => CMD_MODE_DUCK as u32,
        };
        let _ = CheckMenuRadioItem(
            menu,
            CMD_MODE_PAUSE as u32,
            CMD_MODE_DUCK as u32,
            checked_cmd,
            MF_BYCOMMAND.0,
        );

        if let Ok(duck_sub) = CreatePopupMenu() {
            for (idx, pct) in DUCK_PRESETS.iter().enumerate() {
                let label_w = to_wide_null(&format!("{pct}%"));
                let _ = AppendMenuW(
                    duck_sub,
                    MF_STRING,
                    CMD_DUCK_BASE + idx,
                    PCWSTR(label_w.as_ptr()),
                );
            }
            if let Some(active_idx) = DUCK_PRESETS.iter().position(|&p| p == duck_percent) {
                let first = CMD_DUCK_BASE as u32;
                let last = (CMD_DUCK_BASE + DUCK_PRESETS.len() - 1) as u32;
                let _ = CheckMenuRadioItem(
                    duck_sub,
                    first,
                    last,
                    (CMD_DUCK_BASE + active_idx) as u32,
                    MF_BYCOMMAND.0,
                );
            }
            // Ownership of `duck_sub` transfers to `menu` on `AppendMenuW(MF_POPUP)`;
            // `DestroyMenu(menu)` below destroys both menus.
            if AppendMenuW(
                menu,
                MF_POPUP,
                duck_sub.0 as usize,
                PCWSTR(duck_vol_w.as_ptr()),
            )
            .is_err()
            {
                let _ = DestroyMenu(duck_sub);
            }
        }

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            menu,
            MF_STRING | if startup_on { MF_CHECKED } else { MF_UNCHECKED },
            CMD_STARTUP,
            PCWSTR(startup_w.as_ptr()),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, PCWSTR(quit_w.as_ptr()));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        );
        // Required Win32 idiom so clicking outside dismisses the tray menu cleanly.
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
    }
}

/// Runs the hidden Win32 tray window and message loop until the user clicks Quit.
pub fn run<F>(
    initial_mode: ActionMode,
    initial_duck_percent: u32,
    shared_status: Arc<Mutex<TrayStatus>>,
    start_controller: F,
) -> Result<()>
where
    F: FnOnce(TrayNotifier) -> std::io::Result<ControllerHandle>,
{
    init_dark_mode_menus();

    let class_name = to_wide_null("PauseOnMicTrayWindowClass");
    let window_title = to_wide_null("pause-on-mic");

    // SAFETY: Module handle of current executable is always valid.
    let hinstance: HINSTANCE = unsafe { GetModuleHandleW(None)? }.into();

    let wc = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: hinstance,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    // SAFETY: Valid `WNDCLASSW` with static-compatible `window_proc`.
    let atom = unsafe { RegisterClassW(&wc) };
    if atom == 0 {
        return Err(windows::core::Error::from_thread());
    }

    // Use a hidden top-level window (not `HWND_MESSAGE`) so Windows delivers
    // broadcast `TaskbarCreated` and `WM_SETTINGCHANGE` notifications.
    // SAFETY: Creating a hidden window owned by this thread.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(window_title.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )?
    };

    let window_guard = WindowGuard(hwnd);

    let taskbar_msg_name = to_wide_null("TaskbarCreated");
    // SAFETY: Valid NUL-terminated UTF-16 message name.
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(PCWSTR(taskbar_msg_name.as_ptr())) };

    let initial_dpi = window_dpi(hwnd);
    let icons = IconSet::build(
        system_uses_light_taskbar(),
        tray_icon_size_for_dpi(initial_dpi),
    )?;
    let menu_icon = load_menu_app_bitmap(hinstance, initial_dpi);
    let notifier = TrayNotifier::new(hwnd);
    let controller = start_controller(notifier).map_err(windows::core::Error::from)?;

    let mut initial_state = TrayState {
        hwnd,
        hinstance,
        taskbar_created_msg,
        shared_status,
        controller: Some(controller),
        enabled: true,
        mode: initial_mode,
        duck_percent: clamp_duck_percent(initial_duck_percent),
        icons,
        menu_icon,
        icon_added: false,
    };
    initial_state.add_or_update_icon(true);

    let state_ptr = Box::into_raw(Box::new(RefCell::new(initial_state)));
    // SAFETY: Storing owned `RefCell<TrayState>` pointer for `window_proc` on the UI thread;
    // reclaimed below after the message loop exits.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
    }

    let mut msg = MSG::default();
    loop {
        // SAFETY: Standard Win32 message loop for the current thread.
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 {
            break;
        }
        // SAFETY: Translating and dispatching the retrieved message.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // SAFETY: Detach `GWLP_USERDATA` only if `hwnd` is still valid (e.g. external `WM_QUIT`
    // without `WM_DESTROY`), then reclaim the `RefCell<TrayState>` box.
    let state_cell = unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        }
        Box::from_raw(state_ptr)
    };
    let mut state = state_cell.into_inner();
    state.remove_icon();
    if let Some(ctrl) = state.controller.take() {
        ctrl.shutdown();
    }
    drop(window_guard);

    Ok(())
}

fn is_theme_setting_change(lparam: LPARAM) -> bool {
    if lparam.0 == 0 {
        return true;
    }
    let ptr = PCWSTR(lparam.0 as *const u16);
    // SAFETY: Windows passes either null or a NUL-terminated UTF-16 setting name in `lParam`.
    unsafe { ptr.to_string() }
        .map(|s| s.eq_ignore_ascii_case("ImmersiveColorSet"))
        .unwrap_or(false)
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `GWLP_USERDATA` holds either null or a valid `*const RefCell<TrayState>`
    // owned by the UI thread until after `GetMessageW` exits.
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<TrayState>;
    // SAFETY: `ptr` is non-null only while the boxed `RefCell<TrayState>` is live on this thread.
    if let Some(cell) = unsafe { ptr.as_ref() } {
        let taskbar_msg = cell
            .try_borrow()
            .map(|s| s.taskbar_created_msg)
            .unwrap_or(0);
        if msg == taskbar_msg && taskbar_msg != 0 {
            if let Ok(mut state) = cell.try_borrow_mut() {
                state.icon_added = false;
                state.refresh_theme_and_dpi(false, None);
                state.add_or_update_icon(true);
            }
            return LRESULT(0);
        }
        match msg {
            WM_TRAY_CALLBACK => {
                let event = u32::try_from(lparam.0 & 0xFFFF).unwrap_or(0);
                if event == WM_RBUTTONUP || event == WM_LBUTTONUP || event == WM_CONTEXTMENU {
                    let snapshot = cell.try_borrow().ok().map(|s| {
                        (
                            s.hwnd,
                            s.enabled,
                            s.mode,
                            s.duck_percent,
                            s.menu_icon.as_ref().map(Rc::clone),
                        )
                    });
                    if let Some((menu_hwnd, enabled, mode, duck_percent, menu_icon)) = snapshot {
                        show_context_menu(menu_hwnd, enabled, mode, duck_percent, menu_icon);
                    }
                }
                return LRESULT(0);
            }
            WM_APP_REFRESH_TRAY => {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    state.add_or_update_icon(false);
                }
                return LRESULT(0);
            }
            WM_SETTINGCHANGE => {
                if is_theme_setting_change(lparam)
                    && let Ok(mut state) = cell.try_borrow_mut()
                {
                    state.refresh_theme_and_dpi(true, None);
                }
                return LRESULT(0);
            }
            WM_DPICHANGED => {
                let new_dpi = u32::try_from(wparam.0 & 0xFFFF).ok().filter(|&d| d > 0);
                if let Ok(mut state) = cell.try_borrow_mut() {
                    state.refresh_theme_and_dpi(false, new_dpi);
                }
                return LRESULT(0);
            }
            WM_COMMAND => {
                let cmd_id = wparam.0 & 0xFFFF;
                let quit_hwnd = cell
                    .try_borrow_mut()
                    .ok()
                    .and_then(|mut s| s.handle_command(cmd_id));
                if let Some(target_hwnd) = quit_hwnd {
                    // SAFETY: Called after releasing the `RefCell` borrow because `DestroyWindow`
                    // dispatches `WM_DESTROY`/`WM_NCDESTROY` synchronously.
                    let _ = unsafe { DestroyWindow(target_hwnd) };
                }
                return LRESULT(0);
            }
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    // Release the `RefCell` borrow before joining the worker thread so any
                    // nested Win32 dispatch cannot observe a held mutable borrow.
                    let ctrl = cell.try_borrow_mut().ok().and_then(|mut state| {
                        state.remove_icon();
                        state.controller.take()
                    });
                    if let Some(ctrl) = ctrl {
                        ctrl.shutdown();
                    }
                }
                return LRESULT(0);
            }
            WM_DESTROY => {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    state.remove_icon();
                }
                // SAFETY: Terminates the UI thread's `GetMessageW` loop.
                unsafe { PostQuitMessage(0) };
                return LRESULT(0);
            }
            WM_NCDESTROY => {
                // SAFETY: Detach userdata before final window teardown so no late message uses it.
                unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
                return LRESULT(0);
            }
            _ => {}
        }
    }

    // SAFETY: Standard fallback window procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn format_tooltip(status: &TrayStatus) -> String {
    match status {
        TrayStatus::Watching {
            mode: ActionMode::Pause,
        } => "pause-on-mic (Pause)".to_owned(),
        TrayStatus::Watching {
            mode: ActionMode::Duck,
        } => "pause-on-mic (Duck)".to_owned(),
        TrayStatus::MicActiveNoMedia { mic_app } => {
            format!("pause-on-mic: Mic active ({mic_app})")
        }
        TrayStatus::Paused { count, mic_app } => {
            if *count == 1 {
                format!("pause-on-mic: Paused 1 media ({mic_app})")
            } else {
                format!("pause-on-mic: Paused {count} media ({mic_app})")
            }
        }
        TrayStatus::Ducked { count, mic_app } => {
            if *count == 1 {
                format!("pause-on-mic: Ducked 1 media ({mic_app})")
            } else {
                format!("pause-on-mic: Ducked {count} media ({mic_app})")
            }
        }
        TrayStatus::Disabled => "pause-on-mic (Disabled)".to_owned(),
        TrayStatus::Unavailable => "pause-on-mic (Audio unavailable)".to_owned(),
    }
}

fn write_wide_buf(dst: &mut [u16], text: &str) {
    dst.fill(0);
    if dst.is_empty() {
        return;
    }
    let limit = dst.len() - 1;
    for (slot, unit) in dst[..limit].iter_mut().zip(text.encode_utf16()) {
        *slot = unit;
    }
}

fn system_uses_light_taskbar() -> bool {
    read_reg_dword(HKEY_CURRENT_USER, PERSONALIZE_KEY, "SystemUsesLightTheme") == Some(1)
}

/// Task Manager's Startup disable writes a `StartupApproved\Run` binary value whose first byte is odd.
fn startup_disabled_by_override(bytes: Option<&[u8]>) -> bool {
    bytes
        .and_then(|b| b.first())
        .is_some_and(|state| state % 2 == 1)
}

fn startup_command() -> Result<String> {
    let exe = std::env::current_exe().map_err(windows::core::Error::from)?;
    Ok(format!("\"{}\"", exe.display()))
}

fn is_startup_enabled() -> bool {
    read_reg_string(HKEY_CURRENT_USER, RUN_KEY_PATH, RUN_VALUE_NAME).is_some()
        && !startup_disabled_by_override(
            read_reg_binary(HKEY_CURRENT_USER, STARTUP_APPROVED_PATH, RUN_VALUE_NAME).as_deref(),
        )
}

fn set_startup_enabled(enable: bool) -> Result<()> {
    if enable {
        let quoted = startup_command()?;
        write_reg_string(HKEY_CURRENT_USER, RUN_KEY_PATH, RUN_VALUE_NAME, &quoted)?;
        // Clear any Task Manager StartupApproved disable override so re-enabling actually takes effect.
        delete_reg_value(HKEY_CURRENT_USER, STARTUP_APPROVED_PATH, RUN_VALUE_NAME);
    } else {
        delete_reg_value(HKEY_CURRENT_USER, RUN_KEY_PATH, RUN_VALUE_NAME);
        delete_reg_value(HKEY_CURRENT_USER, STARTUP_APPROVED_PATH, RUN_VALUE_NAME);
    }
    Ok(())
}

/// Renders a crisp anti-aliased BGRA tray icon directly at the requested DPI icon size.
fn create_tray_icon(
    size: i32,
    fg: [u8; 3],
    accent_dot: Option<[u8; 3]>,
    strikethrough: bool,
) -> Result<OwnedIcon> {
    let size = size.clamp(16, 64);
    let size_usize = size as usize;
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or(0),
            biWidth: size,
            biHeight: -size, // Top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits_ptr: *mut core::ffi::c_void = ptr::null_mut();
    // SAFETY: Creating a `size`x`size` 32-bpp top-down DIB section; `bits_ptr` receives pixel storage.
    let color_bmp: HBITMAP =
        unsafe { CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)? };
    if bits_ptr.is_null() {
        // SAFETY: Releasing GDI bitmap on failure.
        let _ = unsafe { DeleteObject(HGDIOBJ(color_bmp.0)) };
        return Err(windows::core::Error::from_thread());
    }

    // SAFETY: `CreateDIBSection` allocated `size * size * 4` writable BGRA bytes.
    let pixels = unsafe {
        std::slice::from_raw_parts_mut(bits_ptr.cast::<u8>(), size_usize * size_usize * 4)
    };
    render_glyph_bgra(pixels, size_usize, fg, accent_dot, strikethrough);

    // 1-bpp `CreateBitmap` scanlines must be padded to a 16-bit (2-byte) boundary (e.g. 20px/28px DPI).
    let mask_stride = size_usize.div_ceil(16) * 2;
    let mask_bytes = vec![0u8; mask_stride * size_usize];
    // SAFETY: Valid 1-bpp `size`x`size` mask buffer with WORD-aligned scanlines.
    let mask_bmp: HBITMAP =
        unsafe { CreateBitmap(size, size, 1, 1, Some(mask_bytes.as_ptr().cast())) };

    let icon_info = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };
    // SAFETY: `CreateIconIndirect` copies both bitmaps into the new `HICON`.
    let icon = unsafe { CreateIconIndirect(&icon_info) };

    // SAFETY: Always free temporary GDI bitmaps after `CreateIconIndirect`.
    unsafe {
        let _ = DeleteObject(HGDIOBJ(color_bmp.0));
        let _ = DeleteObject(HGDIOBJ(mask_bmp.0));
    }

    icon.map(OwnedIcon)
}

/// Draws the Quiet Wave (`· || ·`) glyph scaled cleanly to any square DPI size from a 32x32 design
/// grid (y=4..28). Outer wave ticks glow terracotta while a mic is active; disabled adds a diagonal slash.
fn render_glyph_bgra(
    buf: &mut [u8],
    size: usize,
    fg: [u8; 3],
    tick_accent: Option<[u8; 3]>,
    strikethrough: bool,
) {
    let pause_bars = [
        (12.0_f32, 6.65_f32, 25.35_f32, 2.65_f32),
        (20.0_f32, 6.65_f32, 25.35_f32, 2.65_f32),
    ];
    let wave_ticks = [
        (4.25_f32, 13.75_f32, 18.25_f32, 2.25_f32),
        (27.75_f32, 13.75_f32, 18.25_f32, 2.25_f32),
    ];

    let tick_color = tick_accent.unwrap_or(fg);
    let tick_opacity = if tick_accent.is_some() {
        1.0_f32
    } else if strikethrough {
        0.72_f32
    } else {
        0.55_f32
    };

    let scale = 32.0 / (size.max(1) as f32);
    // Use exact half-pixel SDF coverage (`0.5 - d / scale`) so small DPI icons (16px/20px)
    // keep crisp separation between the two pause bars instead of blooming inward.
    let aa = 0.5 * scale;
    let halo_width = 1.4 * scale;

    for y in 0..size {
        for x in 0..size {
            let px = (x as f32 + 0.5) * scale;
            let py = (y as f32 + 0.5) * scale;

            let mut bar_a = 0.0_f32;
            for (cx, y0, y1, r) in pause_bars {
                let d = sdf_capsule(px, py, cx, y0, cx, y1, r);
                bar_a = bar_a.max(((aa - d) / scale).clamp(0.0, 1.0));
            }

            let mut tick_a = 0.0_f32;
            for (cx, y0, y1, r) in wave_ticks {
                let d = sdf_capsule(px, py, cx, y0, cx, y1, r);
                tick_a = tick_a.max(((aa - d) / scale).clamp(0.0, 1.0));
            }
            tick_a *= tick_opacity;

            let (mut alpha, mut color) = if bar_a >= tick_a {
                (bar_a, fg)
            } else {
                (tick_a, tick_color)
            };

            if strikethrough {
                let d_slash = sdf_capsule(px, py, 3.5, 28.5, 28.5, 3.5, 1.85);
                // Knock out a thin halo behind the slash so it reads crisply at 16px scale.
                let halo = ((halo_width - d_slash) / scale).clamp(0.0, 1.0);
                if halo > 0.0 {
                    alpha *= 1.0 - halo;
                }
                let slash_a = ((aa - d_slash) / scale).clamp(0.0, 1.0);
                if slash_a > alpha {
                    alpha = slash_a;
                    color = fg;
                }
            }

            let idx = (y * size + x) * 4;
            let a = (alpha * 255.0).round().clamp(0.0, 255.0) as u8;
            let premul = |c: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
            buf[idx] = premul(color[2]);
            buf[idx + 1] = premul(color[1]);
            buf[idx + 2] = premul(color[0]);
            buf[idx + 3] = a;
        }
    }
}

fn sdf_capsule(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32, radius: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 0.0 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (pax - bax * h).hypot(pay - bay * h) - radius
}

#[cfg(test)]
mod tests {
    use super::{render_glyph_bgra, startup_disabled_by_override};

    #[test]
    fn task_manager_startup_override_uses_odd_first_byte() {
        assert!(startup_disabled_by_override(Some(&[3, 0, 0, 0])));
        assert!(!startup_disabled_by_override(Some(&[2, 0, 0, 0])));
        assert!(!startup_disabled_by_override(None));
    }

    #[test]
    fn quiet_wave_tray_glyph_renders_all_states() {
        let fg = [242, 244, 248];
        let accent = [229, 122, 84];
        let mut watching = vec![0u8; 32 * 32 * 4];
        let mut active = vec![0u8; 32 * 32 * 4];
        let mut disabled = vec![0u8; 32 * 32 * 4];

        render_glyph_bgra(&mut watching, 32, fg, None, false);
        render_glyph_bgra(&mut active, 32, fg, Some(accent), false);
        render_glyph_bgra(&mut disabled, 32, [135, 140, 150], None, true);

        // Center of left pause bar (12, 16) is opaque foreground in watching and active.
        let bar_px = &watching[(16 * 32 + 12) * 4..][..4];
        assert_eq!(bar_px[3], 255);
        assert_eq!(bar_px[2], fg[0]);

        // Center of left outer tick (4, 16) lights up terracotta in active state.
        let tick_watch = &watching[(16 * 32 + 4) * 4..][..4];
        let tick_active = &active[(16 * 32 + 4) * 4..][..4];
        assert!(tick_watch[3] > 100 && tick_watch[3] < 180);
        assert_eq!(tick_active[3], 255);
        assert_eq!([tick_active[2], tick_active[1], tick_active[0]], accent);

        // Diagonal slash hits exact center gap (16, 16) in disabled state, unlike watching.
        assert_eq!(watching[(16 * 32 + 16) * 4 + 3], 0);
        assert_eq!(disabled[(16 * 32 + 16) * 4 + 3], 255);
    }

    #[test]
    fn quiet_wave_tray_glyph_scales_cleanly_across_dpi_sizes() {
        let fg = [242, 244, 248];
        let accent = [229, 122, 84];
        for size in [16usize, 20, 24, 28, 32, 48] {
            let mut active = vec![0u8; size * size * 4];
            render_glyph_bgra(&mut active, size, fg, Some(accent), false);
            // Left pause bar at x=37.5%, y=50% should stay opaque across all DPI scales.
            let bx = (size * 3) / 8;
            let by = size / 2;
            let bar_a = active[(by * size + bx) * 4 + 3];
            assert!(
                bar_a >= 240,
                "expected opaque bar at size={size}, got {bar_a}"
            );
            // Center gap stays clearly open (<= 35% edge AA at 16px, fully transparent at >= 24px).
            let gap_a = active[(by * size + size / 2) * 4 + 3];
            if size >= 24 {
                assert_eq!(gap_a, 0, "expected transparent center gap at size={size}");
            } else {
                assert!(
                    gap_a < 95,
                    "expected open center gap at size={size}, got alpha={gap_a}"
                );
            }
        }
    }
}
