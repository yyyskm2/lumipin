//! 只读对照窗口。复用原有译文，不请求网络。
use super::{enumerate_virtual_desktop, to_wide_null};
use windows::core::{w, PCWSTR};
use windows::Win32::{
    Foundation::{HWND, LPARAM, POINT, WPARAM},
    Graphics::Gdi::{GetStockObject, DEFAULT_GUI_FONT},
    UI::{
        Input::KeyboardAndMouse::{GetKeyState, SetFocus},
        WindowsAndMessaging::*,
    },
};

pub fn show(owner: HWND, text: &str, bilingual: bool) {
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let desktop = enumerate_virtual_desktop();
        let Some(mon) = desktop.monitor_at(crate::coords::PointPx::new(pt.x, pt.y)) else {
            return;
        };
        let area = mon.work_area_px;
        let width = (650. * mon.scale_factor()) as i32;
        let height = (560. * mon.scale_factor()) as i32;
        let (width, height) = (width.min(area.width()), height.min(area.height()));
        let title = if bilingual {
            w!("LumiPin · 双语对照    Ctrl+A 全选    Esc 返回")
        } else {
            w!("LumiPin · 译文    Ctrl+A 全选    Esc 返回")
        };
        let Ok(window) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("STATIC"),
            title,
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN,
            area.left + (area.width() - width) / 2,
            area.top + (area.height() - height) / 2,
            width,
            height,
            owner,
            None,
            None,
            None,
        ) else {
            return;
        };
        let mut r = windows::Win32::Foundation::RECT::default();
        let _ = GetClientRect(window, &mut r);
        let value = to_wide_null(&text.replace("\r\n", "\n").replace('\n', "\r\n"));
        if let Ok(edit) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            PCWSTR(value.as_ptr()),
            WS_CHILD
                | WS_VISIBLE
                | WS_VSCROLL
                | WINDOW_STYLE((ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32),
            0,
            0,
            r.right,
            r.bottom,
            window,
            None,
            None,
            None,
        ) {
            let _ = SendMessageW(
                edit,
                WM_SETFONT,
                WPARAM(GetStockObject(DEFAULT_GUI_FONT).0 as usize),
                LPARAM(1),
            );
            let _ = SendMessageW(edit, 0xd3, WPARAM(3), LPARAM(16 | (16 << 16)));
            let _ = ShowWindow(window, SW_SHOW);
            let _ = SetFocus(edit);
            let mut msg = MSG::default();
            while IsWindow(window).as_bool() {
                let result = GetMessageW(&mut msg, None, 0, 0);
                if result.0 <= 0 {
                    if result.0 == 0 {
                        PostQuitMessage(msg.wParam.0 as i32);
                    }
                    break;
                }
                if msg.message == WM_KEYDOWN && msg.hwnd == edit {
                    if msg.wParam.0 == 27 {
                        break;
                    }
                    if msg.wParam.0 == 65 && GetKeyState(17) < 0 {
                        let _ = SendMessageW(edit, 0xb1, WPARAM(0), LPARAM(-1));
                        continue;
                    }
                }
                if msg.message == WM_LBUTTONDOWN && msg.hwnd != edit && msg.hwnd != window {
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if IsWindow(window).as_bool() {
            let _ = DestroyWindow(window);
        }
        let _ = SetForegroundWindow(owner);
    }
}
