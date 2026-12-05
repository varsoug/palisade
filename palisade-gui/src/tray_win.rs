//! Windows system tray via `Shell_NotifyIconW`.
//!
//! `ksni` is D-Bus-only, so on Windows `close_to_tray` otherwise degrades to
//! "closing the window kills the app and tears down the VPN". This module
//! provides a minimal tray icon with a Show / Connect-Disconnect / Quit menu.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use super::{TrayAction, TrayState};

const WM_APP: u32 = 0x8000;
const WM_TRAYICON: u32 = WM_APP + 1;
/// Posted after queueing a `Command` so `GetMessageW` wakes up and drains it.
const WM_USER_WAKE: u32 = WM_APP + 2;
/// Posted by a second Palisade launch: show this instance's window.
const WM_PALISADE_SHOW: u32 = WM_APP + 3;
const TRAY_CLASS: &str = "PalisadeTrayClass";
const WM_LBUTTONUP: u32 = 0x0202;
const WM_LBUTTONDBLCLK: u32 = 0x0203;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_CONTEXTMENU: u32 = 0x007B;
const WM_NULL: u32 = 0x0000;
const NIF_ICON: u32 = 0x0002;
const NIF_MESSAGE: u32 = 0x0001;
const NIF_TIP: u32 = 0x0004;
const NIM_ADD: u32 = 0x0000;
const NIM_MODIFY: u32 = 0x0001;
const NIM_DELETE: u32 = 0x0002;
const IDI_APPLICATION: u32 = 32512;
const MFT_STRING: u32 = 0x0000;
const MFS_ENABLED: u32 = 0x0000;
const TPM_LEFTALIGN: u32 = 0x0000;
const TPM_RETURNCMD: u32 = 0x0100;
const ID_SHOW: u32 = 1;
const ID_TOGGLE: u32 = 2;
const ID_QUIT: u32 = 3;
const GWLP_USERDATA: i32 = -21;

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
    fn FindWindowW(lp_class_name: *const u16, lp_window_name: *const u16) -> isize;
    fn SetWindowLongPtrW(hwnd: isize, index: i32, value: isize) -> isize;
    fn DefWindowProcW(hwnd: isize, msg: u32, w: isize, l: isize) -> isize;
    fn GetMessageW(msg: *mut Msg, hwnd: isize, min: u32, max: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn PostThreadMessageW(thread_id: u32, msg: u32, w: isize, l: isize) -> i32;
    fn PostMessageW(hwnd: isize, msg: u32, w: isize, l: isize) -> i32;
    fn GetCursorPos(pt: *mut Point) -> i32;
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
    fn GetCurrentThreadId() -> u32;
    fn SetForegroundWindow(hwnd: isize) -> i32;
    fn GetModuleHandleW(name: *const u16) -> isize;
}

static GUI_CTX: Mutex<Option<egui::Context>> = Mutex::new(None);

fn push_action(actions: &Mutex<Vec<TrayAction>>, action: TrayAction) {
    actions.lock().unwrap().push(action);
    if let Some(ctx) = GUI_CTX.lock().unwrap().as_ref() {
        ctx.request_repaint();
    }
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

struct Shared {
    toggle_label: String,
    tip: String,
    connected: bool,
    busy: bool,
}

struct TrayContext {
    actions: Arc<Mutex<Vec<TrayAction>>>,
    shared: Shared,
}

unsafe extern "system" fn wnd_proc(hwnd: isize, msg: u32, w: isize, l: isize) -> isize {
    if msg == WM_PALISADE_SHOW {
        let ctx = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayContext;
        if let Some(ctx) = ctx.as_ref() {
            push_action(&ctx.actions, TrayAction::ShowWindow);
        }
        return 0;
    }
    if msg == WM_TRAYICON {
        let event = (l & 0xffff) as u32;
        let ctx = &mut *(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayContext);
        if event == WM_LBUTTONUP || event == WM_LBUTTONDBLCLK {
            push_action(&ctx.actions, TrayAction::ShowWindow);
        } else if event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
            // Shell_NotifyIcon menus need the owner window in the foreground,
            // otherwise Windows dismisses the popup immediately when the tray
            // loses focus. The trailing WM_NULL lets the menu receive its
            // close message before the next click.
            SetForegroundWindow(hwnd);
            let mut pt = Point { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            let menu = CreatePopupMenu();
            let show = wide("Show Palisade");
            let toggle = wide(&ctx.shared.toggle_label);
            let quit = wide("Quit");
            AppendMenuW(
                menu,
                MFT_STRING | MFS_ENABLED,
                ID_SHOW as usize,
                show.as_ptr(),
            );
            AppendMenuW(
                menu,
                MFT_STRING | MFS_ENABLED,
                ID_TOGGLE as usize,
                toggle.as_ptr(),
            );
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
            DestroyMenu(menu);
            PostMessageW(hwnd, WM_NULL, 0, 0);
            match picked as u32 {
                ID_SHOW => {
                    push_action(&ctx.actions, TrayAction::ShowWindow);
                }
                ID_TOGGLE => {
                    push_action(
                        &ctx.actions,
                        if ctx.shared.connected || ctx.shared.busy {
                            TrayAction::Disconnect
                        } else {
                            TrayAction::Connect
                        },
                    );
                }
                ID_QUIT => {
                    push_action(&ctx.actions, TrayAction::Quit);
                }
                _ => {}
            }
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
    },
    Quit,
}

pub struct TrayHandle {
    actions: Arc<Mutex<Vec<TrayAction>>>,
    hwnd: isize,
    /// Last state sent to the tray thread; `set_state` runs every frame.
    last: Mutex<Option<TrayState>>,
    thread_id: u32,
    tx: Sender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl TrayHandle {
    pub fn start() -> Option<Self> {
        let actions: Arc<Mutex<Vec<TrayAction>>> = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx): (Sender<Command>, Receiver<Command>) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel::<(isize, u32)>();

        let actions_t = Arc::clone(&actions);
        let thread = thread::spawn(move || {
            Self::tray_thread(rx, actions_t, ready_tx);
        });
        let (hwnd, thread_id) = ready_rx.recv().ok()?;
        if hwnd == 0 {
            return None;
        }

        Some(Self {
            actions,
            hwnd,
            last: Mutex::new(None),
            thread_id,
            tx,
            thread: Some(thread),
        })
    }

    fn tray_thread(
        rx: Receiver<Command>,
        actions: Arc<Mutex<Vec<TrayAction>>>,
        ready: Sender<(isize, u32)>,
    ) {
        unsafe {
            let tid = GetCurrentThreadId();
            let class_name = wide(TRAY_CLASS);
            let cls_result = RegisterClassW(&WndClassW {
                style: 0,
                lpfn_wnd_proc: wnd_proc
                    as unsafe extern "system" fn(isize, u32, isize, isize) -> isize
                    as usize as isize,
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
                wide("Palisade Tray").as_ptr(),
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
                shared: Shared {
                    toggle_label: "Connect".into(),
                    tip: "Palisade".into(),
                    connected: false,
                    busy: false,
                },
            }));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx as isize);

            // The app icon embedded by build.rs (icons.rc); the stock icon
            // only when the exe was built without a resource compiler.
            let icon_name = wide("IDI_ICON1");
            let mut icon = LoadIconW(GetModuleHandleW(ptr::null()), icon_name.as_ptr());
            if icon == 0 {
                icon = LoadIconW(0, IDI_APPLICATION as *const u16);
            }
            let mut nid = NotifIconData {
                cb_size: std::mem::size_of::<NotifIconData>() as u32,
                hwnd,
                u_id: 1,
                u_flags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
                u_callback_message: WM_TRAYICON,
                h_icon: icon,
                sz_tip: [0; 128],
            };
            let tip = wide("Palisade");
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
                        } => {
                            let c = &mut *ctx;
                            c.shared.connected = connected;
                            c.shared.busy = busy;
                            c.shared.toggle_label = if connected || busy {
                                "Disconnect".into()
                            } else {
                                "Connect".into()
                            };
                            c.shared.tip = format!("Palisade - {}", state.label);
                            let tip = wide(&c.shared.tip);
                            for (i, ch) in tip.iter().enumerate().take(127) {
                                nid.sz_tip[i] = *ch;
                            }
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

    pub fn set_state(&self, state: TrayState, _dark: bool) {
        let mut last = self.last.lock().unwrap();
        if last.as_ref() == Some(&state) {
            return;
        }
        *last = Some(state.clone());
        let connected = state.connected;
        let busy = state.busy;
        let _ = self.tx.send(Command::Update {
            state,
            connected,
            busy,
        });
        unsafe {
            PostMessageW(self.hwnd, WM_USER_WAKE, 0, 0);
        }
    }

    pub fn attach(&self, ctx: egui::Context) {
        *GUI_CTX.lock().unwrap() = Some(ctx);
    }

    pub fn take_actions(&self) -> Vec<TrayAction> {
        std::mem::take(&mut self.actions.lock().unwrap())
    }
}

const WM_QUIT_MESSAGE: u32 = 0x0012;

impl Drop for TrayHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Quit);
        unsafe {
            PostThreadMessageW(self.thread_id, WM_QUIT_MESSAGE, 0, 0);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Ask an already running instance to show its window. False when none
/// with a tray icon is running.
pub fn activate_running() -> bool {
    let class_name = wide(TRAY_CLASS);
    unsafe {
        let hwnd = FindWindowW(class_name.as_ptr(), ptr::null());
        hwnd != 0 && PostMessageW(hwnd, WM_PALISADE_SHOW, 0, 0) != 0
    }
}
