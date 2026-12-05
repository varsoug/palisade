//! Windows system tray via `Shell_NotifyIconW`.
//!
//! `ksni` is D-Bus-only, so on Windows the tray is implemented directly with
//! Win32: a hidden message window receives `WM_TRAYICON` callbacks and owns
//! the `NOTIFYICONDATA`. Menu actions are pushed into a shared queue that the
//! CPUI app drains each frame; a [`cpui::Waker`] slot makes sure a click
//! schedules a frame even while the window is idle.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use super::{TrayAction, TrayState, WakeSlot};

const WM_APP: u32 = 0x8000;
const WM_TRAYICON: u32 = WM_APP + 1;
/// Wakes the tray thread's message loop so queued Commands are processed;
/// GetMessageW would otherwise sleep until the next real window message.
const WM_TRAY_WAKE: u32 = WM_APP + 2;
const WM_QUIT_MESSAGE: u32 = 0x0012;
const NIF_ICON: u32 = 0x0002;
const NIF_MESSAGE: u32 = 0x0001;
const NIF_TIP: u32 = 0x0004;
const NIM_ADD: u32 = 0x0000;
const NIM_MODIFY: u32 = 0x0001;
const NIM_DELETE: u32 = 0x0002;
const IMAGE_ICON: u32 = 1;
const LR_DEFAULTSIZE: u32 = 0x00000040;
const MFT_STRING: u32 = 0x0000;
const MFS_ENABLED: u32 = 0x0000;
const TPM_LEFTALIGN: u32 = 0x0000;
const TPM_RETURNCMD: u32 = 0x0100;
const ID_SHOW: u32 = 1;
const ID_TOGGLE: u32 = 2;
const ID_QUIT: u32 = 3;
const GWLP_USERDATA: i32 = -21;
const WM_SETTINGCHANGE: u32 = 0x001A;
const WM_THEMECHANGED: u32 = 0x031A;
const WM_TRAY_THEME: u32 = WM_APP + 3;
/// Posted by `activate_running` when a second instance asks the running
/// one to come forward.
const WM_TRAY_SHOW: u32 = WM_APP + 4;
const HKEY_CURRENT_USER: isize = 0x80000001;
const RRF_RT_REG_DWORD: u32 = 0x00000010;

#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
struct Msg {
    hwnd: isize,
    message: u32,
    w_param: isize,
    l_param: isize,
    time: u32,
    pt: Point,
}

#[repr(C)]
struct WndClassW {
    style: u32,
    lpfn_wnd_proc: isize,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: isize,
    h_icon: isize,
    h_cursor: isize,
    hbr_background: isize,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
}

#[repr(C)]
struct NotifIconData {
    cb_size: u32,
    hwnd: isize,
    u_id: u32,
    u_flags: u32,
    u_callback_message: u32,
    h_icon: isize,
    sz_tip: [u16; 128],
}

extern "system" {
    fn LoadIconW(h_instance: isize, lp_icon_name: *const u16) -> isize;
    fn LoadImageW(
        h_inst: isize,
        name: *const u16,
        r#type: u32,
        cx: i32,
        cy: i32,
        load: u32,
    ) -> isize;
    fn GetModuleHandleW(name: *const u16) -> isize;
    fn Shell_NotifyIconW(dw_message: u32, lp_data: *mut NotifIconData) -> i32;
    fn RegisterClassW(lp_wnd_class: *const WndClassW) -> u16;
    fn CreateWindowExW(
        dw_ex_style: u32,
        lp_class_name: *const u16,
        lp_window_name: *const u16,
        dw_style: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        parent: isize,
        menu: isize,
        inst: isize,
        param: *const std::ffi::c_void,
    ) -> isize;
    fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
    fn SetWindowLongPtrW(hwnd: isize, index: i32, value: isize) -> isize;
    fn DefWindowProcW(hwnd: isize, msg: u32, w: isize, l: isize) -> isize;
    fn GetMessageW(msg: *mut Msg, hwnd: isize, min: u32, max: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn PostThreadMessageW(thread_id: u32, msg: u32, w: isize, l: isize) -> i32;
    fn PostMessageW(hwnd: isize, msg: u32, w: isize, l: isize) -> i32;
    fn GetCursorPos(pt: *mut Point) -> i32;
    fn SetForegroundWindow(hwnd: isize) -> i32;
    fn CreatePopupMenu() -> isize;
    fn AppendMenuW(menu: isize, flags: u32, id: usize, text: *const u16) -> i32;
    fn TrackPopupMenu(
        menu: isize,
        flags: u32,
        x: i32,
        y: i32,
        reserved: i32,
        hwnd: isize,
        rect: *const std::ffi::c_void,
    ) -> i32;
    fn DestroyMenu(menu: isize) -> i32;
    fn DestroyWindow(hwnd: isize) -> i32;
    fn FindWindowW(class_name: *const u16, window_name: *const u16) -> isize;
    fn GetCurrentThreadId() -> u32;
    fn IsWindowVisible(hwnd: isize) -> i32;
    fn ShowWindow(hwnd: isize, cmd: i32) -> i32;
    fn RegGetValueW(
        hkey: isize,
        lp_sub_key: *const u16,
        lp_value: *const u16,
        dw_flags: u32,
        pdw_type: *mut u32,
        pv_data: *mut std::ffi::c_void,
        pcb_data: *mut u32,
    ) -> i32;
}

/// Tray actions are handled on the UI thread, which only draws frames while
/// the window is visible: a Win32-hidden window gets no WM_PAINT, so winit
/// never emits RedrawRequested and queued actions would sit forever. Unhide
/// the main window before queueing so the action is actually processed.
fn ensure_window_visible() {
    const SW_SHOW: i32 = 5;
    if let Some(hwnd) = crate::bridge::main_hwnd() {
        unsafe {
            if IsWindowVisible(hwnd) == 0 {
                ShowWindow(hwnd, SW_SHOW);
            }
        }
    }
}

fn push_action(ctx: &TrayContext, action: TrayAction) {
    ensure_window_visible();
    ctx.actions.lock().unwrap().push(action);
    if let Some(w) = ctx.wake.lock().unwrap().as_ref() {
        w.wake();
    }
}

/// Whether the taskbar is dark: `AppsUseLightTheme` under the Personalize
/// key (1 = light, 0 = dark). This is the SYSTEM theme — deliberately
/// independent of the app's own theme setting, because the tray glyph must
/// contrast with the taskbar, not with our window.
unsafe fn system_dark_theme() -> bool {
    let subkey = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
    let value = wide("AppsUseLightTheme");
    let mut data: u32 = 1;
    let mut size = std::mem::size_of::<u32>() as u32;
    let r = RegGetValueW(
        HKEY_CURRENT_USER,
        subkey.as_ptr(),
        value.as_ptr(),
        RRF_RT_REG_DWORD,
        ptr::null_mut(),
        &mut data as *mut u32 as *mut std::ffi::c_void,
        &mut size,
    );
    r == 0 && data == 0
}

/// `lParam` of `WM_SETTINGCHANGE` points at a null-terminated UTF-16 string;
/// true when it equals `s` (e.g. "ImmersiveColorSet").
unsafe fn l_param_is(l_param: isize, s: &str) -> bool {
    if l_param == 0 {
        return false;
    }
    let needle = wide(s);
    let p = l_param as *const u16;
    for (i, &c) in needle.iter().enumerate() {
        if *p.add(i) != c {
            return false;
        }
    }
    true
}

/// Load one of the solar tray glyphs embedded via `icons.rc`. `dark` selects
/// the glyph drawn for a dark taskbar (light strokes), `connected` the
/// shield-check variant. Falls back to the generic application icon.
unsafe fn tray_icon(h_inst: isize, connected: bool, dark: bool) -> isize {
    let name = match (connected, dark) {
        (true, true) => "IDI_TRAY_CONNECTED_DARK",
        (true, false) => "IDI_TRAY_CONNECTED_LIGHT",
        (false, true) => "IDI_TRAY_IDLE_DARK",
        (false, false) => "IDI_TRAY_IDLE_LIGHT",
    };
    let name = wide(name);
    let icon = LoadImageW(h_inst, name.as_ptr(), IMAGE_ICON, 0, 0, LR_DEFAULTSIZE);
    if icon != 0 {
        icon
    } else {
        LoadIconW(0, 32512u64 as *const u16) // IDI_APPLICATION
    }
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

struct TrayContext {
    actions: Arc<Mutex<Vec<TrayAction>>>,
    wake: WakeSlot,
    toggle_label: String,
    tip: String,
    connected: bool,
    busy: bool,
    has_portals: bool,
}

unsafe extern "system" fn wnd_proc(hwnd: isize, msg: u32, w: isize, l: isize) -> isize {
    if msg == WM_TRAY_SHOW {
        if let Some(ctx) = (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayContext).as_mut() {
            push_action(ctx, TrayAction::ShowWindow);
        }
        return 0;
    }
    // Theme-change notifications: Windows broadcasts WM_THEMECHANGED and
    // WM_SETTINGCHANGE("ImmersiveColorSet") to top-level windows when the
    // system dark/light mode flips — the same messages Chromium, Firefox
    // and VS Code listen to. Repost as our own message so the icon update
    // happens in the thread that owns the NOTIFYICONDATA.
    if msg == WM_THEMECHANGED || (msg == WM_SETTINGCHANGE && l_param_is(l, "ImmersiveColorSet")) {
        PostMessageW(hwnd, WM_TRAY_THEME, 0, 0);
        return 0;
    }
    // WM_POWERBROADCAST: the system resumed from sleep/hibernate. The tunnel
    // almost certainly died while the machine was off, so ask the UI to
    // reconnect. wParam is the PBT_* event code.
    if msg == 0x0218 && matches!(w as u32, 0x07 | 0x12) {
        // PBT_APMRESUMESUSPEND | PBT_APMRESUMEAUTOMATIC
        if let Some(ctx) = (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayContext).as_mut() {
            tracing::info!("tray: system resume (PBT {w:#x}), scheduling reconnect check");
            push_action(ctx, TrayAction::SystemResume);
        }
        return 0;
    }
    if msg == WM_TRAYICON {
        let event = (l & 0xffff) as u32;
        let ctx = &mut *(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayContext);
        match event {
            // WM_LBUTTONUP: toggle the window (standard single-click tray
            // behaviour). WM_LBUTTONDBLCLK is ignored: the UP of the first
            // click already toggled, and toggling again would cancel out.
            0x0202 => {
                push_action(ctx, TrayAction::ToggleWindow);
            }
            // WM_MBUTTONUP: toggle the tunnel without opening the window.
            0x0207 => {
                if ctx.has_portals {
                    push_action(
                        ctx,
                        if ctx.connected || ctx.busy {
                            TrayAction::Disconnect
                        } else {
                            TrayAction::Connect
                        },
                    );
                }
            }
            // WM_RBUTTONUP: context menu. The owner window must be in the
            // foreground or Windows dismisses the popup immediately; the
            // trailing WM_NULL lets the menu receive its close message
            // before the next click.
            0x0205 => {
                let mut pt = Point { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                // Without this the menu does not take activation and stays
                // open when the user clicks elsewhere.
                let fg = SetForegroundWindow(hwnd);
                tracing::info!(
                    "tray: rbuttonup at {},{} SetForegroundWindow={fg}",
                    pt.x,
                    pt.y
                );
                let menu = CreatePopupMenu();
                let show = wide("Show RustyConnect");
                let toggle = wide(&ctx.toggle_label);
                let quit = wide("Quit");
                AppendMenuW(
                    menu,
                    MFT_STRING | MFS_ENABLED,
                    ID_SHOW as usize,
                    show.as_ptr(),
                );
                if ctx.has_portals {
                    AppendMenuW(
                        menu,
                        MFT_STRING | MFS_ENABLED,
                        ID_TOGGLE as usize,
                        toggle.as_ptr(),
                    );
                }
                AppendMenuW(
                    menu,
                    MFT_STRING | MFS_ENABLED,
                    ID_QUIT as usize,
                    quit.as_ptr(),
                );
                let picked = TrackPopupMenu(
                    menu,
                    TPM_LEFTALIGN | TPM_RETURNCMD,
                    pt.x,
                    pt.y,
                    0,
                    hwnd,
                    ptr::null(),
                );
                tracing::info!("tray: TrackPopupMenu -> {picked}");
                DestroyMenu(menu);
                PostMessageW(hwnd, 0x0050, 0, 0); // WM_NULL
                match picked as u32 {
                    ID_SHOW => {
                        push_action(ctx, TrayAction::ShowWindow);
                    }
                    ID_TOGGLE => {
                        push_action(
                            ctx,
                            if ctx.connected || ctx.busy {
                                TrayAction::Disconnect
                            } else {
                                TrayAction::Connect
                            },
                        );
                    }
                    ID_QUIT => {
                        push_action(ctx, TrayAction::Quit);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        return 0;
    }
    DefWindowProcW(hwnd, msg, w, l)
}

enum Command {
    Update {
        state: TrayState,
        connected: bool,
        busy: bool,
        has_portals: bool,
    },
    Quit,
}

/// Handle to the running tray icon. Dropping it removes the icon and joins
/// the tray thread.
pub struct TrayHandle {
    hwnd: isize,
    last_state: Mutex<Option<TrayState>>,
    thread_id: u32,
    tx: Sender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl TrayHandle {
    /// Start the tray thread and register the icon. Returns None when the
    /// hidden window or `Shell_NotifyIconW` fails.
    pub fn start(actions: Arc<Mutex<Vec<TrayAction>>>, wake: WakeSlot) -> Option<Self> {
        let (tx, rx): (Sender<Command>, Receiver<Command>) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel::<(isize, u32)>();

        let actions_t = Arc::clone(&actions);
        let wake_t = Arc::clone(&wake);
        let thread = thread::spawn(move || {
            Self::tray_thread(rx, actions_t, wake_t, ready_tx);
        });
        let (hwnd, thread_id) = ready_rx.recv().ok()?;
        if hwnd == 0 {
            return None;
        }

        Some(Self {
            hwnd,
            last_state: Mutex::new(None),
            thread_id,
            tx,
            thread: Some(thread),
        })
    }

    fn tray_thread(
        rx: Receiver<Command>,
        actions: Arc<Mutex<Vec<TrayAction>>>,
        wake: WakeSlot,
        ready: Sender<(isize, u32)>,
    ) {
        unsafe {
            let tid = GetCurrentThreadId();
            let class_name = wide("RustyConnectTrayClass");
            let cls_result = RegisterClassW(&WndClassW {
                style: 0,
                lpfn_wnd_proc: wnd_proc as *const () as isize,
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance: 0,
                h_icon: 0,
                h_cursor: 0,
                hbr_background: 0,
                lpsz_menu_name: ptr::null(),
                lpsz_class_name: class_name.as_ptr(),
            });
            tracing::info!("tray: RegisterClassW={cls_result}");

            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                wide("RustyConnect Tray").as_ptr(),
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                ptr::null(),
            );
            tracing::info!("tray: CreateWindowExW hwnd={hwnd}");
            if hwnd == 0 {
                let _ = ready.send((0, 0));
                return;
            }
            let _ = ready.send((hwnd, tid));

            let ctx = Box::into_raw(Box::new(TrayContext {
                actions: Arc::clone(&actions),
                wake,
                toggle_label: "Connect".into(),
                tip: "RustyConnect".into(),
                connected: false,
                busy: false,
                has_portals: false,
            }));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx as isize);

            // Solar tray glyphs from icons.rc; the taskbar theme (system,
            // not the app theme) picks the light/dark variant, refreshed by
            // the WM_TIMER poll below and by every Command::Update.
            let h_inst = GetModuleHandleW(ptr::null());
            let mut sys_dark = system_dark_theme();
            let icon = tray_icon(h_inst, false, sys_dark);
            let mut nid = NotifIconData {
                cb_size: std::mem::size_of::<NotifIconData>() as u32,
                hwnd,
                u_id: 1,
                u_flags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
                u_callback_message: WM_TRAYICON,
                h_icon: icon,
                sz_tip: [0; 128],
            };
            let tip = wide("RustyConnect");
            for (i, c) in tip.iter().enumerate().take(127) {
                nid.sz_tip[i] = *c;
            }
            let add = Shell_NotifyIconW(NIM_ADD, &mut nid);
            tracing::info!("tray: Shell_NotifyIconW(NIM_ADD)={add} h_icon={icon}");

            let mut msg = Msg {
                hwnd: 0,
                message: 0,
                w_param: 0,
                l_param: 0,
                time: 0,
                pt: Point { x: 0, y: 0 },
            };
            let mut quit = false;
            while !quit {
                // Pump posted custom messages first.
                while let Ok(cmd) = rx.try_recv() {
                    match cmd {
                        Command::Update {
                            state,
                            connected,
                            busy,
                            has_portals,
                        } => {
                            let c = &mut *ctx;
                            c.connected = connected;
                            c.busy = busy;
                            c.has_portals = has_portals;
                            c.toggle_label = if connected || busy {
                                "Disconnect".into()
                            } else {
                                "Connect".into()
                            };
                            c.tip = format!("RustyConnect - {}", state.label);
                            let tip = wide(&c.tip);
                            for (i, ch) in tip.iter().enumerate().take(127) {
                                nid.sz_tip[i] = *ch;
                            }
                            nid.h_icon = tray_icon(h_inst, connected, sys_dark);
                            Shell_NotifyIconW(NIM_MODIFY, &mut nid);
                        }
                        Command::Quit => quit = true,
                    }
                }
                if quit {
                    break;
                }
                if GetMessageW(&mut msg, 0, 0, 0) <= 0 {
                    break;
                }
                if msg.message == WM_TRAY_WAKE {
                    continue;
                }
                if msg.message == WM_TRAY_THEME {
                    let dark = system_dark_theme();
                    if dark != sys_dark {
                        sys_dark = dark;
                        nid.h_icon = tray_icon(h_inst, (*ctx).connected, sys_dark);
                        Shell_NotifyIconW(NIM_MODIFY, &mut nid);
                    }
                    continue;
                }
                if msg.message == WM_QUIT_MESSAGE {
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            Shell_NotifyIconW(NIM_DELETE, &mut nid);
            DestroyWindow(hwnd);
            drop(Box::from_raw(ctx));
        }
    }

    /// Mirror the connection state into the tray tooltip/menu. Deduplicated:
    /// the app calls this every frame, so unchanged states are skipped.
    pub fn set_state(&self, state: TrayState) {
        {
            let mut last = self.last_state.lock().unwrap();
            if last.as_ref() == Some(&state) {
                return;
            }
            *last = Some(state.clone());
        }
        let connected = state.connected;
        let busy = state.busy;
        let has_portals = state.has_portals;
        if self
            .tx
            .send(Command::Update {
                state,
                connected,
                busy,
                has_portals,
            })
            .is_ok()
        {
            // The tray thread sleeps in GetMessageW; without this wake-up a
            // queued update would sit there until the next tray click.
            unsafe {
                PostMessageW(self.hwnd, WM_TRAY_WAKE, 0, 0);
            }
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        tracing::info!("tray: dropping handle");
        let _ = self.tx.send(Command::Quit);
        unsafe {
            PostThreadMessageW(self.thread_id, WM_QUIT_MESSAGE, 0, 0);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        tracing::info!("tray: handle dropped");
    }
}

/// Ask an already running instance to show its window. False when none
/// with a tray icon is running.
pub fn activate_running() -> bool {
    let class_name = wide("RustyConnectTrayClass");
    unsafe {
        let hwnd = FindWindowW(class_name.as_ptr(), ptr::null());
        hwnd != 0 && PostMessageW(hwnd, WM_TRAY_SHOW, 0, 0) != 0
    }
}
