#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    ToggleVisible,
    Show,
    Exit,
}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Arc, Mutex};

    use eframe::egui;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, POINT,
        WPARAM,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
        MOD_SHIFT, VK_A, VK_F12, VK_SPACE,
    };
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
        NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW, LoadIconW, PostMessageW,
        PostQuitMessage, RegisterClassW, SetForegroundWindow, TrackPopupMenu, TranslateMessage,
        CW_USEDEFAULT, IDI_APPLICATION, MF_SEPARATOR, MF_STRING, MSG, TPM_BOTTOMALIGN,
        TPM_LEFTALIGN, TPM_RETURNCMD, WM_CLOSE, WM_DESTROY, WM_HOTKEY, WM_LBUTTONDBLCLK,
        WM_LBUTTONUP, WM_RBUTTONUP, WM_USER, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    };

    use super::TrayEvent;
    use crate::config::HotkeyChoice;
    use crate::shell::to_wide;

    const TRAY_CLASS_NAME: &str = "AnythingTrayWindowClass";
    const WM_TRAY_ICON: u32 = WM_USER + 42;
    const WM_APP_SHOW_EXISTING: u32 = WM_USER + 43;
    const WM_APP_REBIND_HOTKEY: u32 = WM_USER + 44;
    const HOTKEY_TOGGLE_ID: i32 = 1;
    const CMD_SHOW: usize = 1001;
    const CMD_EXIT: usize = 1002;

    struct SharedState {
        tx: Sender<TrayEvent>,
        ctx: egui::Context,
        hotkey_ok: Arc<AtomicBool>,
    }

    static SHARED: Mutex<Option<Arc<SharedState>>> = Mutex::new(None);

/// Holds the Windows single-instance named mutex for `anything-ui`.
pub struct SingleInstanceGuard(HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Acquires the single-instance mutex. If another instance is already running,
/// signals its tray host window to show/focus and returns `None`.
pub fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    let name = to_wide("Local\\AnythingDesktopSingleInstance");
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }.ok()?;
    let err = unsafe { GetLastError() };
    if err == ERROR_ALREADY_EXISTS {
        let cls = to_wide(TRAY_CLASS_NAME);
        if let Ok(existing) = unsafe { FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null()) } {
            if !existing.0.is_null() {
                unsafe {
                    let _ = PostMessageW(
                        Some(existing),
                        WM_APP_SHOW_EXISTING,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        }
        unsafe {
            let _ = CloseHandle(handle);
        }
        return None;
    }
    Some(SingleInstanceGuard(handle))
}

fn hotkey_to_win32(choice: HotkeyChoice) -> (HOT_KEY_MODIFIERS, u32) {
    match choice {
        HotkeyChoice::AltSpace => (MOD_ALT | MOD_NOREPEAT, VK_SPACE.0 as u32),
        HotkeyChoice::CtrlSpace => (MOD_CONTROL | MOD_NOREPEAT, VK_SPACE.0 as u32),
        HotkeyChoice::CtrlShiftSpace => (MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT, VK_SPACE.0 as u32),
        HotkeyChoice::CtrlAltA => (MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, VK_A.0 as u32),
        HotkeyChoice::F12 => (MOD_NOREPEAT, VK_F12.0 as u32),
    }
}

fn hotkey_from_lparam(val: usize) -> HotkeyChoice {
    match val {
        1 => HotkeyChoice::CtrlSpace,
        2 => HotkeyChoice::CtrlShiftSpace,
        3 => HotkeyChoice::CtrlAltA,
        4 => HotkeyChoice::F12,
        _ => HotkeyChoice::AltSpace,
    }
}

fn hotkey_to_lparam(choice: HotkeyChoice) -> usize {
    match choice {
        HotkeyChoice::AltSpace => 0,
        HotkeyChoice::CtrlSpace => 1,
        HotkeyChoice::CtrlShiftSpace => 2,
        HotkeyChoice::CtrlAltA => 3,
        HotkeyChoice::F12 => 4,
    }
}

pub struct TrayHost {
    rx: Receiver<TrayEvent>,
    hwnd_raw: usize,
    hotkey_ok: Arc<AtomicBool>,
}

impl TrayHost {
    pub fn spawn(ctx: egui::Context, initial_hotkey: HotkeyChoice) -> Self {
        let (tx, rx) = mpsc::channel();
        let hotkey_ok = Arc::new(AtomicBool::new(false));
        *SHARED.lock().unwrap() = Some(Arc::new(SharedState {
            tx,
            ctx,
            hotkey_ok: Arc::clone(&hotkey_ok),
        }));

        let (hwnd_tx, hwnd_rx) = mpsc::channel::<usize>();
        let hk_flag = Arc::clone(&hotkey_ok);

        std::thread::Builder::new()
            .name("anything-tray-hotkey".into())
            .spawn(move || unsafe {
                let hinst = GetModuleHandleW(None).unwrap_or_default();
                let class_name = to_wide(TRAY_CLASS_NAME);
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(tray_wnd_proc),
                    hInstance: hinst.into(),
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);

                let win_title = to_wide("AnythingTrayHost");
                let hwnd = CreateWindowExW(
                    Default::default(),
                    PCWSTR(class_name.as_ptr()),
                    PCWSTR(win_title.as_ptr()),
                    WS_OVERLAPPEDWINDOW,
                    CW_USEDEFAULT,
                    CW_USEDEFAULT,
                    0,
                    0,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                )
                .unwrap_or_default();

                let _ = hwnd_tx.send(hwnd.0 as usize);
                if hwnd.0.is_null() {
                    return;
                }

                let (mods, vk) = hotkey_to_win32(initial_hotkey);
                let reg_ok = RegisterHotKey(Some(hwnd), HOTKEY_TOGGLE_ID, mods, vk).is_ok();
                hk_flag.store(reg_ok, Ordering::SeqCst);

                let mut nid = build_nid(hwnd, initial_hotkey);
                let _ = Shell_NotifyIconW(NIM_ADD, &nid);

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    if msg.message == WM_APP_REBIND_HOTKEY {
                        let choice = hotkey_from_lparam(msg.lParam.0 as usize);
                        nid = build_nid(hwnd, choice);
                        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                let _ = UnregisterHotKey(Some(hwnd), HOTKEY_TOGGLE_ID);
            })
            .expect("spawn tray/hotkey thread");

        let hwnd_raw = hwnd_rx.recv().unwrap_or(0);
        Self {
            rx,
            hwnd_raw,
            hotkey_ok,
        }
    }

    pub fn is_hotkey_registered(&self) -> bool {
        self.hotkey_ok.load(Ordering::Relaxed)
    }

    pub fn rebind_hotkey(&self, choice: HotkeyChoice) {
        if self.hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.hwnd_raw as *mut _)),
                    WM_APP_REBIND_HOTKEY,
                    WPARAM(0),
                    LPARAM(hotkey_to_lparam(choice) as isize),
                );
            }
        }
    }

    pub fn poll_events(&self) -> Vec<TrayEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

unsafe fn build_nid(hwnd: HWND, hotkey: HotkeyChoice) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY_ICON,
        hIcon: unsafe { LoadIconW(None, IDI_APPLICATION) }.unwrap_or_default(),
        ..Default::default()
    };
    let tip = format!("Anything ({})", hotkey.label());
    for (i, ch) in tip.encode_utf16().take(127).enumerate() {
        nid.szTip[i] = ch;
    }
    nid
}

impl Drop for TrayHost {
    fn drop(&mut self) {
        if self.hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.hwnd_raw as *mut _)),
                    WM_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_HOTKEY if wparam.0 as i32 == HOTKEY_TOGGLE_ID => {
            emit_event(TrayEvent::ToggleVisible);
            LRESULT(0)
        }
        WM_APP_SHOW_EXISTING => {
            emit_event(TrayEvent::Show);
            LRESULT(0)
        }
        WM_APP_REBIND_HOTKEY => {
            let choice = hotkey_from_lparam(lparam.0 as usize);
            let (mods, vk) = hotkey_to_win32(choice);
            unsafe {
                let _ = UnregisterHotKey(Some(hwnd), HOTKEY_TOGGLE_ID);
                let ok = RegisterHotKey(Some(hwnd), HOTKEY_TOGGLE_ID, mods, vk).is_ok();
                if let Ok(guard) = SHARED.lock() {
                    if let Some(shared) = guard.as_ref() {
                        shared.hotkey_ok.store(ok, Ordering::SeqCst);
                        shared.ctx.request_repaint();
                    }
                }
            }
            LRESULT(0)
        }
        WM_TRAY_ICON => {
            let code = lparam.0 as u32;
            if code == WM_LBUTTONUP || code == WM_LBUTTONDBLCLK {
                emit_event(TrayEvent::Show);
            } else if code == WM_RBUTTONUP {
                unsafe {
                    show_tray_menu(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn emit_event(ev: TrayEvent) {
    if let Ok(guard) = SHARED.lock() {
        if let Some(shared) = guard.as_ref() {
            let _ = shared.tx.send(ev);
            shared.ctx.request_repaint();
        }
    }
}

unsafe fn show_tray_menu(hwnd: HWND) {
    let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };
    let show_lbl = to_wide("打开 Anything");
    let exit_lbl = to_wide("退出");
    unsafe {
        let _ = AppendMenuW(menu, MF_STRING, CMD_SHOW, PCWSTR(show_lbl.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_EXIT, PCWSTR(exit_lbl.as_ptr()));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);

        if cmd.0 as usize == CMD_SHOW {
            emit_event(TrayEvent::Show);
        } else if cmd.0 as usize == CMD_EXIT {
            emit_event(TrayEvent::Exit);
        }
    }
}
} // mod imp

#[cfg(not(windows))]
mod imp {
    use eframe::egui;

    use super::TrayEvent;
    use crate::config::HotkeyChoice;

    pub struct SingleInstanceGuard;

    pub fn acquire_single_instance() -> Option<SingleInstanceGuard> {
        Some(SingleInstanceGuard)
    }

    pub struct TrayHost;

    impl TrayHost {
        pub fn spawn(_ctx: egui::Context, _initial_hotkey: HotkeyChoice) -> Self {
            Self
        }

        pub fn is_hotkey_registered(&self) -> bool {
            false
        }

        pub fn rebind_hotkey(&self, _choice: HotkeyChoice) {}

        pub fn poll_events(&self) -> Vec<TrayEvent> {
            Vec::new()
        }
    }
}

#[allow(unused_imports)]
pub use imp::{acquire_single_instance, SingleInstanceGuard, TrayHost};
