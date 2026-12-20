//! 系统托盘图标、气泡提醒与原生右键菜单。

use crate::win::{to_wide_null, WM_APP_TRAY};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    LoadImageW, PostMessageW, SetForegroundWindow, SetWindowPos, ShowWindow, TrackPopupMenuEx,
    HICON, HWND_TOPMOST, ICONINFO, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED, MF_CHECKED, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, SWP_SHOWWINDOW, SW_HIDE, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_NULL,
};

const TRAY_ICON_ID: u32 = 1;

/// 托盘右键菜单命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    StartCapture,
    Record,
    PauseRecording,
    RecoverRecording,
    ManageRecordings,
    PinClipboard,
    ToggleAllPinsVisible,
    RestoreLastClosedPin,
    DisableAllClickThrough,
    OpenSettings,
    ToggleAutoStart,
    Exit,
}

pub(crate) fn tray_cmd_to_action(cmd: i32) -> Option<TrayAction> {
    match cmd {
        109 => Some(TrayAction::Record),
        110 => Some(TrayAction::PauseRecording),
        111 => Some(TrayAction::RecoverRecording),
        112 => Some(TrayAction::ManageRecordings),
        101 => Some(TrayAction::StartCapture),
        102 => Some(TrayAction::PinClipboard),
        103 => Some(TrayAction::ToggleAllPinsVisible),
        104 => Some(TrayAction::RestoreLastClosedPin),
        105 => Some(TrayAction::DisableAllClickThrough),
        106 => Some(TrayAction::OpenSettings),
        107 => Some(TrayAction::ToggleAutoStart),
        108 => Some(TrayAction::Exit),
        _ => None,
    }
}

/// 优先加载嵌入 PE 资源的多分辨率应用图标（ID=1）。
pub fn load_embedded_icon() -> Option<HICON> {
    unsafe {
        let hinst = GetModuleHandleW(None).ok()?;
        let handle = LoadImageW(
            hinst,
            PCWSTR(std::ptr::without_provenance(1usize)),
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE | LR_SHARED,
        )
        .ok()?;
        if handle.0.is_null() {
            None
        } else {
            Some(HICON(handle.0))
        }
    }
}

/// 加载应用图标：优先复用 PE 内嵌图标，缺失时代码生成 32x32 纸瓷白取景图钉图标。
pub fn create_app_icon() -> Result<HICON, String> {
    if let Some(hicon) = load_embedded_icon() {
        return Ok(hicon);
    }
    const SIZE: i32 = 32;
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIZE,
            biHeight: -SIZE,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let color_bmp: HBITMAP =
            CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
                .map_err(|e| format!("CreateDIBSection 失败: {e}"))?;
        if bits_ptr.is_null() {
            let _ = DeleteObject(color_bmp);
            return Err("CreateDIBSection 像素指针为空".to_string());
        }
        let pixels =
            std::slice::from_raw_parts_mut(bits_ptr as *mut u8, (SIZE * SIZE * 4) as usize);
        for y in 0..SIZE {
            for x in 0..SIZE {
                let fx = x as f32 + 0.5;
                let fy = y as f32 + 0.5;
                let dx = (fx - 16.0).abs() - 7.0;
                let dy = (fy - 16.0).abs() - 7.0;
                let dist = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - 8.0;
                let alpha = (0.75 - dist).clamp(0.0, 1.0);
                let border = dist >= -1.2;
                let (mut r, mut g, mut b) = if border {
                    (203.0_f32, 213.0_f32, 225.0_f32)
                } else {
                    (248.0_f32, 250.0_f32, 252.0_f32)
                };
                // 中心强调蓝圆点 + 取景框角标
                let center_d = (fx - 16.0).hypot(fy - 16.0);
                let in_corner = ((8.0..=13.0).contains(&fx) || (19.0..=24.0).contains(&fx))
                    && ((8.0..=10.2).contains(&fy) || (21.8..=24.0).contains(&fy))
                    || ((8.0..=13.0).contains(&fy) || (19.0..=24.0).contains(&fy))
                        && ((8.0..=10.2).contains(&fx) || (21.8..=24.0).contains(&fx));
                if (center_d <= 3.6 || in_corner) && alpha > 0.5 {
                    r = 37.0;
                    g = 99.0;
                    b = 235.0;
                }
                let idx = ((y * SIZE + x) * 4) as usize;
                pixels[idx] = b.round() as u8;
                pixels[idx + 1] = g.round() as u8;
                pixels[idx + 2] = r.round() as u8;
                pixels[idx + 3] = (alpha * 255.0).round() as u8;
            }
        }
        let mask_bmp: HBITMAP = CreateBitmap(SIZE, SIZE, 1, 1, None);
        let ii = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let hicon = CreateIconIndirect(&ii).map_err(|e| format!("CreateIconIndirect 失败: {e}"))?;
        let _ = DeleteObject(color_bmp);
        let _ = DeleteObject(mask_bmp);
        Ok(hicon)
    }
}

/// 托管的系统托盘图标（Drop 时自动卸载）。
pub struct TrayIcon {
    hwnd: HWND,
    hicon: HICON,
    owns_icon: bool,
}

impl TrayIcon {
    pub fn new(hwnd: HWND, hicon: HICON) -> Result<Self, String> {
        let owns_icon = load_embedded_icon().is_none_or(|shared| shared.0 != hicon.0);
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_APP_TRAY,
            hIcon: hicon,
            ..Default::default()
        };
        write_wide_fixed(&mut nid.szTip, "LumiPin 截图贴图与翻译");
        unsafe {
            if !Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
                return Err("创建系统托盘图标失败".to_string());
            }
        }
        Ok(Self {
            hwnd,
            hicon,
            owns_icon,
        })
    }

    /// 弹出系统托盘轻气泡提醒。
    pub fn show_balloon(&self, title: &str, msg: &str) {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_INFO | NIF_ICON,
            hIcon: self.hicon,
            dwInfoFlags: NIIF_INFO,
            ..Default::default()
        };
        write_wide_fixed(&mut nid.szInfoTitle, title);
        write_wide_fixed(&mut nid.szInfo, msg);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ICON_ID,
            ..Default::default()
        };
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            if self.owns_icon {
                let _ = DestroyIcon(self.hicon);
            }
        }
    }
}

fn write_wide_fixed(dst: &mut [u16], text: &str) {
    dst.fill(0);
    let wide: Vec<u16> = text.encode_utf16().collect();
    let n = wide.len().min(dst.len().saturating_sub(1));
    dst[..n].copy_from_slice(&wide[..n]);
}

/// 弹出托盘右键菜单并返回选中的命令。
pub fn show_tray_menu(
    hwnd: HWND,
    (capture_hotkey, pin_hotkey, record_label, pause_label, recover): (
        &str,
        &str,
        &str,
        Option<&str>,
        bool,
    ),
    auto_start: bool,
    pins_count: usize,
    pins_visible: bool,
    closed_history_count: usize,
    any_click_through: bool,
) -> Option<TrayAction> {
    unsafe {
        let hmenu = CreatePopupMenu().ok()?;
        let cap_label = to_wide_null(&format!("截屏\t{capture_hotkey}"));
        let pin_label = to_wide_null(&format!("贴图\t{pin_hotkey}"));
        let toggle_label = to_wide_null(if pins_visible {
            "隐藏全部贴图"
        } else {
            "显示全部贴图"
        });
        let restore_label = to_wide_null(&format!("恢复最近关闭贴图 ({closed_history_count})"));
        let passthrough_label = to_wide_null("取消全部贴图鼠标穿透");
        let settings_label = to_wide_null("设置...");
        let autostart_label = to_wide_null("开机自启");
        let exit_label = to_wide_null("退出 LumiPin");

        let _ = AppendMenuW(hmenu, MF_STRING, 101, PCWSTR(cap_label.as_ptr()));
        let _ = AppendMenuW(
            hmenu,
            MF_STRING,
            109,
            PCWSTR(to_wide_null(record_label).as_ptr()),
        );
        if let Some(label) = pause_label {
            let _ = AppendMenuW(hmenu, MF_STRING, 110, PCWSTR(to_wide_null(label).as_ptr()));
        }
        if recover {
            let _ = AppendMenuW(
                hmenu,
                MF_STRING,
                111,
                PCWSTR(to_wide_null("恢复未保存录屏").as_ptr()),
            );
            let _ = AppendMenuW(
                hmenu,
                MF_STRING,
                112,
                PCWSTR(to_wide_null("管理暂存录屏…").as_ptr()),
            );
        }
        let _ = AppendMenuW(hmenu, MF_STRING, 102, PCWSTR(pin_label.as_ptr()));
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());

        let toggle_flags = if pins_count == 0 {
            MF_STRING | MF_GRAYED
        } else {
            MF_STRING
        };
        let _ = AppendMenuW(hmenu, toggle_flags, 103, PCWSTR(toggle_label.as_ptr()));

        let restore_flags = if closed_history_count == 0 {
            MF_STRING | MF_GRAYED
        } else {
            MF_STRING
        };
        let _ = AppendMenuW(hmenu, restore_flags, 104, PCWSTR(restore_label.as_ptr()));

        let pass_flags = if !any_click_through {
            MF_STRING | MF_GRAYED
        } else {
            MF_STRING
        };
        let _ = AppendMenuW(hmenu, pass_flags, 105, PCWSTR(passthrough_label.as_ptr()));

        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(hmenu, MF_STRING, 106, PCWSTR(settings_label.as_ptr()));
        let auto_flags = if auto_start {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        };
        let _ = AppendMenuW(hmenu, auto_flags, 107, PCWSTR(autostart_label.as_ptr()));
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(hmenu, MF_STRING, 108, PCWSTR(exit_label.as_ptr()));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // Win11 下对 0x0 不可见窗直接 SetForegroundWindow 容易被拦截，先将 1x1 全透明工具宿主窗置于光标处再激活。
        let _ = SetWindowPos(hwnd, HWND_TOPMOST, pt.x, pt.y, 1, 1, SWP_SHOWWINDOW);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenuEx(
            hmenu,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_LEFTALIGN | TPM_BOTTOMALIGN).0,
            pt.x,
            pt.y,
            hwnd,
            None,
        )
        .0;
        // 遵循 Win32 托盘规范补发 WM_NULL 并立刻隐藏 1x1 透明宿主窗。
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = ShowWindow(hwnd, SW_HIDE);
        let _ = DestroyMenu(hmenu);
        tray_cmd_to_action(cmd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tray_cmd_mapping() {
        assert_eq!(tray_cmd_to_action(101), Some(TrayAction::StartCapture));
        assert_eq!(tray_cmd_to_action(102), Some(TrayAction::PinClipboard));
        assert_eq!(
            tray_cmd_to_action(105),
            Some(TrayAction::DisableAllClickThrough)
        );
        assert_eq!(tray_cmd_to_action(108), Some(TrayAction::Exit));
        assert_eq!(tray_cmd_to_action(112), Some(TrayAction::ManageRecordings));
        assert_eq!(tray_cmd_to_action(999), None);
    }
}
