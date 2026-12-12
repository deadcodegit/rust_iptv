//! Windows 系统托盘图标（任务栏通知区域常驻）。
//!
//! 服务以无控制台方式运行（`windows_subsystem = "windows"`），由托盘图标承担
//! 可见的入口：左键双击打开播放页，右键菜单可以打开播放页 / 后台管理页 / 数据
//! 目录，或退出服务。退出时写入 `quit.flag`，run.bat 看到后不再自动重启。

use std::path::PathBuf;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, ShellExecuteW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyMenu, DispatchMessageW, GetCursorPos, GetMessageW, LoadIconW, MF_SEPARATOR, MF_STRING,
    MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SW_SHOWNORMAL, SetForegroundWindow,
    TPM_BOTTOMALIGN, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, IDI_APPLICATION, WM_APP,
    WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK, WM_NULL, WM_RBUTTONUP, WNDCLASSEXW,
};

/// 托盘图标嵌入二进制，从 `rust/res/iptv.ico` 生成（tools/make_icon.py）。
const ICON_BYTES: &[u8] = include_bytes!("../res/iptv.ico");

const TRAY_UID: u32 = 1;
const WM_TRAY: u32 = WM_APP + 1;

const IDM_OPEN: usize = 1001;
const IDM_MANAGE: usize = 1002;
const IDM_DATA: usize = 1003;
const IDM_QUIT: usize = 1004;

struct State {
    port: u16,
    root: PathBuf,
    exe_dir: PathBuf,
}

unsafe impl Send for State {}
unsafe impl Sync for State {}

static STATE: OnceLock<State> = OnceLock::new();

/// 在后台线程创建托盘图标并进入该线程的消息循环。
pub fn spawn(port: u16, root: PathBuf) {
    if let Err(e) = std::thread::Builder::new()
        .name("tray".to_string())
        .spawn(move || unsafe { run(port, root) })
    {
        tracing::warn!("无法启动托盘图标线程：{e}");
    }
}

/// 服务启动时清理上一次「托盘退出」留下的标记，避免 run.bat 误判。
pub fn clear_quit_flag() {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let _ = std::fs::remove_file(dir.join("quit.flag"));
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn run(port: u16, root: PathBuf) {
    let hinstance = GetModuleHandleW(std::ptr::null());
    let class_name = wide("IptvServerTrayWindow");
    let window_name = wide("IPTV Server");

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: std::ptr::null_mut(),
        hCursor: std::ptr::null_mut(),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_name.as_ptr(),
        hIconSm: std::ptr::null_mut(),
    };
    if RegisterClassExW(&wc) == 0 {
        tracing::warn!("托盘窗口类注册失败");
        return;
    }

    // 普通但从不显示的顶层窗口：接收托盘通知与菜单命令。
    let hwnd = CreateWindowExW(
        0,
        class_name.as_ptr(),
        window_name.as_ptr(),
        0,
        0,
        0,
        0,
        0,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        hinstance,
        std::ptr::null(),
    );
    if hwnd.is_null() {
        tracing::warn!("托盘窗口创建失败");
        return;
    }

    let hicon = load_icon();

    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: hicon,
        ..Default::default()
    };
    let tip: Vec<u16> = "IPTV 服务".encode_utf16().collect();
    let n = tip.len().min(nid.szTip.len() - 1);
    nid.szTip[..n].copy_from_slice(&tip[..n]);

    if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
        tracing::warn!("托盘图标添加失败");
        return;
    }

    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(PathBuf::from))
        .unwrap_or_else(|| root.clone());
    let _ = STATE.set(State {
        port,
        root,
        exe_dir,
    });

    let mut msg: MSG = std::mem::zeroed();
    while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    Shell_NotifyIconW(NIM_DELETE, &nid);
}

/// 从嵌入的 ICO 中选择接近 32x32 的条目创建 HICON；失败时退回系统默认图标。
unsafe fn load_icon() -> windows_sys::Win32::UI::WindowsAndMessaging::HICON {
    let bytes = ICON_BYTES;
    if bytes.len() > 6 {
        let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
        let mut best: Option<(usize, u32, u32)> = None; // (偏移, 长度, 与 32px 的距离)
        for i in 0..count {
            let e = 6 + i * 16;
            if e + 16 > bytes.len() {
                break;
            }
            let dim = |v: u8| if v == 0 { 256u32 } else { v as u32 };
            let w = dim(bytes[e]);
            let len = u32::from_le_bytes([bytes[e + 8], bytes[e + 9], bytes[e + 10], bytes[e + 11]]);
            let off = u32::from_le_bytes([
                bytes[e + 12],
                bytes[e + 13],
                bytes[e + 14],
                bytes[e + 15],
            ]);
            if off as usize + len as usize > bytes.len() {
                continue;
            }
            let score = w.abs_diff(32);
            if best.is_none_or(|(_, _, s)| score < s) {
                best = Some((off as usize, len, score));
            }
        }
        if let Some((off, len, _)) = best {
            let hicon = CreateIconFromResourceEx(bytes[off..].as_ptr(), len, 1, 0x0003_0000, 0, 0, 0);
            if !hicon.is_null() {
                return hicon;
            }
        }
    }
    LoadIconW(std::ptr::null_mut(), IDI_APPLICATION)
}

unsafe fn show_menu(hwnd: HWND) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let open = wide("打开播放页");
    let manage = wide("打开后台管理");
    let data = wide("打开数据目录");
    let quit = wide("退出服务");
    AppendMenuW(menu, MF_STRING, IDM_OPEN, open.as_ptr());
    AppendMenuW(menu, MF_STRING, IDM_MANAGE, manage.as_ptr());
    AppendMenuW(menu, MF_STRING, IDM_DATA, data.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING, IDM_QUIT, quit.as_ptr());

    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    // 必须先把窗口提到前台，否则点击菜单外部时菜单不会消失。
    SetForegroundWindow(hwnd);
    TrackPopupMenu(
        menu,
        TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
        pt.x,
        pt.y,
        0,
        hwnd,
        std::ptr::null(),
    );
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);
}

unsafe fn shell_execute(target: &str, operation: &str) {
    let target = wide(target);
    let operation = wide(operation);
    ShellExecuteW(
        std::ptr::null_mut(),
        operation.as_ptr(),
        target.as_ptr(),
        std::ptr::null(),
        std::ptr::null(),
        SW_SHOWNORMAL,
    );
}

fn open_page(path: &str) {
    if let Some(state) = STATE.get() {
        unsafe {
            shell_execute(
                &format!("http://127.0.0.1:{}{}", state.port, path),
                "open",
            );
        }
    }
}

fn open_data_dir() {
    if let Some(state) = STATE.get() {
        unsafe {
            shell_execute(&state.root.display().to_string(), "explore");
        }
    }
}

fn quit() {
    if let Some(state) = STATE.get() {
        // 告诉 run.bat 这是主动退出，不要自动重启。
        let _ = std::fs::write(state.exe_dir.join("quit.flag"), b"quit");
    }
    std::process::exit(0);
}

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAY => {
            match (lparam as usize & 0xFFFF) as u32 {
                WM_LBUTTONDBLCLK => open_page("/"),
                WM_RBUTTONUP => show_menu(hwnd),
                _ => {}
            }
            0
        }
        WM_COMMAND => {
            match wparam & 0xFFFF {
                IDM_OPEN => open_page("/"),
                IDM_MANAGE => open_page("/manage.php"),
                IDM_DATA => open_data_dir(),
                IDM_QUIT => quit(),
                _ => {}
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
