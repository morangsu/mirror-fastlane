//! 轻量启动提示（toast）：屏幕右上角无边框小窗，不抢焦点，4.5 秒自动消失，点击可立即关闭。
//!
//! 不走系统通知中心（`platform::show_toast` 依赖 PowerShell 的 AUMID，容易被勿扰/通知设置吞掉），
//! 由 exe 自己绘制，保证双击后用户能看到「服务已启动 / 已在后台运行」的反馈。

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::Once;
use std::thread;

use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateRoundRectRgn, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint,
    FillRect, SelectObject, SetBkMode, SetTextColor, SetWindowRgn, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    DEFAULT_CHARSET, DEFAULT_PITCH, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
    FW_BOLD, FW_NORMAL, OUT_DEFAULT_PRECIS, PAINTSTRUCT, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, LoadCursorW,
    PostQuitMessage, RegisterClassExW, SetLayeredWindowAttributes, SetProcessDPIAware, SetTimer,
    ShowWindow, SystemParametersInfoW, TranslateMessage, CS_HREDRAW, CS_VREDRAW, IDC_ARROW, LWA_ALPHA,
    MSG, SPI_GETWORKAREA, SW_SHOWNOACTIVATE, WM_CREATE, WM_DESTROY, WM_LBUTTONDOWN, WM_PAINT, WM_TIMER,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::platform::wide;

const CLASS_NAME: &str = "MirrorFastlaneToast";
const TOAST_W: i32 = 380;
const TOAST_H: i32 = 86;
const TOAST_MS: u32 = 4500;

thread_local! {
    /// 窗口过程与创建线程在同一线程，标题/正文放线程局部即可（UTF-16，含结尾 0）
    static TEXT: RefCell<(Vec<u16>, Vec<u16>)> = RefCell::new((Vec::new(), Vec::new()));
}

static REGISTER: Once = Once::new();

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

unsafe fn draw_line(hdc: *mut c_void, text: &[u16], top: i32, bottom: i32, px: i32, bold: bool, color: COLORREF) {
    let face = wide("Microsoft YaHei UI");
    let weight = if bold { FW_BOLD } else { FW_NORMAL };
    let font = CreateFontW(
        px,
        0,
        0,
        0,
        weight as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        OUT_DEFAULT_PRECIS as u32,
        CLIP_DEFAULT_PRECIS as u32,
        CLEARTYPE_QUALITY as u32,
        DEFAULT_PITCH as u32,
        face.as_ptr(),
    );
    let old = if font.is_null() { std::ptr::null_mut() } else { SelectObject(hdc, font as _) };
    SetTextColor(hdc, color);
    let mut rc = RECT { left: 22, top, right: TOAST_W - 18, bottom };
    DrawTextW(
        hdc,
        text.as_ptr(),
        -1,
        &mut rc,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
    );
    if !font.is_null() {
        if !old.is_null() {
            SelectObject(hdc, old);
        }
        DeleteObject(font as _);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            SetTimer(hwnd, 1, TOAST_MS, None);
            0
        }
        WM_TIMER => {
            DestroyWindow(hwnd);
            0
        }
        WM_LBUTTONDOWN => {
            DestroyWindow(hwnd);
            0
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !hdc.is_null() {
                let rc = RECT { left: 0, top: 0, right: TOAST_W, bottom: TOAST_H };
                let bg = CreateSolidBrush(rgb(30, 34, 41));
                FillRect(hdc, &rc, bg);
                DeleteObject(bg as _);
                // 左侧细色条，和扩展的蓝色主题呼应
                let bar = RECT { left: 0, top: 0, right: 5, bottom: TOAST_H };
                let accent = CreateSolidBrush(rgb(47, 129, 247));
                FillRect(hdc, &bar, accent);
                DeleteObject(accent as _);
                SetBkMode(hdc, TRANSPARENT as i32);
                TEXT.with(|t| {
                    let t = t.borrow();
                    draw_line(hdc, &t.0, 12, 42, -19, true, rgb(255, 255, 255));
                    draw_line(hdc, &t.1, 42, 74, -14, false, rgb(170, 178, 190));
                });
                EndPaint(hwnd, &ps);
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

/// 在当前线程弹出提示并阻塞到它关闭（约 4.5 秒或点击）。
pub fn show_blocking(title: &str, body: &str) {
    TEXT.with(|t| {
        *t.borrow_mut() = (wide(title), wide(body));
    });
    REGISTER.call_once(|| unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let class = wide(CLASS_NAME);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&wc);
    });
    unsafe {
        // 让 1px 就是 1 物理像素，高分屏下文字不发虚（只影响本进程，服务本身无窗口）
        SetProcessDPIAware();
        let hinst = GetModuleHandleW(std::ptr::null());
        let class = wide(CLASS_NAME);
        let title_w = wide(title);
        let mut work: RECT = std::mem::zeroed();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut RECT as *mut c_void, 0);
        // 放在右上角：右下角是系统通知/其它应用 toast 的堆叠区，避免互相遮挡
        let x = (work.right - TOAST_W - 18).max(work.left);
        let y = (work.top + 18).max(work.top);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            class.as_ptr(),
            title_w.as_ptr(),
            WS_POPUP,
            x,
            y,
            TOAST_W,
            TOAST_H,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return;
        }
        SetLayeredWindowAttributes(hwnd, 0, 244, LWA_ALPHA);
        let rgn = CreateRoundRectRgn(0, 0, TOAST_W + 1, TOAST_H + 1, 16, 16);
        if !rgn.is_null() {
            SetWindowRgn(hwnd, rgn, 1);
        }
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// 后台线程弹出提示，不阻塞调用方（随进程退出或被关闭）。
pub fn show(title: &str, body: &str) {
    let title = title.to_string();
    let body = body.to_string();
    let _ = thread::Builder::new()
        .name("mfl-toast".into())
        .spawn(move || show_blocking(&title, &body));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb_is_colorref_bgr() {
        assert_eq!(rgb(0x11, 0x22, 0x33), 0x0033_2211);
    }
}
