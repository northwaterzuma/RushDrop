//! 零额外外部依赖的系统托盘图标与右键菜单。
//! Windows 下直接通过 Win32 `Shell_NotifyIconW` + 隐藏消息泵窗口实现，
//! 在关闭主窗口或使用 `--start-minimized` 时保持后台下载与 IPC 服务运行。

use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    ShowWindow,
    StartQueue,
    StopQueue,
    Quit,
}

#[cfg(windows)]
mod win_tray {
    use super::TrayEvent;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};

    type Handle = *mut c_void;
    type Bool = i32;
    type WndProc = Option<unsafe extern "system" fn(Handle, u32, usize, isize) -> isize>;

    const WM_DESTROY: u32 = 0x0002;
    const WM_CLOSE: u32 = 0x0010;
    const WM_NCDESTROY: u32 = 0x0082;
    const WM_APP: u32 = 0x8000;
    const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
    const WM_TRAY_UPDATE_TIP: u32 = WM_APP + 2;

    const WM_LBUTTONUP: u32 = 0x0202;
    const WM_LBUTTONDBLCLK: u32 = 0x0203;
    const WM_RBUTTONUP: u32 = 0x0205;

    const NIM_ADD: u32 = 0x0000_0000;
    const NIM_MODIFY: u32 = 0x0000_0001;
    const NIM_DELETE: u32 = 0x0000_0002;

    const NIF_MESSAGE: u32 = 0x0000_0001;
    const NIF_ICON: u32 = 0x0000_0002;
    const NIF_TIP: u32 = 0x0000_0004;

    const MF_STRING: u32 = 0x0000_0000;
    const MF_SEPARATOR: u32 = 0x0000_0800;
    const TPM_RETURNCMD: u32 = 0x0100;
    const TPM_RIGHTBUTTON: u32 = 0x0002;
    const GWLP_USERDATA: i32 = -21;

    const CMD_SHOW: u32 = 1001;
    const CMD_START_QUEUE: u32 = 1002;
    const CMD_STOP_QUEUE: u32 = 1003;
    const CMD_QUIT: u32 = 1004;

    const IDI_APPLICATION: *const u16 = 32512usize as *const u16;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Guid {
        pub data1: u32,
        pub data2: u16,
        pub data3: u16,
        pub data4: [u8; 8],
    }

    #[repr(C)]
    pub struct NotifyIconDataW {
        pub cb_size: u32,
        pub h_wnd: Handle,
        pub u_id: u32,
        pub u_flags: u32,
        pub u_callback_message: u32,
        pub h_icon: Handle,
        pub sz_tip: [u16; 128],
        pub dw_state: u32,
        pub dw_state_mask: u32,
        pub sz_info: [u16; 256],
        pub u_timeout_or_version: u32,
        pub sz_info_title: [u16; 64],
        pub dw_info_flags: u32,
        pub guid_item: Guid,
        pub h_balloon_icon: Handle,
    }

    #[repr(C)]
    struct WndClassW {
        style: u32,
        lpfn_wnd_proc: WndProc,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: Handle,
        h_icon: Handle,
        h_cursor: Handle,
        hbr_background: Handle,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
    }

    #[repr(C)]
    #[derive(Default)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: Handle,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt: Point,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> Handle;
        fn GetCurrentThreadId() -> u32;
        fn GetCurrentProcessId() -> u32;
    }

    #[allow(clashing_extern_declarations)]
    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterClassW(lp_wnd_class: *const WndClassW) -> u16;
        fn UnregisterClassW(lp_class_name: *const u16, h_instance: Handle) -> Bool;
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            h_wnd_parent: Handle,
            h_menu: Handle,
            h_instance: Handle,
            lp_param: *const c_void,
        ) -> Handle;
        fn DestroyWindow(h_wnd: Handle) -> Bool;
        fn DefWindowProcW(h_wnd: Handle, msg: u32, w_param: usize, l_param: isize) -> isize;
        fn GetMessageW(
            lp_msg: *mut Msg,
            h_wnd: Handle,
            w_msg_filter_min: u32,
            w_msg_filter_max: u32,
        ) -> Bool;
        fn TranslateMessage(lp_msg: *const Msg) -> Bool;
        fn DispatchMessageW(lp_msg: *const Msg) -> isize;
        fn PostMessageW(h_wnd: Handle, msg: u32, w_param: usize, l_param: isize) -> Bool;
        fn PostQuitMessage(n_exit_code: i32);
        fn LoadIconW(h_instance: Handle, lp_icon_name: *const u16) -> Handle;
        fn CreatePopupMenu() -> Handle;
        fn AppendMenuW(
            h_menu: Handle,
            u_flags: u32,
            u_id_new_item: usize,
            lp_new_item: *const u16,
        ) -> Bool;
        fn DestroyMenu(h_menu: Handle) -> Bool;
        fn GetCursorPos(lp_point: *mut Point) -> Bool;
        fn SetForegroundWindow(h_wnd: Handle) -> Bool;
        fn SetWindowPos(
            h_wnd: Handle,
            h_wnd_insert_after: Handle,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            u_flags: u32,
        ) -> Bool;
        fn TrackPopupMenu(
            h_menu: Handle,
            u_flags: u32,
            x: i32,
            y: i32,
            n_reserved: i32,
            h_wnd: Handle,
            prc_rect: *const c_void,
        ) -> Bool;
        fn SetWindowLongPtrW(h_wnd: Handle, n_index: i32, dw_new_long: isize) -> isize;
        fn GetWindowLongPtrW(h_wnd: Handle, n_index: i32) -> isize;
        fn RegisterWindowMessageW(lp_string: *const u16) -> u32;
        fn EnumThreadWindows(
            dw_thread_id: u32,
            lpfn: Option<unsafe extern "system" fn(Handle, isize) -> Bool>,
            l_param: isize,
        ) -> Bool;
        fn EnumWindows(
            lpfn: Option<unsafe extern "system" fn(Handle, isize) -> Bool>,
            l_param: isize,
        ) -> Bool;
        fn GetWindowThreadProcessId(h_wnd: Handle, lpdw_process_id: *mut u32) -> u32;
        fn GetForegroundWindow() -> Handle;
        fn AttachThreadInput(id_attach: u32, id_attach_to: u32, f_attach: Bool) -> Bool;
        fn AllowSetForegroundWindow(dw_process_id: u32) -> Bool;
        fn BringWindowToTop(h_wnd: Handle) -> Bool;
        fn SetActiveWindow(h_wnd: Handle) -> Handle;
        fn SwitchToThisWindow(h_wnd: Handle, f_alt_tab: Bool);
        fn GetWindowTextW(h_wnd: Handle, lp_string: *mut u16, n_max_count: i32) -> i32;
        fn ShowWindow(h_wnd: Handle, n_cmd_show: i32) -> Bool;
        fn IsIconic(h_wnd: Handle) -> Bool;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn Shell_NotifyIconW(dw_message: u32, lp_data: *mut NotifyIconDataW) -> Bool;
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn fill_tip(buf: &mut [u16; 128], tip: &str) {
        buf.fill(0);
        for (idx, code) in tip.encode_utf16().take(127).enumerate() {
            buf[idx] = code;
        }
    }

    struct TrayWndState {
        hwnd: Handle,
        h_icon: Handle,
        taskbar_created_msg: u32,
        tx: Sender<TrayEvent>,
        wake_cb: Option<Arc<dyn Fn() + Send + Sync>>,
        tooltip: Arc<Mutex<String>>,
        icon_added: Arc<AtomicBool>,
    }

    impl TrayWndState {
        fn emit(&self, ev: TrayEvent) {
            let _ = self.tx.send(ev);
            if let Some(ref cb) = self.wake_cb {
                cb();
            }
        }

        fn make_nid(&self, flags: u32) -> NotifyIconDataW {
            let mut nid: NotifyIconDataW = unsafe { std::mem::zeroed() };
            nid.cb_size = size_of::<NotifyIconDataW>() as u32;
            nid.h_wnd = self.hwnd;
            nid.u_id = 1;
            nid.u_flags = flags;
            nid.u_callback_message = WM_TRAY_CALLBACK;
            nid.h_icon = self.h_icon;
            if let Ok(tip) = self.tooltip.lock() {
                fill_tip(&mut nid.sz_tip, &tip);
            }
            nid
        }

        fn add_icon(&self) -> bool {
            let mut nid = self.make_nid(NIF_MESSAGE | NIF_ICON | NIF_TIP);
            let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &mut nid) } != 0;
            self.icon_added.store(ok, Ordering::Release);
            ok
        }

        fn modify_tip(&self) {
            if !self.icon_added.load(Ordering::Acquire) {
                return;
            }
            let mut nid = self.make_nid(NIF_TIP);
            let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &mut nid) };
        }

        fn delete_icon(&self) {
            if self.icon_added.swap(false, Ordering::AcqRel) {
                let mut nid = self.make_nid(0);
                let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &mut nid) };
            }
        }

        fn show_context_menu(&self) {
            unsafe {
                let menu = CreatePopupMenu();
                if menu.is_null() {
                    return;
                }
                let m_show = to_wide_nul("显示 RushDrop 主窗口");
                let m_start = to_wide_nul("开始下载队列");
                let m_stop = to_wide_nul("暂停下载队列");
                let m_quit = to_wide_nul("退出 RushDrop");
                let _ = AppendMenuW(menu, MF_STRING, CMD_SHOW as usize, m_show.as_ptr());
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
                let _ = AppendMenuW(menu, MF_STRING, CMD_START_QUEUE as usize, m_start.as_ptr());
                let _ = AppendMenuW(menu, MF_STRING, CMD_STOP_QUEUE as usize, m_stop.as_ptr());
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
                let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT as usize, m_quit.as_ptr());

                let mut pt = Point::default();
                let _ = GetCursorPos(&mut pt);
                let _ = SetForegroundWindow(self.hwnd);
                let cmd = TrackPopupMenu(
                    menu,
                    TPM_RETURNCMD | TPM_RIGHTBUTTON,
                    pt.x,
                    pt.y,
                    0,
                    self.hwnd,
                    ptr::null(),
                ) as u32;
                let _ = DestroyMenu(menu);

                match cmd {
                    CMD_SHOW => self.emit(TrayEvent::ShowWindow),
                    CMD_START_QUEUE => self.emit(TrayEvent::StartQueue),
                    CMD_STOP_QUEUE => self.emit(TrayEvent::StopQueue),
                    CMD_QUIT => self.emit(TrayEvent::Quit),
                    _ => {}
                }
            }
        }
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: Handle,
        msg: u32,
        w_param: usize,
        l_param: isize,
    ) -> isize {
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut TrayWndState;
        if !ptr.is_null() {
            let state = unsafe { &*ptr };
            if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
                let _ = state.add_icon();
                return 0;
            }
            match msg {
                WM_TRAY_CALLBACK => {
                    let event_code = (l_param as u32) & 0xFFFF;
                    if event_code == WM_LBUTTONUP || event_code == WM_LBUTTONDBLCLK {
                        state.emit(TrayEvent::ShowWindow);
                    } else if event_code == WM_RBUTTONUP {
                        state.show_context_menu();
                    }
                    return 0;
                }
                WM_TRAY_UPDATE_TIP => {
                    state.modify_tip();
                    return 0;
                }
                WM_CLOSE => {
                    state.delete_icon();
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                    return 0;
                }
                WM_DESTROY => {
                    state.delete_icon();
                    unsafe { PostQuitMessage(0) };
                    return 0;
                }
                WM_NCDESTROY => unsafe {
                    let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(ptr));
                    return 0;
                },
                _ => {}
            }
        }
        unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
    }

    pub fn notify_icon_struct_size() -> usize {
        size_of::<NotifyIconDataW>()
    }

    pub struct SystemTrayHandle {
        hwnd_raw: usize,
        tooltip: Arc<Mutex<String>>,
        active: Arc<AtomicBool>,
        status_note: String,
        thread: Option<JoinHandle<()>>,
    }

    impl SystemTrayHandle {
        pub fn start(
            wake_cb: Option<Arc<dyn Fn() + Send + Sync>>,
        ) -> Result<(Self, Receiver<TrayEvent>), String> {
            let (tx, rx) = mpsc::channel();
            let tooltip = Arc::new(Mutex::new("RushDrop Download Manager".to_string()));
            let active = Arc::new(AtomicBool::new(false));
            let (ready_tx, ready_rx) = mpsc::channel::<Result<(usize, bool, String), String>>();

            let tip_thr = Arc::clone(&tooltip);
            let active_thr = Arc::clone(&active);

            let thread = thread::Builder::new()
                .name("rushdrop-tray".to_string())
                .spawn(move || {
                    let h_instance = unsafe { GetModuleHandleW(ptr::null()) };
                    let class_name_str = format!(
                        "RushDropTrayHidden_{}_{:?}",
                        std::process::id(),
                        thread::current().id()
                    );
                    let class_w = to_wide_nul(&class_name_str);
                    let win_title_w = to_wide_nul("RushDropTray");
                    let embedded_icon = unsafe { LoadIconW(h_instance, 1usize as *const u16) };
                    let h_icon = if embedded_icon.is_null() {
                        unsafe { LoadIconW(ptr::null_mut(), IDI_APPLICATION) }
                    } else {
                        embedded_icon
                    };

                    let wc = WndClassW {
                        style: 0,
                        lpfn_wnd_proc: Some(tray_wnd_proc),
                        cb_cls_extra: 0,
                        cb_wnd_extra: 0,
                        h_instance,
                        h_icon,
                        h_cursor: ptr::null_mut(),
                        hbr_background: ptr::null_mut(),
                        lpsz_menu_name: ptr::null(),
                        lpsz_class_name: class_w.as_ptr(),
                    };

                    if unsafe { RegisterClassW(&wc) } == 0 {
                        let _ = ready_tx.send(Err("RegisterClassW 注册托盘窗口类失败".to_string()));
                        return;
                    }

                    let hwnd = unsafe {
                        CreateWindowExW(
                            0,
                            class_w.as_ptr(),
                            win_title_w.as_ptr(),
                            0,
                            0,
                            0,
                            0,
                            0,
                            ptr::null_mut(),
                            ptr::null_mut(),
                            h_instance,
                            ptr::null(),
                        )
                    };
                    if hwnd.is_null() {
                        unsafe {
                            let _ = UnregisterClassW(class_w.as_ptr(), h_instance);
                        }
                        let _ = ready_tx.send(Err("CreateWindowExW 创建托盘消息窗口失败".to_string()));
                        return;
                    }

                    let tb_msg_w = to_wide_nul("TaskbarCreated");
                    let taskbar_created_msg = unsafe { RegisterWindowMessageW(tb_msg_w.as_ptr()) };

                    let state = Box::new(TrayWndState {
                        hwnd,
                        h_icon,
                        taskbar_created_msg,
                        tx,
                        wake_cb,
                        tooltip: tip_thr,
                        icon_added: Arc::clone(&active_thr),
                    });
                    let added = state.add_icon();
                    let note = if added {
                        "Shell_NotifyIconW active".to_string()
                    } else {
                        "Shell_NotifyIconW unavailable in headless session".to_string()
                    };
                    let state_ptr = Box::into_raw(state);
                    unsafe {
                        let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
                    }
                    let _ = ready_tx.send(Ok((hwnd as usize, added, note)));

                    let mut msg: Msg = unsafe { std::mem::zeroed() };
                    while unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) } > 0 {
                        unsafe {
                            let _ = TranslateMessage(&msg);
                            let _ = DispatchMessageW(&msg);
                        }
                    }

                    unsafe {
                        let _ = UnregisterClassW(class_w.as_ptr(), h_instance);
                    }
                })
                .map_err(|e| format!("启动托盘线程失败: {}", e))?;

            let (hwnd_raw, _added, status_note) = ready_rx
                .recv()
                .map_err(|_| "托盘线程初始化通道意外关闭".to_string())??;

            Ok((
                Self {
                    hwnd_raw,
                    tooltip,
                    active,
                    status_note,
                    thread: Some(thread),
                },
                rx,
            ))
        }

        pub fn update_tooltip(&self, text: &str) {
            if let Ok(mut guard) = self.tooltip.lock() {
                *guard = text.to_string();
            }
            if self.hwnd_raw != 0 {
                unsafe {
                    let _ = PostMessageW(self.hwnd_raw as Handle, WM_TRAY_UPDATE_TIP, 0, 0);
                }
            }
        }

        pub fn is_active(&self) -> bool {
            self.active.load(Ordering::Acquire)
        }

        pub fn status_note(&self) -> &str {
            &self.status_note
        }

        pub fn shutdown(&mut self) {
            if self.hwnd_raw != 0 {
                unsafe {
                    let _ = PostMessageW(self.hwnd_raw as Handle, WM_CLOSE, 0, 0);
                }
                self.hwnd_raw = 0;
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    impl Drop for SystemTrayHandle {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    struct EnumSearch {
        expected: String,
        target_pid: u32,
        found_hwnd: usize,
    }

    unsafe extern "system" fn enum_thread_wnd_cb(hwnd: Handle, l_param: isize) -> Bool {
        let search = unsafe { &mut *(l_param as *mut EnumSearch) };
        if search.target_pid != 0 {
            let mut pid: u32 = 0;
            unsafe {
                let _ = GetWindowThreadProcessId(hwnd, &mut pid);
            }
            if pid != search.target_pid {
                return 1;
            }
        }
        let mut buf = [0u16; 256];
        let len = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if len > 0 {
            let title = String::from_utf16_lossy(&buf[..len as usize]);
            if title == search.expected {
                search.found_hwnd = hwnd as usize;
                return 0;
            }
        }
        1
    }

    pub fn find_current_thread_window_by_title(expected_title: &str) -> usize {
        let mut search = EnumSearch {
            expected: expected_title.to_string(),
            target_pid: 0,
            found_hwnd: 0,
        };
        unsafe {
            let tid = GetCurrentThreadId();
            let _ = EnumThreadWindows(
                tid,
                Some(enum_thread_wnd_cb),
                (&raw mut search) as isize,
            );
        }
        search.found_hwnd
    }

    pub fn find_process_window_by_title(expected_title: &str) -> usize {
        let mut search = EnumSearch {
            expected: expected_title.to_string(),
            target_pid: unsafe { GetCurrentProcessId() },
            found_hwnd: 0,
        };
        unsafe {
            let _ = EnumWindows(Some(enum_thread_wnd_cb), (&raw mut search) as isize);
        }
        search.found_hwnd
    }

    pub fn native_show_and_focus_window(hwnd_raw: usize) {
        if hwnd_raw == 0 {
            return;
        }
        let hwnd = hwnd_raw as Handle;
        const SW_SHOW: i32 = 5;
        const SW_RESTORE: i32 = 9;
        const ASFW_ANY: u32 = 0xFFFF_FFFF;
        const HWND_TOPMOST: Handle = (-1isize) as Handle;
        const HWND_NOTOPMOST: Handle = (-2isize) as Handle;
        const SWP_NOSIZE: u32 = 0x0001;
        const SWP_NOMOVE: u32 = 0x0002;
        const SWP_SHOWWINDOW: u32 = 0x0040;
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let fg_hwnd = GetForegroundWindow();
            let mut fg_pid: u32 = 0;
            let fg_tid = if !fg_hwnd.is_null() {
                GetWindowThreadProcessId(fg_hwnd, &mut fg_pid)
            } else {
                0
            };
            let cur_tid = GetCurrentThreadId();
            let mut target_pid: u32 = 0;
            let target_tid = GetWindowThreadProcessId(hwnd, &mut target_pid);

            let attached_fg = fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, 1) != 0;
            let attached_tgt =
                target_tid != 0 && target_tid != cur_tid && target_tid != fg_tid && AttachThreadInput(cur_tid, target_tid, 1) != 0;

            let _ = ShowWindow(hwnd, SW_SHOW);
            if IsIconic(hwnd) != 0 {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetActiveWindow(hwnd);
            let _ = SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
            SwitchToThisWindow(hwnd, 1);

            if attached_tgt {
                let _ = AttachThreadInput(cur_tid, target_tid, 0);
            }
            if attached_fg {
                let _ = AttachThreadInput(cur_tid, fg_tid, 0);
            }
        }
    }

    pub fn native_hide_window(hwnd_raw: usize) {
        if hwnd_raw == 0 {
            return;
        }
        const SW_HIDE: i32 = 0;
        unsafe {
            let _ = ShowWindow(hwnd_raw as Handle, SW_HIDE);
        }
    }

    pub fn native_post_close_window(hwnd_raw: usize) {
        if hwnd_raw == 0 {
            return;
        }
        unsafe {
            let _ = PostMessageW(hwnd_raw as Handle, WM_CLOSE, 0, 0);
        }
    }
}

#[cfg(not(windows))]
mod win_tray {
    use super::TrayEvent;
    use std::sync::mpsc::{self, Receiver};
    use std::sync::Arc;

    pub fn notify_icon_struct_size() -> usize {
        976
    }

    pub struct SystemTrayHandle {
        status_note: String,
    }

    impl SystemTrayHandle {
        pub fn start(
            _wake_cb: Option<Arc<dyn Fn() + Send + Sync>>,
        ) -> Result<(Self, Receiver<TrayEvent>), String> {
            let (_tx, rx) = mpsc::channel();
            Ok((
                Self {
                    status_note: "Tray icon unsupported on non-Windows target".to_string(),
                },
                rx,
            ))
        }

        pub fn update_tooltip(&self, _text: &str) {}

        pub fn is_active(&self) -> bool {
            false
        }

        pub fn status_note(&self) -> &str {
            &self.status_note
        }

        pub fn shutdown(&mut self) {}
    }

    pub fn find_current_thread_window_by_title(_expected_title: &str) -> usize {
        0
    }

    pub fn find_process_window_by_title(_expected_title: &str) -> usize {
        0
    }

    pub fn native_show_and_focus_window(_hwnd_raw: usize) {}

    pub fn native_hide_window(_hwnd_raw: usize) {}

    pub fn native_post_close_window(_hwnd_raw: usize) {}
}

pub use win_tray::{
    SystemTrayHandle, find_current_thread_window_by_title, find_process_window_by_title,
    native_hide_window, native_post_close_window, native_show_and_focus_window,
    notify_icon_struct_size,
};

/// Helper reserving an unused channel signature check if needed on non-Windows targets.
pub fn new_empty_tray_receiver() -> Receiver<TrayEvent> {
    let (_tx, rx) = mpsc::channel();
    rx
}

pub fn attach_tray_supported() -> bool {
    cfg!(windows)
}

#[allow(dead_code)]
fn _assert_send_cb(_cb: Option<Arc<dyn Fn() + Send + Sync>>) {}
