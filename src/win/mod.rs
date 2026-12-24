//! Windows 11 原生子系统模块汇总与多显示器枚举。

pub mod clipboard;
pub mod jobs;

/// 每次成功的 COM 初始化都由同线程的守卫配对释放（包括 S_FALSE）；
/// 若当前线程已初始化为另一套间模式（`RPC_E_CHANGED_MODE`），安全复用现有套间且不误调 `CoUninitialize`。
pub(crate) struct ComGuard {
    should_uninit: bool,
    _not_send: std::marker::PhantomData<*mut ()>,
}
impl ComGuard {
    pub fn enter(mode: windows::Win32::System::Com::COINIT) -> Result<Self, String> {
        let hr = unsafe { windows::Win32::System::Com::CoInitializeEx(None, mode) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
                _not_send: std::marker::PhantomData,
            })
        } else if hr == windows::Win32::Foundation::RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
                _not_send: std::marker::PhantomData,
            })
        } else {
            Err(format!("COM 初始化失败：{hr}"))
        }
    }
}
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { windows::Win32::System::Com::CoUninitialize() }
        }
    }
}
pub mod gpu;
pub mod hotkey;
pub mod overlay;
pub mod scroll_ui;
pub mod settings_dialog;
pub mod text_input;
pub(crate) mod toolbar;
pub mod toolbar_icons;
pub mod tray;

use crate::coords::{MonitorInfo, RectPx, VirtualDesktop};
use windows::Win32::Foundation::{BOOL, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::UI::HiDpi::{
    GetDpiForMonitor, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

/// 自定义应用窗口消息常量（集中管理，杜绝冲突）。
pub const WM_APP_TRAY: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;
pub const WM_APP_UIA_HIT: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 2;
pub const WM_APP_OCR_READY: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 3;
pub const WM_APP_TRANSLATE_READY: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 4;
pub const WM_APP_WAKE_EXISTING: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 5;
pub const WM_APP_SCROLL_TICK: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 6;
pub const WM_APP_PIN_EVENT: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 7;
pub const WM_APP_WAKE_LOOP: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 8;

/// 将 Rust UTF-8 字符串转为以空字符结尾的 UTF-16 切片。
pub fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// 进程启动时双重声明 Per-Monitor V2 DPI Awareness。
pub fn enable_per_monitor_dpi_v2() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// 枚举当前所有活动显示器的物理像素边界、工作区及独立有效 DPI。
pub fn enumerate_virtual_desktop() -> VirtualDesktop {
    let mut monitors: Vec<MonitorInfo> = Vec::new();
    unsafe extern "system" fn enum_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rc: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let list = &mut *(data.0 as *mut Vec<MonitorInfo>);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut info).as_bool() {
            let mut dpi_x: u32 = 96;
            let mut dpi_y: u32 = 96;
            let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
            list.push(MonitorInfo {
                bounds_px: RectPx::new(
                    info.rcMonitor.left,
                    info.rcMonitor.top,
                    info.rcMonitor.right,
                    info.rcMonitor.bottom,
                ),
                work_area_px: RectPx::new(
                    info.rcWork.left,
                    info.rcWork.top,
                    info.rcWork.right,
                    info.rcWork.bottom,
                ),
                dpi: dpi_x.max(96),
                is_primary: (info.dwFlags & MONITORINFOF_PRIMARY) != 0,
            });
        }
        BOOL(1)
    }

    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_proc),
            LPARAM(&mut monitors as *mut Vec<MonitorInfo> as isize),
        );
    }
    VirtualDesktop::from_monitors(monitors)
}

#[cfg(test)]
mod tests {
    use super::ComGuard;
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED};

    #[test]
    fn com_guard_handles_reentry_and_changed_mode() {
        std::thread::spawn(|| {
            let g1 = ComGuard::enter(COINIT_APARTMENTTHREADED).expect("首次 STA 初始化应成功");
            assert!(g1.should_uninit);
            let g2 = ComGuard::enter(COINIT_APARTMENTTHREADED).expect("同模式重入应成功");
            assert!(g2.should_uninit);
            let g3 = ComGuard::enter(COINIT_MULTITHREADED)
                .expect("跨模式 RPC_E_CHANGED_MODE 应安全复用且不报错");
            assert!(!g3.should_uninit);
            drop(g3);
            drop(g2);
            drop(g1);
            // 外层 STA 对称释放后，同线程应能重新以 MTA 初始化
            let g4 = ComGuard::enter(COINIT_MULTITHREADED).expect("释放后应可重新以 MTA 初始化");
            assert!(g4.should_uninit);
        })
        .join()
        .unwrap();
    }
}

pub(crate) mod reader;
