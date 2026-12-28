use anyhow::Result;
use std::{
    process::Command,
    sync::{
        atomic::{AtomicBool, AtomicIsize, Ordering},
        Arc,
    },
};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

pub fn system_font_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "Segoe UI"
    } else if cfg!(target_os = "macos") {
        "Helvetica Neue"
    } else {
        "Sans"
    }
}

pub fn mono_font_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "Consolas"
    } else if cfg!(target_os = "macos") {
        "Menlo"
    } else {
        "Monospace"
    }
}

pub fn open_folder_os(target: &str) {
    #[cfg(target_os = "windows")]
    {
        let path = if target.ends_with(':') {
            format!("{}\\", target)
        } else {
            target.to_string()
        };
        let _ = Command::new("explorer.exe").arg(path).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(target).spawn();
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let _ = Command::new("xdg-open").arg(target).spawn();
    }
}

pub fn open_url_os(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("cmd")
            .args(["/C", "start", "", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(url).spawn();
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let _ = Command::new("xdg-open").arg(url).spawn();
    }
}

/// Monta la URL WebDAV como unidad de red según el sistema operativo del servidor
pub fn mount_webdav_os(url: &str, hostname: &str) -> Result<String> {
    #[cfg(target_os = "windows")]
    {
        let _ = hostname;
        for letter in [
            'Z', 'Y', 'X', 'W', 'V', 'U', 'T', 'S', 'R', 'Q', 'P', 'O', 'N', 'M',
        ] {
            let drive_root = format!("{}:\\", letter);
            if !std::path::Path::new(&drive_root).exists() {
                let drive = format!("{}:", letter);
                let output = Command::new("net")
                    .args(["use", &drive, url])
                    .creation_flags(CREATE_NO_WINDOW)
                    .output()?;

                if output.status.success() {
                    return Ok(drive);
                } else {
                    let err_msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
                    let out_msg = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    let detail = if !err_msg.is_empty() {
                        err_msg
                    } else {
                        out_msg
                    };
                    anyhow::bail!("No se pudo montar {}: {}", drive, detail);
                }
            }
        }
        anyhow::bail!("No hay letras de unidad disponibles entre M: y Z:");
    }

    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
        let safe_host: String = hostname
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let mount_dir = format!("{}/RemoteBridge/{}", home, safe_host);
        std::fs::create_dir_all(&mount_dir)?;

        let output = Command::new("mount_webdav")
            .args([url, &mount_dir])
            .output()?;

        if output.status.success() {
            return Ok(mount_dir);
        } else {
            let err_msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
            anyhow::bail!("Error en mount_webdav: {}", err_msg);
        }
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let _ = hostname;
        let dav_url = url.replacen("http://", "dav://", 1);
        let output = Command::new("gio").args(["mount", &dav_url]).output()?;

        if output.status.success() {
            return Ok(dav_url);
        } else {
            let err_msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
            anyhow::bail!("Error en gio mount: {}", err_msg);
        }
    }
}

/// Desmonta la unidad de red previamente conectada
pub fn unmount_webdav_os(target: &str) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        let output = Command::new("net")
            .args(["use", target, "/delete", "/y"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()?;

        if output.status.success() {
            return Ok(());
        } else {
            let err_msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
            anyhow::bail!("Error al desmontar {}: {}", target, err_msg);
        }
    }

    #[cfg(target_os = "macos")]
    {
        let output = Command::new("umount").arg(target).output()?;
        let _ = std::fs::remove_dir(target);
        if output.status.success() {
            return Ok(());
        } else {
            let err_msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
            anyhow::bail!("Error al desmontar {}: {}", target, err_msg);
        }
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let output = Command::new("gio").args(["mount", "-u", target]).output()?;
        if output.status.success() {
            return Ok(());
        } else {
            let err_msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
            anyhow::bail!("Error al desmontar {}: {}", target, err_msg);
        }
    }
}

/// Controlador de Bandeja del Sistema (System Tray) para mantener el servidor vivo al cerrar la ventana
#[derive(Clone)]
pub struct TrayController {
    main_hwnd: Arc<AtomicIsize>,
    force_quit: Arc<AtomicBool>,
    #[cfg(target_os = "linux")]
    linux_tray: crate::linux_desktop::TrayIcon,
}

impl TrayController {
    pub fn new() -> Self {
        Self {
            main_hwnd: Arc::new(AtomicIsize::new(0)),
            force_quit: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "linux")]
            linux_tray: Default::default(),
        }
    }

    #[cfg(target_os = "linux")]
    pub fn linux_tray(&self) -> &crate::linux_desktop::TrayIcon {
        &self.linux_tray
    }

    /// `true` si se puede cerrar la ventana del todo porque la bandeja permite volver a abrirla.
    pub fn can_reopen_from_tray(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.linux_tray.is_visible()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    #[allow(dead_code)]
    pub fn set_main_hwnd(&self, hwnd: isize) {
        self.main_hwnd.store(hwnd, Ordering::Release);
    }

    pub fn is_force_quit(&self) -> bool {
        self.force_quit.load(Ordering::Acquire)
    }

    pub fn request_quit(&self) {
        self.force_quit.store(true, Ordering::Release);
        #[cfg(target_os = "windows")]
        {
            win_tray::remove_icon();
            let hwnd = self.main_hwnd.load(Ordering::Acquire);
            if hwnd != 0 {
                win_tray::post_close(hwnd);
            }
        }
    }

    pub fn hide_main_window(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            let hwnd = self.main_hwnd.load(Ordering::Acquire);
            if hwnd != 0 {
                win_tray::hide_window(hwnd);
                return true;
            }
        }
        false
    }

    pub fn spawn_tray_thread(&self) {
        #[cfg(target_os = "windows")]
        {
            let hwnd_ref = self.main_hwnd.clone();
            let quit_ref = self.force_quit.clone();
            std::thread::spawn(move || {
                win_tray::run_tray_loop(hwnd_ref, quit_ref);
            });
        }
    }
}

#[cfg(target_os = "windows")]
mod win_tray {
    use core::ffi::c_void;
    use std::sync::{
        atomic::{AtomicBool, AtomicIsize, Ordering},
        Arc, OnceLock,
    };

    const WM_APP: u32 = 0x8000;
    const WM_TRAY_ICON: u32 = WM_APP + 42;
    const WM_CLOSE: u32 = 0x0010;
    const WM_COMMAND: u32 = 0x0111;
    const WM_LBUTTONUP: u32 = 0x0202;
    const WM_LBUTTONDBLCLK: u32 = 0x0203;
    const WM_RBUTTONUP: u32 = 0x0205;
    const WM_CONTEXTMENU: u32 = 0x007B;

    const SW_HIDE: i32 = 0;
    const SW_SHOW: i32 = 5;
    const SW_RESTORE: i32 = 9;

    const NIM_ADD: u32 = 0x00000000;
    const NIM_DELETE: u32 = 0x00000002;
    const NIF_MESSAGE: u32 = 0x00000001;
    const NIF_ICON: u32 = 0x00000002;
    const NIF_TIP: u32 = 0x00000004;

    const MF_STRING: u32 = 0x00000000;
    const MF_SEPARATOR: u32 = 0x00000800;
    const TPM_RIGHTALIGN: u32 = 0x0008;
    const TPM_BOTTOMALIGN: u32 = 0x0020;

    const CMD_OPEN: usize = 1001;
    const CMD_QUIT: usize = 1002;
    const TRAY_UID: u32 = 1;

    static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
    static MAIN_HWND_CELL: OnceLock<Arc<AtomicIsize>> = OnceLock::new();
    static FORCE_QUIT_CELL: OnceLock<Arc<AtomicBool>> = OnceLock::new();

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: isize,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        pt: Point,
    }

    #[repr(C)]
    struct WndClassW {
        style: u32,
        lpfn_wnd_proc: unsafe extern "system" fn(isize, u32, usize, isize) -> isize,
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
    struct NotifyIconDataW {
        cb_size: u32,
        h_wnd: isize,
        u_id: u32,
        u_flags: u32,
        u_callback_message: u32,
        h_icon: isize,
        sz_tip: [u16; 128],
        dw_state: u32,
        dw_state_mask: u32,
        sz_info: [u16; 256],
        u_timeout_or_version: u32,
        sz_info_title: [u16; 64],
        dw_info_flags: u32,
        guid_item: [u8; 16],
        h_balloon_icon: isize,
    }

    #[link(name = "user32")]
    extern "system" {
        fn RegisterClassW(wc: *const WndClassW) -> u16;
        fn CreateWindowExW(
            ex_style: u32,
            class_name: *const u16,
            window_name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            parent: isize,
            menu: isize,
            instance: isize,
            param: *mut c_void,
        ) -> isize;
        fn DefWindowProcW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn GetMessageW(msg: *mut Msg, hwnd: isize, min: u32, max: u32) -> i32;
        fn TranslateMessage(msg: *const Msg) -> i32;
        fn DispatchMessageW(msg: *const Msg) -> isize;
        fn ShowWindow(hwnd: isize, cmd_show: i32) -> i32;
        fn SetForegroundWindow(hwnd: isize) -> i32;
        fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
        fn LoadIconW(instance: isize, icon_name: *const u16) -> isize;
        fn CreatePopupMenu() -> isize;
        fn AppendMenuW(hmenu: isize, flags: u32, id: usize, item: *const u16) -> i32;
        fn TrackPopupMenu(
            hmenu: isize,
            flags: u32,
            x: i32,
            y: i32,
            reserved: i32,
            hwnd: isize,
            rect: *const c_void,
        ) -> i32;
        fn DestroyMenu(hmenu: isize) -> i32;
        fn GetCursorPos(pt: *mut Point) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(module_name: *const u16) -> isize;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn Shell_NotifyIconW(message: u32, data: *const NotifyIconDataW) -> i32;
    }

    fn utf16_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn hide_window(hwnd: isize) {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }

    pub fn show_window(hwnd: isize) {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
        }
    }

    pub fn post_close(hwnd: isize) {
        unsafe {
            let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
    }

    pub fn remove_icon() {
        let tray_hwnd = TRAY_HWND.load(Ordering::Acquire);
        if tray_hwnd == 0 {
            return;
        }
        unsafe {
            let mut nid: NotifyIconDataW = core::mem::zeroed();
            nid.cb_size = core::mem::size_of::<NotifyIconDataW>() as u32;
            nid.h_wnd = tray_hwnd;
            nid.u_id = TRAY_UID;
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: isize,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        match msg {
            WM_TRAY_ICON => {
                let ev = (lparam & 0xFFFF) as u32;
                if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
                    if let Some(cell) = MAIN_HWND_CELL.get() {
                        let main = cell.load(Ordering::Acquire);
                        if main != 0 {
                            show_window(main);
                        }
                    }
                } else if ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU {
                    let hmenu = CreatePopupMenu();
                    if hmenu != 0 {
                        let open_txt = utf16_null("Abrir Remote Bridge");
                        let quit_txt = utf16_null("Salir del Servidor");
                        let _ = AppendMenuW(hmenu, MF_STRING, CMD_OPEN, open_txt.as_ptr());
                        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, core::ptr::null());
                        let _ = AppendMenuW(hmenu, MF_STRING, CMD_QUIT, quit_txt.as_ptr());

                        let mut pt = Point { x: 0, y: 0 };
                        let _ = GetCursorPos(&mut pt);
                        let _ = SetForegroundWindow(hwnd);
                        let _ = TrackPopupMenu(
                            hmenu,
                            TPM_RIGHTALIGN | TPM_BOTTOMALIGN,
                            pt.x,
                            pt.y,
                            0,
                            hwnd,
                            core::ptr::null(),
                        );
                        let _ = DestroyMenu(hmenu);
                    }
                }
                0
            }
            WM_COMMAND => {
                let cmd = wparam & 0xFFFF;
                if cmd == CMD_OPEN {
                    if let Some(cell) = MAIN_HWND_CELL.get() {
                        let main = cell.load(Ordering::Acquire);
                        if main != 0 {
                            show_window(main);
                        }
                    }
                } else if cmd == CMD_QUIT {
                    if let Some(q) = FORCE_QUIT_CELL.get() {
                        q.store(true, Ordering::Release);
                    }
                    remove_icon();
                    if let Some(cell) = MAIN_HWND_CELL.get() {
                        let main = cell.load(Ordering::Acquire);
                        if main != 0 {
                            show_window(main);
                            post_close(main);
                        } else {
                            std::process::exit(0);
                        }
                    }
                }
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    pub fn run_tray_loop(main_hwnd: Arc<AtomicIsize>, force_quit: Arc<AtomicBool>) {
        let _ = MAIN_HWND_CELL.set(main_hwnd);
        let _ = FORCE_QUIT_CELL.set(force_quit);

        unsafe {
            let hinst = GetModuleHandleW(core::ptr::null());
            let class_name = utf16_null("RemoteBridgeTrayWindow");
            let wc = WndClassW {
                style: 0,
                lpfn_wnd_proc: tray_wnd_proc,
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance: hinst,
                h_icon: 0,
                h_cursor: 0,
                hbr_background: 0,
                lpsz_menu_name: core::ptr::null(),
                lpsz_class_name: class_name.as_ptr(),
            };
            let _ = RegisterClassW(&wc);

            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                class_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                hinst,
                core::ptr::null_mut(),
            );
            if hwnd == 0 {
                return;
            }
            TRAY_HWND.store(hwnd, Ordering::Release);

            // Cargar icono embebido en el ejecutable (resource ID 1)
            let hicon = LoadIconW(hinst, 1usize as *const u16);
            let mut nid: NotifyIconDataW = core::mem::zeroed();
            nid.cb_size = core::mem::size_of::<NotifyIconDataW>() as u32;
            nid.h_wnd = hwnd;
            nid.u_id = TRAY_UID;
            nid.u_flags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.u_callback_message = WM_TRAY_ICON;
            nid.h_icon = hicon;
            let tip = utf16_null("Remote Bridge Server");
            let copy_len = tip.len().min(nid.sz_tip.len());
            nid.sz_tip[..copy_len].copy_from_slice(&tip[..copy_len]);
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);

            let mut msg: Msg = core::mem::zeroed();
            while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
            remove_icon();
        }
    }
}
