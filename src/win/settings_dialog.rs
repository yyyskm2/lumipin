//! 按需创建、关闭即销毁的 Win11 Lumina 浅色双缓冲设置中心。
//!
//! - Win11 浅色标题栏 + 圆角窗口 + 左侧分类导航 + 纯白卡片分组布局。
//! - 窗口创建阶段隐藏并开启 `WS_CLIPCHILDREN`，`WM_PAINT` 采用 GDI 内存双缓冲，零闪烁、零逐控件绘制感。
//! - 按所选 OCR / 翻译引擎动态联动显隐相关配置区，异步 API 连通性测试与 RapidOCR 模型一键下载。

use crate::config::{
    resolve_default_save_dir, AppConfig, CustomApiConfig, OcrEngineKind, RapidOcrAccelerator,
    RapidOcrModelTier, TranslateEngineKind,
};
use crate::coords::PointPx;
use crate::ocr::rapid_ocr::{
    default_runtime_dir, download_runtime_and_models, inspect_status, unload_cached_engine,
};
use crate::translate::http::CurrentTransport;
use crate::translate::openai_compat::test_openai_connection;
use crate::translate::{SOURCE_LANGUAGES, TARGET_LANGUAGES};
use crate::win::hotkey::parse_hotkey;
use crate::win::jobs::{Generation, TRANSLATE};
use crate::win::{enumerate_virtual_desktop, to_wide_null, WM_APP_TRANSLATE_READY};
use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::{mpsc, Arc};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
    CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, Ellipse, EndPaint, FillRect,
    GetStockObject, InvalidateRect, RoundRect, SelectObject, SetBkColor, SetBkMode, SetTextColor,
    DT_CENTER, DT_LEFT, DT_SINGLELINE, DT_VCENTER, HBRUSH, HDC, HFONT, HGDIOBJ, HPEN, NULL_PEN,
    PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_DISABLED, ODS_SELECTED, WM_MOUSELEAVE};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetCursorPos,
    GetMessageW, GetWindowTextLengthW, GetWindowTextW, IsDialogMessageW, LoadCursorW, MessageBoxW,
    PostMessageW, RegisterClassW, SendMessageW, SetWindowTextW, ShowWindow, TranslateMessage,
    BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_OWNERDRAW, CBN_SELCHANGE, CBS_DROPDOWNLIST,
    CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, CB_SETITEMHEIGHT, EN_KILLFOCUS, EN_SETFOCUS,
    ES_AUTOHSCROLL, ES_PASSWORD, HMENU, IDC_ARROW, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MSG,
    SW_HIDE, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN,
    WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC, WM_DRAWITEM, WM_ERASEBKGND,
    WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_PAINT, WM_SETFONT, WNDCLASSW, WS_CAPTION, WS_CHILD,
    WS_CLIPCHILDREN, WS_SYSMENU, WS_TABSTOP, WS_VSCROLL,
};

const SETTINGS_CLASS: &str = "LumiPin_LuminaSettingsClass";

// Lumina 浅色主题色板（RGB -> COLORREF 0x00BBGGRR）
const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

const COL_SIDEBAR: COLORREF = rgb(243, 245, 249); // #F3F5F9
const COL_BG: COLORREF = rgb(248, 250, 252); // #F8FAFC
const COL_CARD: COLORREF = rgb(255, 255, 255); // #FFFFFF
const COL_CARD_BORDER: COLORREF = rgb(226, 232, 240); // #E2E8F0
const COL_INPUT_BG: COLORREF = rgb(248, 250, 252); // #F8FAFC
const COL_INPUT_FOCUS_BG: COLORREF = rgb(255, 255, 255); // #FFFFFF
const COL_INPUT_BORDER: COLORREF = rgb(203, 213, 225); // #CBD5E1
const COL_DIVIDER: COLORREF = rgb(226, 232, 240); // #E2E8F0
const COL_TEXT_PRIMARY: COLORREF = rgb(15, 23, 42); // #0F172A
const COL_TEXT_MUTED: COLORREF = rgb(100, 116, 139); // #64748B
const COL_TEXT_ON_ACCENT: COLORREF = rgb(255, 255, 255); // #FFFFFF
const COL_ACCENT: COLORREF = rgb(37, 99, 235); // #2563EB
const COL_ACCENT_PRESSED: COLORREF = rgb(29, 78, 216); // #1D4ED8
const COL_NAV_ACTIVE: COLORREF = rgb(232, 240, 254); // #E8F0FE
const COL_NAV_HOVER: COLORREF = rgb(235, 239, 246); // #EBEFF6
const COL_BTN_SEC: COLORREF = rgb(255, 255, 255); // #FFFFFF
const COL_BTN_SEC_PRESSED: COLORREF = rgb(241, 245, 249); // #F1F5F9
const COL_DANGER_BG: COLORREF = rgb(254, 242, 242); // #FEF2F2
const COL_DANGER_BORDER: COLORREF = rgb(252, 165, 165); // #FCA5A5
const COL_DANGER_TEXT: COLORREF = rgb(220, 38, 38); // #DC2626
const COL_OK: COLORREF = rgb(16, 185, 129); // #10B981
const COL_WARN: COLORREF = rgb(245, 158, 11); // #F59E0B

const SIDEBAR_W: i32 = 166;
const FOOTER_H: i32 = 58;

// 控件 ID 定义
const ID_RECORD: i32 = 1101;
const ID_PAUSE: i32 = 1102;
const ID_REC_SAVE: i32 = 1103;
const ID_EDIT_HK_TRANSLATE: i32 = 1099;
const ID_EDIT_HK_CAP: i32 = 1001;
const ID_EDIT_HK_PIN: i32 = 1002;
const ID_EDIT_HK_TOGGLE: i32 = 1003;
const ID_CHK_AUTOSTART: i32 = 1004;
const ID_CHK_PIN_LOCAL_OCR: i32 = 1005;
const ID_EDIT_SAVE_DIR: i32 = 1006;
const ID_BTN_OPEN_SAVE_DIR: i32 = 1007;

const ID_CMB_SRC_LANG: i32 = 1010;
const ID_CMB_DST_LANG: i32 = 1011;

const ID_CMB_OCR_ENGINE: i32 = 1020;
const ID_CMB_RAPID_TIER: i32 = 1024;
const ID_CMB_RAPID_ACCEL: i32 = 1025;
const ID_LBL_RAPID_STATUS: i32 = 1026;
const ID_BTN_DOWNLOAD_RAPID: i32 = 1027;
const ID_BTN_OPEN_RAPID_DIR: i32 = 1028;
const ID_LBL_WINRT_HINT: i32 = 1029;
const ID_EDIT_OCR_URL: i32 = 1021;
const ID_EDIT_OCR_MODEL: i32 = 1022;
const ID_EDIT_OCR_KEY: i32 = 1023;

const ID_CMB_TRANS_ENGINE: i32 = 1030;
const ID_CHK_FALLBACK_FREE: i32 = 1031;
const ID_EDIT_TRANS_URL: i32 = 1032;
const ID_EDIT_TRANS_MODEL: i32 = 1033;
const ID_EDIT_TRANS_KEY: i32 = 1034;
const ID_BTN_TEST_TRANS: i32 = 1035;
const ID_LBL_TRANS_FREE_HINT: i32 = 1036;

const ID_BROWSE: i32 = 1120;
const ID_SHOW_OCR: i32 = 1121;
const ID_SHOW_TRANS: i32 = 1122;
const ID_RESET_KEYS: i32 = 1123;
const ID_TEST_OCR: i32 = 1124;
const ID_BTN_SAVE: i32 = 1090;
const ID_BTN_CANCEL: i32 = 1091;
const ID_BTN_EXIT_APP: i32 = 1092;

const WM_APP_RAPID_DL_EVENT: u32 = 0x8000 + 88;

/// 设置窗口交互结果。
#[derive(Debug, Clone)]
pub enum SettingsDialogOutcome {
    Saved(Box<AppConfig>),
    Cancelled,
    ExitApp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavTab {
    General = 0,
    Keys,
    Ocr,
    Translate,
    Record,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CtrlGroup {
    Footer,
    General,
    Keys,
    Record,
    OcrCommon,
    OcrRapid,
    OcrWinRt,
    OcrApi,
    TransCommon,
    TransFree,
    TransApi,
}

#[derive(Clone, Copy)]
struct CtrlEntry {
    id: i32,
    hwnd: HWND,
    group: CtrlGroup,
    muted: bool,
    is_edit: bool,
    is_combo: bool,
    bounds: [i32; 4],
}

/// 计算无边框 `EDIT` 控件在统一圆角外壳内的居中像素区域，避免文本压到圆角边框。
fn edit_inner_rect(bounds: [i32; 4], dpi_scale: f32) -> [i32; 4] {
    let s = |v: i32| ((v as f32) * dpi_scale).round() as i32;
    let [x, y, w, h] = bounds.map(s);
    let pad_x = (8.0 * dpi_scale).round().max(4.0) as i32;
    let inner_w = (w - pad_x * 2).max(16);
    let line_h = (16.0 * dpi_scale).round().max(12.0) as i32;
    let inner_h = line_h.min((h - 4).max(12));
    let pad_y = ((h - inner_h) / 2).max(2);
    [x + pad_x, y + pad_y, inner_w, inner_h]
}

fn is_ctrl_visible(group: CtrlGroup, active_tab: NavTab, ocr_idx: usize, tr_idx: usize) -> bool {
    match group {
        CtrlGroup::Footer => true,
        CtrlGroup::Keys => active_tab == NavTab::Keys,
        CtrlGroup::Record => active_tab == NavTab::Record,
        CtrlGroup::General => active_tab == NavTab::General,
        CtrlGroup::OcrCommon => active_tab == NavTab::Ocr,
        CtrlGroup::OcrRapid => active_tab == NavTab::Ocr && ocr_idx == 0,
        CtrlGroup::OcrWinRt => active_tab == NavTab::Ocr && ocr_idx == 1,
        CtrlGroup::OcrApi => active_tab == NavTab::Ocr && (ocr_idx == 2 || ocr_idx == 3),
        CtrlGroup::TransCommon => active_tab == NavTab::Translate,
        CtrlGroup::TransFree => active_tab == NavTab::Translate && tr_idx == 0,
        CtrlGroup::TransApi => active_tab == NavTab::Translate && tr_idx == 1,
    }
}

#[test]
fn edit_inner_rect_stays_inside_rounded_frame() {
    for scale in [1.0_f32, 1.25, 1.5, 2.0] {
        let outer = [100, 114, 248, 26];
        let [ix, iy, iw, ih] = edit_inner_rect(outer, scale);
        let ox = (outer[0] as f32 * scale).round() as i32;
        let oy = (outer[1] as f32 * scale).round() as i32;
        let ow = (outer[2] as f32 * scale).round() as i32;
        let oh = (outer[3] as f32 * scale).round() as i32;
        assert!(ix > ox && ix + iw < ox + ow);
        assert!(iy >= oy + 2 && iy + ih <= oy + oh - 2);
    }
}

const HOTKEYS: [i32; 6] = [
    ID_EDIT_HK_CAP,
    ID_EDIT_HK_PIN,
    ID_EDIT_HK_TOGGLE,
    ID_EDIT_HK_TRANSLATE,
    ID_RECORD,
    ID_PAUSE,
];
fn form_values(controls: &[CtrlEntry]) -> Vec<String> {
    controls
        .iter()
        .filter_map(|c| match c.id {
            ID_EDIT_HK_CAP | ID_EDIT_HK_PIN | ID_EDIT_HK_TOGGLE | ID_EDIT_HK_TRANSLATE
            | ID_RECORD | ID_PAUSE | ID_EDIT_SAVE_DIR | ID_EDIT_OCR_URL | ID_EDIT_OCR_KEY
            | ID_EDIT_OCR_MODEL | ID_EDIT_TRANS_URL | ID_EDIT_TRANS_KEY | ID_EDIT_TRANS_MODEL => {
                Some(get_ctrl_text(controls, c.id))
            }
            ID_CMB_SRC_LANG | ID_CMB_DST_LANG | ID_CMB_OCR_ENGINE | ID_CMB_RAPID_ACCEL
            | ID_CMB_RAPID_TIER | ID_CMB_TRANS_ENGINE => {
                Some(get_combobox_idx(controls, c.id).to_string())
            }
            ID_CHK_AUTOSTART
            | ID_CHK_PIN_LOCAL_OCR
            | ID_CHK_FALLBACK_FREE
            | ID_REC_SAVE
            | 1125..=1127 => Some(get_checkbox(controls, c.id).to_string()),
            _ => None,
        })
        .collect()
}
unsafe fn discard_changes(owner: HWND) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::*;
    let values = form_values(&handles());
    let changed = DIALOG_STATE.with(|c| {
        c.try_borrow()
            .ok()
            .is_some_and(|g| g.as_ref().is_some_and(|d| d.baseline != values))
    });
    !changed
        || MessageBoxW(
            owner,
            windows::core::w!("有尚未保存的设置，要放弃修改吗？"),
            windows::core::w!("LumiPin"),
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONQUESTION,
        ) == IDYES
}
fn handles() -> Vec<CtrlEntry> {
    DIALOG_STATE.with(|s| {
        s.try_borrow()
            .ok()
            .and_then(|g| g.as_ref().map(|st| st.controls.clone()))
            .unwrap_or_default()
    })
}
unsafe fn set_value(hwnd: HWND, text: &str) {
    let _ = SetWindowTextW(hwnd, PCWSTR(to_wide_null(text).as_ptr()));
}
unsafe fn browse_folder(owner: HWND) -> Option<String> {
    use windows::Win32::System::Com::*;
    use windows::Win32::UI::Shell::*;
    let _com = crate::win::ComGuard::enter(COINIT_APARTMENTTHREADED).ok()?;
    let picker: IFileOpenDialog =
        CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
    picker
        .SetOptions(FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST)
        .ok()?;
    picker.Show(owner).ok()?;
    let path = picker
        .GetResult()
        .ok()?
        .GetDisplayName(SIGDN_FILESYSPATH)
        .ok()?;
    let result = path.to_string().ok();
    CoTaskMemFree(Some(path.0.cast()));
    result
}
unsafe fn settings_key(owner: HWND, msg: &MSG) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
    use windows::Win32::UI::WindowsAndMessaging::{GetDlgCtrlID, WM_KEYDOWN, WM_SYSKEYDOWN};
    if !matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN) {
        return false;
    }
    if msg.hwnd != owner
        && !windows::Win32::UI::WindowsAndMessaging::IsChild(owner, msg.hwnd).as_bool()
    {
        return false;
    }
    let down = |vk| GetKeyState(vk) < 0;
    let vk = msg.wParam.0 as u32;
    if vk == 9 && down(17) {
        DIALOG_STATE.with(|s| {
            if let Some(d) = s.borrow_mut().as_mut() {
                d.active_tab = TABS[(d.active_tab as usize + if down(16) { 4 } else { 1 }) % 5];
            }
        });
        sync_visibility_detached(owner);
        return true;
    }
    let id = GetDlgCtrlID(msg.hwnd);
    if vk == 115 && down(18) {
        return false;
    }
    if HOTKEYS.contains(&id) && vk != 9 && vk != 27 && !(vk == 13 && !down(17) && !down(18)) {
        if vk == 8 && matches!(id, ID_RECORD | ID_PAUSE) {
            set_value(msg.hwnd, "");
            return true;
        }
        let mods = down(18) as u32
            | (down(17) as u32) << 1
            | (down(16) as u32) << 2
            | ((down(91) || down(92)) as u32) << 3;
        let key = crate::win::hotkey::format_hotkey(mods, vk);
        if parse_hotkey(&key).is_ok() {
            set_value(msg.hwnd, &key);
        }
        return true;
    }
    if vk == 27 || (vk == 83 && down(17)) {
        let cmd = if vk == 27 { ID_BTN_CANCEL } else { ID_BTN_SAVE };
        let _ = PostMessageW(owner, WM_COMMAND, WPARAM(cmd as usize), LPARAM(0));
        return true;
    }
    false
}

struct PendingBox {
    title: String,
    body: String,
    is_err: bool,
}

// 下载跨设置窗口存活。消息只发送给当前接管进度的窗口。
thread_local! {
    static DETACHED_DOWNLOAD: RefCell<Option<mpsc::Receiver<RapidDlEvent>>>=const{RefCell::new(None)};
}
static DL_WINDOW: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
fn notify_download() {
    let target = DL_WINDOW.load(std::sync::atomic::Ordering::Acquire);
    if target != 0 {
        unsafe {
            let _ = PostMessageW(
                HWND(target as *mut c_void),
                WM_APP_RAPID_DL_EVENT,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}
enum RapidDlEvent {
    Progress(String),
    Done(Result<String, String>),
}

struct ThemeGdi {
    font_body: HFONT,
    font_title: HFONT,
    font_section: HFONT,
    font_small: HFONT,
    br_sidebar: HBRUSH,
    br_bg: HBRUSH,
    br_card: HBRUSH,
    br_input: HBRUSH,
    br_input_focus: HBRUSH,
    br_divider: HBRUSH,
    br_nav_active: HBRUSH,
    br_nav_hover: HBRUSH,
    br_accent: HBRUSH,
    br_accent_pressed: HBRUSH,
    br_btn_sec: HBRUSH,
    br_btn_sec_pressed: HBRUSH,
    br_danger: HBRUSH,
    pen_card_border: HPEN,
    pen_input_border: HPEN,
    pen_input_focus: HPEN,
    pen_divider: HPEN,
    pen_danger: HPEN,
    pen_accent: HPEN,
}

impl ThemeGdi {
    unsafe fn new(dpi_scale: f32) -> Self {
        let s = |v: i32| ((v as f32) * dpi_scale).round() as i32;
        let face = to_wide_null("Microsoft YaHei UI");
        let mk_font = |pt: i32, weight: i32| -> HFONT {
            CreateFontW(
                -s(pt),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                1,
                0,
                0,
                5,
                0,
                PCWSTR(face.as_ptr()),
            )
        };
        Self {
            font_body: mk_font(13, 400),
            font_title: mk_font(18, 600),
            font_section: mk_font(13, 600),
            font_small: mk_font(12, 400),
            br_sidebar: CreateSolidBrush(COL_SIDEBAR),
            br_bg: CreateSolidBrush(COL_BG),
            br_card: CreateSolidBrush(COL_CARD),
            br_input: CreateSolidBrush(COL_INPUT_BG),
            br_input_focus: CreateSolidBrush(COL_INPUT_FOCUS_BG),
            br_divider: CreateSolidBrush(COL_DIVIDER),
            br_nav_active: CreateSolidBrush(COL_NAV_ACTIVE),
            br_nav_hover: CreateSolidBrush(COL_NAV_HOVER),
            br_accent: CreateSolidBrush(COL_ACCENT),
            br_accent_pressed: CreateSolidBrush(COL_ACCENT_PRESSED),
            br_btn_sec: CreateSolidBrush(COL_BTN_SEC),
            br_btn_sec_pressed: CreateSolidBrush(COL_BTN_SEC_PRESSED),
            br_danger: CreateSolidBrush(COL_DANGER_BG),
            pen_card_border: CreatePen(PS_SOLID, 1, COL_CARD_BORDER),
            pen_input_border: CreatePen(PS_SOLID, 1, COL_INPUT_BORDER),
            pen_input_focus: CreatePen(
                PS_SOLID,
                (1.5 * dpi_scale).round().max(1.0) as i32,
                COL_ACCENT,
            ),
            pen_divider: CreatePen(PS_SOLID, 1, COL_DIVIDER),
            pen_danger: CreatePen(PS_SOLID, 1, COL_DANGER_BORDER),
            pen_accent: CreatePen(PS_SOLID, 1, COL_ACCENT),
        }
    }

    unsafe fn dispose(&self) {
        for obj in [
            HGDIOBJ(self.font_body.0),
            HGDIOBJ(self.font_title.0),
            HGDIOBJ(self.font_section.0),
            HGDIOBJ(self.font_small.0),
            HGDIOBJ(self.br_sidebar.0),
            HGDIOBJ(self.br_bg.0),
            HGDIOBJ(self.br_card.0),
            HGDIOBJ(self.br_input.0),
            HGDIOBJ(self.br_input_focus.0),
            HGDIOBJ(self.br_divider.0),
            HGDIOBJ(self.br_nav_active.0),
            HGDIOBJ(self.br_nav_hover.0),
            HGDIOBJ(self.br_accent.0),
            HGDIOBJ(self.br_accent_pressed.0),
            HGDIOBJ(self.br_btn_sec.0),
            HGDIOBJ(self.br_btn_sec_pressed.0),
            HGDIOBJ(self.br_danger.0),
            HGDIOBJ(self.pen_card_border.0),
            HGDIOBJ(self.pen_input_border.0),
            HGDIOBJ(self.pen_input_focus.0),
            HGDIOBJ(self.pen_divider.0),
            HGDIOBJ(self.pen_danger.0),
            HGDIOBJ(self.pen_accent.0),
        ] {
            let _ = DeleteObject(obj);
        }
    }
}

struct DialogState {
    initial: AppConfig,
    baseline: Vec<String>,
    portable: bool,
    dpi_scale: f32,
    active_tab: NavTab,
    hover_tab: Option<NavTab>,
    focused_edit: Option<HWND>,
    tracking_mouse: bool,
    outcome: SettingsDialogOutcome,
    done: bool,
    testing_api: bool,
    downloading_rapid: bool,
    rapid_ready: bool,
    test_button: i32,
    jobs: Generation,
    test_rx: Option<mpsc::Receiver<Result<String, String>>>,
    rapid_dl_rx: Option<mpsc::Receiver<RapidDlEvent>>,
    pending_box: Option<PendingBox>,
    controls: Vec<CtrlEntry>,
    theme: ThemeGdi,
}

thread_local! {
    static DIALOG_STATE: RefCell<Option<DialogState>> = const { RefCell::new(None) };
}

/// 打开原生设置中心模态窗口（打开即建、关闭即销毁，高 DPI 自适应）。
fn dialog_scale(dpi: f32, w: i32, h: i32) -> f32 {
    dpi.min((w - 12) as f32 / 768.)
        .min((h - 12) as f32 / 552.)
        .clamp(0.5, 2.5)
}
#[test]
fn settings_fit_small_work_area() {
    for (w, h, d) in [(1920, 1024, 2.), (1366, 720, 1.5), (1280, 680, 1.25)] {
        let s = dialog_scale(d, w, h);
        assert!(768. * s <= w as f32 && 552. * s <= h as f32);
    }
}

pub fn show_settings_dialog(
    owner: HWND,
    current: &AppConfig,
    portable: bool,
) -> SettingsDialogOutcome {
    let class_w = to_wide_null(SETTINGS_CLASS);
    let title_w = to_wide_null(if portable {
        "LumiPin 设置中心（便携模式）"
    } else {
        "LumiPin 设置中心"
    });

    let desktop = enumerate_virtual_desktop();
    let mut pt = POINT::default();
    let _ = unsafe { GetCursorPos(&mut pt) };
    let mon = desktop
        .monitor_at(PointPx::new(pt.x, pt.y))
        .or_else(|| desktop.monitors.first());
    let dpi_scale = mon
        .map(|m| {
            dialog_scale(
                m.scale_factor(),
                m.work_area_px.width(),
                m.work_area_px.height(),
            )
        })
        .unwrap_or(1.0);
    let s = |v: i32| ((v as f32) * dpi_scale).round() as i32;
    let win_w = s(768);
    let win_h = s(552);
    let (win_x, win_y) = if let Some(m) = mon {
        let wa = m.work_area_px;
        (
            wa.left + ((wa.width() - win_w) / 2).max(0),
            wa.top + ((wa.height() - win_h) / 2).max(0),
        )
    } else {
        (240, 120)
    };

    unsafe {
        let Ok(hmod) = GetModuleHandleW(None) else {
            return SettingsDialogOutcome::Cancelled;
        };
        let hinst: HINSTANCE = hmod.into();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(settings_wnd_proc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH::default(),
            lpszClassName: PCWSTR(class_w.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            // 初始不带 WS_VISIBLE，建完控件并完成初次显隐同步后再一次性展示，彻底消除逐控件绘制感；
            // WS_CLIPCHILDREN 防止父窗口重绘覆盖子控件造成闪烁。
            WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN,
            win_x,
            win_y,
            win_w,
            win_h,
            owner,
            None,
            hinst,
            None,
        ) else {
            return SettingsDialogOutcome::Cancelled;
        };

        // 使用 Win11 浅色标题栏与圆角窗口
        let dark_val: i32 = 0;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_val as *const i32 as *const c_void,
            std::mem::size_of::<i32>() as u32,
        );
        let corner_pref = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner_pref as *const _ as *const c_void,
            std::mem::size_of_val(&corner_pref) as u32,
        );

        let theme = ThemeGdi::new(dpi_scale);
        let mut controls = Vec::new();
        build_settings_controls(hwnd, hinst, &theme, dpi_scale, current, &mut controls);

        DIALOG_STATE.with(|cell| {
            *cell.borrow_mut() = Some(DialogState {
                initial: current.clone(),
                baseline: form_values(&controls),
                portable,
                dpi_scale,
                active_tab: NavTab::General,
                hover_tab: None,
                focused_edit: None,
                tracking_mouse: false,
                outcome: SettingsDialogOutcome::Cancelled,
                done: false,
                testing_api: false,
                downloading_rapid: false,
                rapid_ready: inspect_status(&default_runtime_dir())
                    .is_tier_ready(current.rapid_ocr_tier),
                test_button: ID_BTN_TEST_TRANS,
                jobs: Generation::default(),
                test_rx: None,
                rapid_dl_rx: None,
                pending_box: None,
                controls,
                theme,
            });
        });

        // 同步初始 Tab 与引擎联动可见性（不持有 RefCell 借用期间调用 ShowWindow）
        sync_visibility_detached(hwnd);

        DL_WINDOW.store(hwnd.0 as isize, std::sync::atomic::Ordering::Release);
        if let Some(rx) = DETACHED_DOWNLOAD.with(|c| c.take()) {
            DIALOG_STATE.with(|s| {
                if let Some(d) = s.borrow_mut().as_mut() {
                    d.rapid_dl_rx = Some(rx);
                    d.downloading_rapid = true;
                }
            });
            let btn = find_ctrl(&handles(), ID_BTN_DOWNLOAD_RAPID);
            let _ = EnableWindow(btn, false);
            set_value(btn, "正在检查或下载…");
            notify_download();
        }
        #[cfg(test)]
        let hidden = owner.0.is_null();
        #[cfg(not(test))]
        let hidden = false;
        if !hidden {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        let mut msg = MSG::default();
        loop {
            let pbox =
                DIALOG_STATE.with(|c| c.borrow_mut().as_mut().and_then(|st| st.pending_box.take()));
            if let Some(b) = pbox {
                show_msg_box(hwnd, &b.title, &b.body, b.is_err);
            }

            let done = DIALOG_STATE.with(|c| c.borrow().as_ref().is_none_or(|d| d.done));
            if done {
                break;
            }
            let r = GetMessageW(&mut msg, None, 0, 0);
            if r.0 <= 0 {
                if r.0 == 0 {
                    windows::Win32::UI::WindowsAndMessaging::PostQuitMessage(msg.wParam.0 as i32);
                }
                break;
            }
            if !settings_key(hwnd, &msg) && !IsDialogMessageW(hwnd, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        DL_WINDOW.store(0, std::sync::atomic::Ordering::Release);
        let _ = DestroyWindow(hwnd);
        let state = DIALOG_STATE.with(|cell| cell.borrow_mut().take());
        if let Some(st) = state {
            DETACHED_DOWNLOAD.with(|c| {
                c.replace(st.rapid_dl_rx);
            });
            st.theme.dispose();
            st.outcome
        } else {
            SettingsDialogOutcome::Cancelled
        }
    }
}

unsafe fn show_msg_box(hwnd: HWND, title: &str, body: &str, is_err: bool) {
    let tw = to_wide_null(title);
    let bw = to_wide_null(body);
    let _ = MessageBoxW(
        hwnd,
        PCWSTR(bw.as_ptr()),
        PCWSTR(tw.as_ptr()),
        if is_err {
            MB_OK | MB_ICONERROR
        } else {
            MB_OK | MB_ICONINFORMATION
        },
    );
}

fn find_ctrl(controls: &[CtrlEntry], id: i32) -> HWND {
    controls
        .iter()
        .find(|c| c.id == id)
        .map(|c| c.hwnd)
        .unwrap_or_default()
}

fn get_ctrl_text(controls: &[CtrlEntry], id: i32) -> String {
    let hwnd = find_ctrl(controls, id);
    if hwnd.0.is_null() {
        return String::new();
    }
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let n = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..n as usize])
            .trim()
            .to_string()
    }
}

fn get_checkbox(controls: &[CtrlEntry], id: i32) -> bool {
    let hwnd = find_ctrl(controls, id);
    if hwnd.0.is_null() {
        return false;
    }
    unsafe { SendMessageW(hwnd, BM_GETCHECK, WPARAM(0), LPARAM(0)).0 == 1 }
}

fn get_combobox_idx(controls: &[CtrlEntry], id: i32) -> usize {
    let hwnd = find_ctrl(controls, id);
    if hwnd.0.is_null() {
        return 0;
    }
    unsafe {
        let r = SendMessageW(hwnd, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
        if r < 0 {
            0
        } else {
            r as usize
        }
    }
}

fn nav_item_rect(tab: NavTab, dpi_scale: f32) -> RECT {
    let s = |v: i32| ((v as f32) * dpi_scale).round() as i32;
    let idx = tab as i32;
    let top = s(86 + idx * 44);
    RECT {
        left: s(12),
        top,
        right: s(SIDEBAR_W - 12),
        bottom: top + s(36),
    }
}

const TABS: [NavTab; 5] = [
    NavTab::General,
    NavTab::Keys,
    NavTab::Ocr,
    NavTab::Translate,
    NavTab::Record,
];
fn hit_test_nav(x: i32, y: i32, dpi_scale: f32) -> Option<NavTab> {
    for tab in TABS {
        let r = nav_item_rect(tab, dpi_scale);
        if x >= r.left && x <= r.right && y >= r.top && y <= r.bottom {
            return Some(tab);
        }
    }
    None
}

/// 无 RefCell 重入风险地同步控件可见性并触发重绘。
unsafe fn sync_visibility_detached(hwnd: HWND) {
    let plan: Vec<(HWND, bool)> = DIALOG_STATE.with(|cell| {
        let Ok(guard) = cell.try_borrow() else {
            return Vec::new();
        };
        let Some(st) = guard.as_ref() else {
            return Vec::new();
        };
        let ocr_idx = get_combobox_idx(&st.controls, ID_CMB_OCR_ENGINE);
        let tr_idx = get_combobox_idx(&st.controls, ID_CMB_TRANS_ENGINE);
        st.controls
            .iter()
            .map(|c| {
                (
                    c.hwnd,
                    is_ctrl_visible(c.group, st.active_tab, ocr_idx, tr_idx),
                )
            })
            .collect()
    });
    for (ctrl, visible) in plan {
        let _ = ShowWindow(ctrl, if visible { SW_SHOW } else { SW_HIDE });
    }
    let _ = InvalidateRect(hwnd, None, false);
}

unsafe fn refresh_rapid_status_label_detached() {
    let update: Option<(HWND, String, bool)> = DIALOG_STATE.with(|cell| {
        let Ok(guard) = cell.try_borrow() else {
            return None;
        };
        let st = guard.as_ref()?;
        if st.downloading_rapid {
            return None;
        }
        let tier = match get_combobox_idx(&st.controls, ID_CMB_RAPID_TIER) {
            1 => RapidOcrModelTier::Server,
            _ => RapidOcrModelTier::Mobile,
        };
        let snapshot = inspect_status(&default_runtime_dir());
        let status = snapshot.summary_text(tier);
        let lbl = find_ctrl(&st.controls, ID_LBL_RAPID_STATUS);
        Some((lbl, status, snapshot.is_tier_ready(tier)))
    });
    if let Some((lbl, status, ready)) = update {
        DIALOG_STATE.with(|c| {
            if let Ok(mut d) = c.try_borrow_mut() {
                if let Some(st) = d.as_mut() {
                    st.rapid_ready = ready;
                }
            }
        });
        let w = to_wide_null(&status);
        let _ = SetWindowTextW(lbl, PCWSTR(w.as_ptr()));
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn add_ctrl(
    parent: HWND,
    hinst: HINSTANCE,
    font: HFONT,
    dpi_scale: f32,
    class: &str,
    text: &str,
    style: WINDOW_STYLE,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: i32,
    group: CtrlGroup,
    muted: bool,
    controls: &mut Vec<CtrlEntry>,
) -> HWND {
    let s = |v: i32| ((v as f32) * dpi_scale).round() as i32;
    let is_edit = class.eq_ignore_ascii_case("EDIT");
    let is_combo = class.eq_ignore_ascii_case("COMBOBOX");
    let [px, py, pw, ph] = if is_edit {
        edit_inner_rect([x, y, w, h], dpi_scale)
    } else {
        [s(x), s(y), s(w), s(h)]
    };
    let cw = to_wide_null(class);
    let tw = to_wide_null(text);
    let ctrl = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        PCWSTR(cw.as_ptr()),
        PCWSTR(tw.as_ptr()),
        WS_CHILD | style,
        px,
        py,
        pw,
        ph,
        parent,
        HMENU(id as isize as *mut c_void),
        hinst,
        None,
    )
    .unwrap_or_default();
    let _ = SendMessageW(ctrl, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
    if is_combo {
        let _ = SendMessageW(
            ctrl,
            CB_SETITEMHEIGHT,
            WPARAM(usize::MAX),
            LPARAM(s(20) as isize),
        );
    }
    controls.push(CtrlEntry {
        id,
        hwnd: ctrl,
        bounds: [x, y, w, h],
        group,
        muted,
        is_edit,
        is_combo,
    });
    ctrl
}

unsafe fn build_settings_controls(
    hwnd: HWND,
    hinst: HINSTANCE,
    theme: &ThemeGdi,
    dpi_scale: f32,
    cfg: &AppConfig,
    controls: &mut Vec<CtrlEntry>,
) {
    let cx = SIDEBAR_W + 24; // 内容区左起 X (190)

    let add_label = |x: i32,
                     y: i32,
                     w: i32,
                     t: &str,
                     grp: CtrlGroup,
                     muted: bool,
                     ctrls: &mut Vec<CtrlEntry>| {
        add_ctrl(
            hwnd,
            hinst,
            if muted {
                theme.font_small
            } else {
                theme.font_body
            },
            dpi_scale,
            "STATIC",
            t,
            WINDOW_STYLE(0),
            x,
            y + 3,
            w,
            20,
            0,
            grp,
            muted,
            ctrls,
        );
    };

    // ==================== Tab 0: 常规与热键 ====================
    // 卡片 1（热键网格）：y = 76..234
    let mut y = 114;
    add_label(
        cx + 16,
        y,
        82,
        "截屏热键：",
        CtrlGroup::Keys,
        false,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "EDIT",
        &cfg.hotkey_capture,
        WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        cx + 98,
        y,
        150,
        26,
        ID_EDIT_HK_CAP,
        CtrlGroup::Keys,
        false,
        controls,
    );
    add_label(
        cx + 276,
        y,
        82,
        "贴图热键：",
        CtrlGroup::Keys,
        false,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "EDIT",
        &cfg.hotkey_pin,
        WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        cx + 358,
        y,
        160,
        26,
        ID_EDIT_HK_PIN,
        CtrlGroup::Keys,
        false,
        controls,
    );

    y += 38;
    add_label(
        cx + 16,
        y,
        82,
        "框选翻译：",
        CtrlGroup::Keys,
        false,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "EDIT",
        &cfg.hotkey_translate,
        WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        cx + 98,
        y,
        150,
        26,
        ID_EDIT_HK_TRANSLATE,
        CtrlGroup::Keys,
        false,
        controls,
    );
    add_label(
        cx + 276,
        y,
        82,
        "显隐贴图：",
        CtrlGroup::Keys,
        false,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "EDIT",
        &cfg.hotkey_toggle_pins,
        WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        cx + 358,
        y,
        160,
        26,
        ID_EDIT_HK_TOGGLE,
        CtrlGroup::Keys,
        false,
        controls,
    );

    y += 38;
    add_label(
        cx + 16,
        y,
        82,
        "录屏/停止：",
        CtrlGroup::Keys,
        false,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "EDIT",
        &cfg.hotkey_record,
        WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        cx + 98,
        y,
        150,
        26,
        ID_RECORD,
        CtrlGroup::Keys,
        false,
        controls,
    );
    add_label(
        cx + 276,
        y,
        82,
        "暂停/继续：",
        CtrlGroup::Keys,
        false,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "EDIT",
        &cfg.hotkey_record_pause,
        WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        cx + 358,
        y,
        160,
        26,
        ID_PAUSE,
        CtrlGroup::Keys,
        false,
        controls,
    );

    // 卡片 2（系统行为与存储）：y = 250..428
    add_label(
        cx + 16,
        252,
        490,
        "点击输入框后按下组合键。录屏热键可按退格键清空。",
        CtrlGroup::Keys,
        true,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "BUTTON",
        "恢复默认快捷键",
        WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
        cx + 16,
        298,
        154,
        30,
        ID_RESET_KEYS,
        CtrlGroup::Keys,
        false,
        controls,
    );
    y = 116;
    let chk_auto = add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "BUTTON",
        "登录 Windows 时开机自启（免管理员权限）",
        WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
        cx + 16,
        y,
        300,
        24,
        ID_CHK_AUTOSTART,
        CtrlGroup::General,
        false,
        controls,
    );
    let _ = SendMessageW(
        chk_auto,
        BM_SETCHECK,
        WPARAM(usize::from(cfg.auto_start)),
        LPARAM(0),
    );

    let chk_rec = add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "BUTTON",
        "录屏结束后自动保存",
        WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
        cx + 16,
        y,
        350,
        24,
        ID_REC_SAVE,
        CtrlGroup::Record,
        false,
        controls,
    );
    let _ = SendMessageW(
        chk_rec,
        BM_SETCHECK,
        WPARAM(usize::from(cfg.record_auto_save)),
        LPARAM(0),
    );

    y += 34;
    let chk_pre_ocr = add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "BUTTON",
        "贴图后台自动本地离线预 OCR（支撑直接在贴图上划词复制）",
        WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
        cx + 16,
        y,
        480,
        24,
        ID_CHK_PIN_LOCAL_OCR,
        CtrlGroup::General,
        false,
        controls,
    );
    let _ = SendMessageW(
        chk_pre_ocr,
        BM_SETCHECK,
        WPARAM(usize::from(cfg.pin_auto_local_ocr)),
        LPARAM(0),
    );

    add_label(
        cx + 16,
        157,
        480,
        "录屏文件使用常规设置中的保存目录。",
        CtrlGroup::Record,
        true,
        controls,
    );
    add_label(
        cx + 16,
        195,
        480,
        "在快捷键页面设置录制、停止和暂停快捷键。",
        CtrlGroup::Record,
        true,
        controls,
    );
    y = 262;
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "BUTTON",
        "浏览…",
        WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
        cx + 354,
        y,
        76,
        26,
        ID_BROWSE,
        CtrlGroup::General,
        false,
        controls,
    );
    add_label(
        cx + 16,
        y,
        82,
        "保存目录：",
        CtrlGroup::General,
        false,
        controls,
    );
    let default_dir_str = resolve_default_save_dir(&cfg.last_save_dir)
        .to_string_lossy()
        .to_string();
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "EDIT",
        &default_dir_str,
        WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        cx + 98,
        y,
        248,
        26,
        ID_EDIT_SAVE_DIR,
        CtrlGroup::General,
        false,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "BUTTON",
        "打开目录",
        WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
        cx + 438,
        y,
        80,
        26,
        ID_BTN_OPEN_SAVE_DIR,
        CtrlGroup::General,
        false,
        controls,
    );

    for (i, (id, text, checked)) in [
        (1125, "录制系统声音", cfg.record_audio),
        (1126, "录制鼠标指针", cfg.record_cursor),
        (1127, "将截图与标注录入视频", cfg.record_snapshot_visible),
    ]
    .into_iter()
    .enumerate()
    {
        let btn = add_ctrl(
            hwnd,
            hinst,
            theme.font_body,
            dpi_scale,
            "BUTTON",
            text,
            WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
            cx + 16,
            250 + i as i32 * 36,
            380,
            26,
            id,
            CtrlGroup::Record,
            false,
            controls,
        );
        let _ = SendMessageW(btn, BM_SETCHECK, WPARAM(checked as usize), LPARAM(0));
    }
    // ==================== Tab 1: OCR 文字识别 ====================
    // 卡片 1（识别引擎与源语言）：y = 76..188
    y = 114;
    add_label(
        cx + 16,
        y,
        82,
        "识别引擎：",
        CtrlGroup::OcrCommon,
        false,
        controls,
    );
    let cmb_ocr = add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "COMBOBOX",
        "",
        WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
        cx + 98,
        y,
        420,
        180,
        ID_CMB_OCR_ENGINE,
        CtrlGroup::OcrCommon,
        false,
        controls,
    );
    for lbl in [
        "RapidOCR (PP-OCRv5 本地高精度中英混排，推荐)",
        "Windows 11 系统离线 OCR（零体积免下载）",
        "OpenAI 兼容多模态 Vision API（云端高精度）",
        "自定义轻量 JSON HTTP OCR 服务",
    ] {
        let w = to_wide_null(lbl);
        let _ = SendMessageW(
            cmb_ocr,
            CB_ADDSTRING,
            WPARAM(0),
            LPARAM(w.as_ptr() as isize),
        );
    }
    let ocr_idx = match cfg.ocr_engine {
        OcrEngineKind::RapidOcr => 0,
        OcrEngineKind::WinRt => 1,
        OcrEngineKind::OpenAiVision => 2,
        OcrEngineKind::CustomHttp => 3,
    };
    let _ = SendMessageW(cmb_ocr, CB_SETCURSEL, WPARAM(ocr_idx), LPARAM(0));

    y += 38;
    add_label(
        cx + 16,
        y,
        82,
        "默认语种：",
        CtrlGroup::OcrCommon,
        false,
        controls,
    );
    let cmb_src = add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "COMBOBOX",
        "",
        WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
        cx + 98,
        y,
        200,
        220,
        ID_CMB_SRC_LANG,
        CtrlGroup::OcrCommon,
        false,
        controls,
    );
    let mut src_idx = 0usize;
    for (i, (code, name)) in SOURCE_LANGUAGES.iter().enumerate() {
        let w = to_wide_null(name);
        let _ = SendMessageW(
            cmb_src,
            CB_ADDSTRING,
            WPARAM(0),
            LPARAM(w.as_ptr() as isize),
        );
        if cfg.source_lang.eq_ignore_ascii_case(code) {
            src_idx = i;
        }
    }
    let _ = SendMessageW(cmb_src, CB_SETCURSEL, WPARAM(src_idx), LPARAM(0));

    // 卡片 2A（RapidOCR 专属卡片）：y = 206..386
    y = 244;
    add_label(
        cx + 16,
        y,
        82,
        "模型档位：",
        CtrlGroup::OcrRapid,
        false,
        controls,
    );
    let cmb_tier = add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "COMBOBOX",
        "",
        WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
        cx + 98,
        y,
        215,
        140,
        ID_CMB_RAPID_TIER,
        CtrlGroup::OcrRapid,
        false,
        controls,
    );
    for lbl in [
        "PP-OCRv5 Mobile（~21MB，极速推荐）",
        "PP-OCRv5 Server（~173MB，极限精度）",
    ] {
        let w = to_wide_null(lbl);
        let _ = SendMessageW(
            cmb_tier,
            CB_ADDSTRING,
            WPARAM(0),
            LPARAM(w.as_ptr() as isize),
        );
    }
    let tier_idx = match cfg.rapid_ocr_tier {
        RapidOcrModelTier::Mobile => 0,
        RapidOcrModelTier::Server => 1,
    };
    let _ = SendMessageW(cmb_tier, CB_SETCURSEL, WPARAM(tier_idx), LPARAM(0));

    add_label(
        cx + 322,
        y,
        48,
        "加速：",
        CtrlGroup::OcrRapid,
        false,
        controls,
    );
    let cmb_accel = add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "COMBOBOX",
        "",
        WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
        cx + 370,
        y,
        148,
        140,
        ID_CMB_RAPID_ACCEL,
        CtrlGroup::OcrRapid,
        false,
        controls,
    );
    for lbl in ["自动 (DirectML/CPU)", "仅 CPU 多线程"] {
        let w = to_wide_null(lbl);
        let _ = SendMessageW(
            cmb_accel,
            CB_ADDSTRING,
            WPARAM(0),
            LPARAM(w.as_ptr() as isize),
        );
    }
    let accel_idx = match cfg.rapid_ocr_accelerator {
        RapidOcrAccelerator::Auto => 0,
        RapidOcrAccelerator::Cpu => 1,
    };
    let _ = SendMessageW(cmb_accel, CB_SETCURSEL, WPARAM(accel_idx), LPARAM(0));

    y += 42;
    add_label(
        cx + 16,
        y,
        82,
        "运行状态：",
        CtrlGroup::OcrRapid,
        false,
        controls,
    );
    let rapid_status = inspect_status(&default_runtime_dir()).summary_text(cfg.rapid_ocr_tier);
    add_ctrl(
        hwnd,
        hinst,
        theme.font_small,
        dpi_scale,
        "STATIC",
        &rapid_status,
        WINDOW_STYLE(0),
        cx + 98,
        y + 4,
        420,
        22,
        ID_LBL_RAPID_STATUS,
        CtrlGroup::OcrRapid,
        true,
        controls,
    );

    y += 38;
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "BUTTON",
        "检查、下载与修复模型",
        WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
        cx + 98,
        y,
        176,
        30,
        ID_BTN_DOWNLOAD_RAPID,
        CtrlGroup::OcrRapid,
        false,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "BUTTON",
        "打开模型目录",
        WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
        cx + 286,
        y,
        112,
        30,
        ID_BTN_OPEN_RAPID_DIR,
        CtrlGroup::OcrRapid,
        false,
        controls,
    );

    // 卡片 2B（Win11 离线 OCR 提示）：y = 206..310
    add_ctrl(
        hwnd,
        hinst,
        theme.font_small,
        dpi_scale,
        "STATIC",
        "已选用系统内置 Windows.Media.Ocr，无需下载模型，内存与磁盘零额外占用。\r\n如需更高的中英混排、代码符号与深色界面识别准确率，建议切回 RapidOCR (PP-OCRv5)。",
        WINDOW_STYLE(0),
        cx + 16,
        246,
        498,
        46,
        ID_LBL_WINRT_HINT,
        CtrlGroup::OcrWinRt,
        true,
        controls,
    );

    // 卡片 2C（自定义/云端视觉 OCR 配置）：y = 206..366
    y = 244;
    add_label(
        cx + 16,
        y,
        82,
        "接口地址：",
        CtrlGroup::OcrApi,
        false,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "EDIT",
        &cfg.vision_ocr_api.base_url,
        WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        cx + 98,
        y,
        420,
        26,
        ID_EDIT_OCR_URL,
        CtrlGroup::OcrApi,
        false,
        controls,
    );
    y += 38;
    add_label(
        cx + 16,
        y,
        82,
        "模型名称：",
        CtrlGroup::OcrApi,
        false,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "EDIT",
        &cfg.vision_ocr_api.model,
        WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        cx + 98,
        y,
        172,
        26,
        ID_EDIT_OCR_MODEL,
        CtrlGroup::OcrApi,
        false,
        controls,
    );
    add_label(
        cx + 282,
        y,
        66,
        "API Key：",
        CtrlGroup::OcrApi,
        false,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "EDIT",
        &cfg.vision_ocr_api.api_key,
        WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32 | ES_PASSWORD as u32),
        cx + 350,
        y,
        112,
        26,
        ID_EDIT_OCR_KEY,
        CtrlGroup::OcrApi,
        false,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_small,
        dpi_scale,
        "BUTTON",
        "显示",
        WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
        cx + 468,
        y,
        50,
        26,
        ID_SHOW_OCR,
        CtrlGroup::OcrApi,
        false,
        controls,
    );

    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "BUTTON",
        "测试 OCR 接口",
        WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
        cx + 98,
        y + 38,
        150,
        30,
        ID_TEST_OCR,
        CtrlGroup::OcrApi,
        false,
        controls,
    );
    add_label(
        cx + 256,
        y + 39,
        268,
        "仅发送内置测试图，不读取桌面",
        CtrlGroup::OcrApi,
        true,
        controls,
    );
    // ==================== Tab 2: 原位翻译引擎 ====================
    // 卡片 1（目标语言与引擎）：y = 76..218
    y = 114;
    add_label(
        cx + 16,
        y,
        82,
        "目标语言：",
        CtrlGroup::TransCommon,
        false,
        controls,
    );
    let cmb_dst = add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "COMBOBOX",
        "",
        WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
        cx + 98,
        y,
        200,
        220,
        ID_CMB_DST_LANG,
        CtrlGroup::TransCommon,
        false,
        controls,
    );
    let mut dst_idx = 0usize;
    for (i, (code, name)) in TARGET_LANGUAGES.iter().enumerate() {
        let w = to_wide_null(name);
        let _ = SendMessageW(
            cmb_dst,
            CB_ADDSTRING,
            WPARAM(0),
            LPARAM(w.as_ptr() as isize),
        );
        if cfg.target_lang.eq_ignore_ascii_case(code) {
            dst_idx = i;
        }
    }
    let _ = SendMessageW(cmb_dst, CB_SETCURSEL, WPARAM(dst_idx), LPARAM(0));

    y += 38;
    add_label(
        cx + 16,
        y,
        82,
        "翻译引擎：",
        CtrlGroup::TransCommon,
        false,
        controls,
    );
    let cmb_tr = add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "COMBOBOX",
        "",
        WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
        cx + 98,
        y,
        420,
        140,
        ID_CMB_TRANS_ENGINE,
        CtrlGroup::TransCommon,
        false,
        controls,
    );
    for lbl in [
        "免配置免费多源（Bing / Google / 有道自动降级）",
        "高精度 OpenAI 兼容 API（DeepSeek / 豆包 / Gemini / GPT）",
    ] {
        let w = to_wide_null(lbl);
        let _ = SendMessageW(cmb_tr, CB_ADDSTRING, WPARAM(0), LPARAM(w.as_ptr() as isize));
    }
    let tr_idx = match cfg.translate_engine {
        TranslateEngineKind::FreeMulti => 0,
        TranslateEngineKind::OpenAiCompat => 1,
    };
    let _ = SendMessageW(cmb_tr, CB_SETCURSEL, WPARAM(tr_idx), LPARAM(0));

    y += 36;
    let chk_fb = add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "BUTTON",
        "AI 失败时允许将原文发送到第三方免费源（仅本次回退）",
        WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
        cx + 98,
        y,
        420,
        24,
        ID_CHK_FALLBACK_FREE,
        CtrlGroup::TransApi,
        false,
        controls,
    );
    let _ = SendMessageW(
        chk_fb,
        BM_SETCHECK,
        WPARAM(usize::from(cfg.translate_fallback_to_free)),
        LPARAM(0),
    );

    // 卡片 2A（免费多源提示）
    add_ctrl(
        hwnd,
        hinst,
        theme.font_small,
        dpi_scale,
        "STATIC",
        "当前使用内置免费多源翻译（WinHTTP 直连），无需填写密钥，支持自动故障切换。\r\n如需更自然的专业术语与整段语境翻译，可切换至 OpenAI 兼容接口。",
        WINDOW_STYLE(0),
        cx + 16,
        276,
        498,
        46,
        ID_LBL_TRANS_FREE_HINT,
        CtrlGroup::TransFree,
        true,
        controls,
    );

    // 卡片 2B（OpenAI 兼容接口配置）
    y = 274;
    add_label(
        cx + 16,
        y,
        82,
        "Base URL：",
        CtrlGroup::TransApi,
        false,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "EDIT",
        &cfg.translate_api.base_url,
        WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        cx + 98,
        y,
        420,
        26,
        ID_EDIT_TRANS_URL,
        CtrlGroup::TransApi,
        false,
        controls,
    );
    y += 38;
    add_label(
        cx + 16,
        y,
        82,
        "Model：",
        CtrlGroup::TransApi,
        false,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "EDIT",
        &cfg.translate_api.model,
        WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        cx + 98,
        y,
        172,
        26,
        ID_EDIT_TRANS_MODEL,
        CtrlGroup::TransApi,
        false,
        controls,
    );
    add_label(
        cx + 282,
        y,
        66,
        "API Key：",
        CtrlGroup::TransApi,
        false,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "EDIT",
        &cfg.translate_api.api_key,
        WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32 | ES_PASSWORD as u32),
        cx + 350,
        y,
        112,
        26,
        ID_EDIT_TRANS_KEY,
        CtrlGroup::TransApi,
        false,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_small,
        dpi_scale,
        "BUTTON",
        "显示",
        WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
        cx + 468,
        y,
        50,
        26,
        ID_SHOW_TRANS,
        CtrlGroup::TransApi,
        false,
        controls,
    );
    y += 40;
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "BUTTON",
        "测试翻译 API 连通性",
        WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
        cx + 98,
        y,
        168,
        30,
        ID_BTN_TEST_TRANS,
        CtrlGroup::TransApi,
        false,
        controls,
    );

    // ==================== 底部固定操作栏 ====================
    let fy = 468;
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "BUTTON",
        "退出 LumiPin",
        WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
        20,
        fy,
        118,
        32,
        ID_BTN_EXIT_APP,
        CtrlGroup::Footer,
        false,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "BUTTON",
        "取消",
        WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
        504,
        fy,
        88,
        32,
        ID_BTN_CANCEL,
        CtrlGroup::Footer,
        false,
        controls,
    );
    add_ctrl(
        hwnd,
        hinst,
        theme.font_section,
        dpi_scale,
        "BUTTON",
        "保存并应用",
        WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
        604,
        fy,
        122,
        32,
        ID_BTN_SAVE,
        CtrlGroup::Footer,
        false,
        controls,
    );
}

unsafe fn draw_text_str(
    hdc: HDC,
    text: &str,
    rect: &mut RECT,
    flags: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT,
) {
    let mut w = to_wide_null(text);
    let len = w.len().saturating_sub(1);
    let _ = DrawTextW(hdc, &mut w[..len], rect, flags);
}

unsafe fn draw_card(hdc: HDC, theme: &ThemeGdi, dpi_scale: f32, bounds: RECT, title: &str) {
    let s = |v: i32| ((v as f32) * dpi_scale).round() as i32;
    let r = s(10);
    let old_br = SelectObject(hdc, HGDIOBJ(theme.br_card.0));
    let old_pen = SelectObject(hdc, HGDIOBJ(theme.pen_card_border.0));
    let _ = RoundRect(
        hdc,
        s(bounds.left),
        s(bounds.top),
        s(bounds.right),
        s(bounds.bottom),
        r,
        r,
    );
    SelectObject(hdc, old_br);
    SelectObject(hdc, old_pen);

    let old_font = SelectObject(hdc, HGDIOBJ(theme.font_section.0));
    SetBkMode(hdc, TRANSPARENT);
    SetTextColor(hdc, COL_TEXT_PRIMARY);
    let mut tr = RECT {
        left: s(bounds.left + 16),
        top: s(bounds.top + 10),
        right: s(bounds.right - 16),
        bottom: s(bounds.top + 32),
    };
    draw_text_str(hdc, title, &mut tr, DT_LEFT | DT_SINGLELINE | DT_VCENTER);
    SelectObject(hdc, old_font);
}

unsafe fn paint_settings_window(hwnd: HWND, st: &DialogState) {
    let mut ps = PAINTSTRUCT::default();
    let screen_dc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);

    // GDI 离屏内存双缓冲：整帧在内存中绘制完毕再一次性 BitBlt，彻底零闪烁
    let mem_dc = CreateCompatibleDC(screen_dc);
    let mem_bmp = CreateCompatibleBitmap(screen_dc, w, h);
    let old_bmp = SelectObject(mem_dc, HGDIOBJ(mem_bmp.0));
    let hdc = if !mem_dc.0.is_null() && !mem_bmp.0.is_null() {
        mem_dc
    } else {
        screen_dc
    };

    let s = |v: i32| ((v as f32) * st.dpi_scale).round() as i32;

    // 1. 主内容背景与左侧导航背景
    FillRect(hdc, &rc, st.theme.br_bg);
    let sb_rect = RECT {
        left: 0,
        top: 0,
        right: s(SIDEBAR_W),
        bottom: rc.bottom,
    };
    FillRect(hdc, &sb_rect, st.theme.br_sidebar);

    // 侧边栏右分割线与底部分割线
    let div_v = RECT {
        left: s(SIDEBAR_W),
        top: 0,
        right: s(SIDEBAR_W) + 1,
        bottom: rc.bottom - s(FOOTER_H),
    };
    FillRect(hdc, &div_v, st.theme.br_divider);
    let div_h = RECT {
        left: 0,
        top: rc.bottom - s(FOOTER_H),
        right: rc.right,
        bottom: rc.bottom - s(FOOTER_H) + 1,
    };
    FillRect(hdc, &div_h, st.theme.br_divider);

    // 2. 侧边栏品牌区
    SetBkMode(hdc, TRANSPARENT);
    let old_font = SelectObject(hdc, HGDIOBJ(st.theme.font_title.0));
    SetTextColor(hdc, COL_TEXT_PRIMARY);
    let mut brand_r = RECT {
        left: s(20),
        top: s(20),
        right: s(SIDEBAR_W - 12),
        bottom: s(48),
    };
    draw_text_str(
        hdc,
        "LumiPin",
        &mut brand_r,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER,
    );

    SelectObject(hdc, HGDIOBJ(st.theme.font_small.0));
    SetTextColor(hdc, COL_TEXT_MUTED);
    let mut mode_r = RECT {
        left: s(20),
        top: s(46),
        right: s(SIDEBAR_W - 12),
        bottom: s(66),
    };
    let mode_txt = if st.portable {
        "Lumina · 便携模式"
    } else {
        "Lumina · 标准模式"
    };
    draw_text_str(
        hdc,
        mode_txt,
        &mut mode_r,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER,
    );

    // 3. 侧边栏导航项
    let nav_items = [
        (NavTab::General, "常规设置"),
        (NavTab::Keys, "快捷键"),
        (NavTab::Record, "录屏设置"),
        (NavTab::Ocr, "OCR 文字识别"),
        (NavTab::Translate, "原位翻译引擎"),
    ];
    for (tab, label) in nav_items {
        let nr = nav_item_rect(tab, st.dpi_scale);
        let active = st.active_tab == tab;
        let hovered = st.hover_tab == Some(tab);
        if active || hovered {
            let br = if active {
                st.theme.br_nav_active
            } else {
                st.theme.br_nav_hover
            };
            let old_b = SelectObject(hdc, HGDIOBJ(br.0));
            let old_p = SelectObject(
                hdc,
                HGDIOBJ(if active {
                    st.theme.pen_card_border.0
                } else {
                    st.theme.pen_divider.0
                }),
            );
            let rr = s(8);
            let _ = RoundRect(hdc, nr.left, nr.top, nr.right, nr.bottom, rr, rr);
            SelectObject(hdc, old_b);
            SelectObject(hdc, old_p);
        }
        if active {
            let bar = RECT {
                left: nr.left + s(3),
                top: nr.top + s(8),
                right: nr.left + s(6),
                bottom: nr.bottom - s(8),
            };
            FillRect(hdc, &bar, st.theme.br_accent);
        }
        SelectObject(
            hdc,
            HGDIOBJ(if active {
                st.theme.font_section.0
            } else {
                st.theme.font_body.0
            }),
        );
        SetTextColor(
            hdc,
            if active {
                COL_TEXT_PRIMARY
            } else {
                COL_TEXT_MUTED
            },
        );
        let mut tr = RECT {
            left: nr.left + s(16),
            top: nr.top,
            right: nr.right - s(8),
            bottom: nr.bottom,
        };
        draw_text_str(hdc, label, &mut tr, DT_LEFT | DT_SINGLELINE | DT_VCENTER);
    }

    // 4. 右侧页面头部标题与副标题
    let cx = SIDEBAR_W + 24;
    let card_r = 726;
    let (page_title, page_sub) = match st.active_tab {
        NavTab::General => ("常规设置", "启动、贴图与文件保存"),
        NavTab::Keys => ("全局快捷键", "点击后直接按组合键，保存时检查冲突"),
        NavTab::Record => ("录屏设置", "管理录制完成后的保存行为"),
        NavTab::Ocr => (
            "OCR 文字识别",
            "推荐使用 RapidOCR (PP-OCRv5) 本地高精度引擎，兼顾中英混排与离线隐私",
        ),
        NavTab::Translate => (
            "原位翻译引擎",
            "这里选择默认服务。翻译时单击 AI 与免费源切换按钮，仅当次生效",
        ),
    };
    SelectObject(hdc, HGDIOBJ(st.theme.font_title.0));
    SetTextColor(hdc, COL_TEXT_PRIMARY);
    let mut pt_r = RECT {
        left: s(cx),
        top: s(18),
        right: s(card_r),
        bottom: s(44),
    };
    draw_text_str(
        hdc,
        page_title,
        &mut pt_r,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER,
    );

    SelectObject(hdc, HGDIOBJ(st.theme.font_small.0));
    SetTextColor(hdc, COL_TEXT_MUTED);
    let mut ps_r = RECT {
        left: s(cx),
        top: s(44),
        right: s(card_r),
        bottom: s(64),
    };
    draw_text_str(
        hdc,
        page_sub,
        &mut ps_r,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER,
    );

    // 5. 按当前 Tab 绘制卡片容器
    let mk_r = |l: i32, t: i32, r: i32, b: i32| RECT {
        left: l,
        top: t,
        right: r,
        bottom: b,
    };
    match st.active_tab {
        NavTab::General => {
            draw_card(
                hdc,
                &st.theme,
                st.dpi_scale,
                mk_r(cx, 76, card_r, 192),
                "启动与后台识别",
            );
            draw_card(
                hdc,
                &st.theme,
                st.dpi_scale,
                mk_r(cx, 218, card_r, 320),
                "保存位置",
            );
        }
        NavTab::Record => draw_card(
            hdc,
            &st.theme,
            st.dpi_scale,
            mk_r(cx, 76, card_r, 380),
            "录制与保存",
        ),
        NavTab::Keys => {
            draw_card(
                hdc,
                &st.theme,
                st.dpi_scale,
                mk_r(cx, 76, card_r, 232),
                "全局快捷键",
            );
        }
        NavTab::Ocr => {
            draw_card(
                hdc,
                &st.theme,
                st.dpi_scale,
                mk_r(cx, 76, card_r, 190),
                "引擎与语种",
            );
            let ocr_idx = get_combobox_idx(&st.controls, ID_CMB_OCR_ENGINE);
            match ocr_idx {
                0 => {
                    draw_card(
                        hdc,
                        &st.theme,
                        st.dpi_scale,
                        mk_r(cx, 206, card_r, 374),
                        "RapidOCR 本地模型与硬件加速（空闲 60 秒自动释放内存）",
                    );
                    // 状态指示小圆点
                    let ready = st.rapid_ready;
                    let dot_br = CreateSolidBrush(if ready { COL_OK } else { COL_WARN });
                    let old_dot_br = SelectObject(hdc, HGDIOBJ(dot_br.0));
                    let old_dot_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
                    let _ = Ellipse(hdc, s(cx + 84), s(293), s(cx + 93), s(302));
                    SelectObject(hdc, old_dot_br);
                    SelectObject(hdc, old_dot_pen);
                    let _ = DeleteObject(HGDIOBJ(dot_br.0));
                }
                1 => {
                    draw_card(
                        hdc,
                        &st.theme,
                        st.dpi_scale,
                        mk_r(cx, 206, card_r, 310),
                        "Windows 11 原生离线引擎说明",
                    );
                }
                _ => {
                    draw_card(
                        hdc,
                        &st.theme,
                        st.dpi_scale,
                        mk_r(cx, 206, card_r, 370),
                        "自定义视觉 / HTTP OCR 接口配置",
                    );
                }
            }
        }
        NavTab::Translate => {
            draw_card(
                hdc,
                &st.theme,
                st.dpi_scale,
                mk_r(cx, 76, card_r, 224),
                "翻译引擎与目标语言",
            );
            let tr_idx = get_combobox_idx(&st.controls, ID_CMB_TRANS_ENGINE);
            if tr_idx == 0 {
                draw_card(
                    hdc,
                    &st.theme,
                    st.dpi_scale,
                    mk_r(cx, 240, card_r, 340),
                    "免费多源引擎说明",
                );
            } else {
                draw_card(
                    hdc,
                    &st.theme,
                    st.dpi_scale,
                    mk_r(cx, 240, card_r, 406),
                    "OpenAI 兼容接口配置（密钥经 Windows DPAPI 加密存储）",
                );
            }
        }
    }

    // 6. 统一绘制当前页可见输入框的圆角浅灰外壳（聚焦时高亮为主题蓝）
    let ocr_idx = get_combobox_idx(&st.controls, ID_CMB_OCR_ENGINE);
    let tr_idx = get_combobox_idx(&st.controls, ID_CMB_TRANS_ENGINE);
    let input_radius = s(7).max(4);
    for c in &st.controls {
        if !c.is_edit || !is_ctrl_visible(c.group, st.active_tab, ocr_idx, tr_idx) {
            continue;
        }
        let focused = st.focused_edit == Some(c.hwnd);
        let br = if focused {
            st.theme.br_input_focus
        } else {
            st.theme.br_input
        };
        let pen = if focused {
            st.theme.pen_input_focus
        } else {
            st.theme.pen_input_border
        };
        let old_br = SelectObject(hdc, HGDIOBJ(br.0));
        let old_pen = SelectObject(hdc, HGDIOBJ(pen.0));
        let [bx, by, bw, bh] = c.bounds;
        let _ = RoundRect(
            hdc,
            s(bx),
            s(by),
            s(bx + bw),
            s(by + bh),
            input_radius,
            input_radius,
        );
        SelectObject(hdc, old_br);
        SelectObject(hdc, old_pen);
    }

    SelectObject(hdc, old_font);
    if hdc == mem_dc {
        let _ = BitBlt(screen_dc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
    }
    if !mem_dc.0.is_null() {
        SelectObject(mem_dc, old_bmp);
        let _ = DeleteDC(mem_dc);
    }
    if !mem_bmp.0.is_null() {
        let _ = DeleteObject(HGDIOBJ(mem_bmp.0));
    }
    let _ = EndPaint(hwnd, &ps);
}

unsafe fn draw_owner_button(dis: &DRAWITEMSTRUCT, st: &DialogState) {
    let id = dis.CtlID as i32;
    let pressed = (dis.itemState.0 & ODS_SELECTED.0) != 0;
    let disabled = (dis.itemState.0 & ODS_DISABLED.0) != 0;
    let r = dis.rcItem;
    let radius = ((7.0 * st.dpi_scale).round() as i32).max(4);

    // 先用周边背景抹平圆角外区域
    let outer_br = if matches!(id, ID_BTN_SAVE | ID_BTN_CANCEL) {
        st.theme.br_bg
    } else if id == ID_BTN_EXIT_APP {
        st.theme.br_sidebar
    } else {
        st.theme.br_card
    };
    FillRect(dis.hDC, &r, outer_br);

    let (bg_br, border_pen, txt_col) = match id {
        ID_BTN_SAVE | ID_BTN_DOWNLOAD_RAPID => {
            if disabled {
                (
                    st.theme.br_divider,
                    st.theme.pen_card_border,
                    COL_TEXT_MUTED,
                )
            } else if pressed {
                (
                    st.theme.br_accent_pressed,
                    st.theme.pen_accent,
                    COL_TEXT_ON_ACCENT,
                )
            } else {
                (st.theme.br_accent, st.theme.pen_accent, COL_TEXT_ON_ACCENT)
            }
        }
        ID_BTN_EXIT_APP => (st.theme.br_danger, st.theme.pen_danger, COL_DANGER_TEXT),
        _ => {
            if disabled {
                (st.theme.br_bg, st.theme.pen_divider, COL_TEXT_MUTED)
            } else if pressed {
                (
                    st.theme.br_btn_sec_pressed,
                    st.theme.pen_card_border,
                    COL_TEXT_PRIMARY,
                )
            } else {
                (
                    st.theme.br_btn_sec,
                    st.theme.pen_card_border,
                    COL_TEXT_PRIMARY,
                )
            }
        }
    };

    let old_br = SelectObject(dis.hDC, HGDIOBJ(bg_br.0));
    let old_pen = SelectObject(dis.hDC, HGDIOBJ(border_pen.0));
    let _ = RoundRect(dis.hDC, r.left, r.top, r.right, r.bottom, radius, radius);
    SelectObject(dis.hDC, old_br);
    SelectObject(dis.hDC, old_pen);

    // 绘制按钮文字
    let len = GetWindowTextLengthW(dis.hwndItem);
    if len > 0 {
        let mut buf = vec![0u16; (len + 1) as usize];
        let n = GetWindowTextW(dis.hwndItem, &mut buf);
        SetBkMode(dis.hDC, TRANSPARENT);
        SetTextColor(dis.hDC, txt_col);
        let old_f = SelectObject(
            dis.hDC,
            HGDIOBJ(if id == ID_BTN_SAVE {
                st.theme.font_section.0
            } else {
                st.theme.font_body.0
            }),
        );
        let mut tr = r;
        let _ = DrawTextW(
            dis.hDC,
            &mut buf[..n as usize],
            &mut tr,
            DT_CENTER | DT_SINGLELINE | DT_VCENTER,
        );
        SelectObject(dis.hDC, old_f);
    }
}

unsafe fn rescale(hwnd: HWND, suggested: RECT, dpi: f32) {
    use windows::Win32::UI::WindowsAndMessaging::{SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER};
    let desktop = enumerate_virtual_desktop();
    let Some(mon) = desktop.monitor_at(PointPx::new(
        (suggested.left + suggested.right) / 2,
        (suggested.top + suggested.bottom) / 2,
    )) else {
        return;
    };
    let a = mon.work_area_px;
    let scale = dialog_scale(dpi, a.width(), a.height());
    let px = |v: i32| (v as f32 * scale).round() as i32;
    let changed = DIALOG_STATE.with(|c| {
        let mut g = c.try_borrow_mut().ok()?;
        let st = g.as_mut()?;
        let theme = ThemeGdi::new(scale);
        let fonts = [theme.font_small, theme.font_body, theme.font_section];
        let old = std::mem::replace(&mut st.theme, theme);
        st.dpi_scale = scale;
        Some((st.controls.clone(), old, fonts))
    });
    if let Some((controls, old, fonts)) = changed {
        let flags = SWP_NOZORDER | SWP_NOACTIVATE;
        let x = suggested
            .left
            .clamp(a.left, (a.right - px(768)).max(a.left));
        let y = suggested.top.clamp(a.top, (a.bottom - px(552)).max(a.top));
        let _ = SetWindowPos(hwnd, HWND::default(), x, y, px(768), px(552), flags);
        for c in controls {
            let [x, y, w, h] = if c.is_edit {
                edit_inner_rect(c.bounds, scale)
            } else {
                c.bounds.map(px)
            };
            let font = fonts[if c.muted {
                0
            } else if c.id == ID_BTN_SAVE {
                2
            } else {
                1
            }];
            let _ = SendMessageW(c.hwnd, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
            let _ = SetWindowPos(c.hwnd, HWND::default(), x, y, w, h, flags);
            if c.is_combo {
                let _ = SendMessageW(
                    c.hwnd,
                    CB_SETITEMHEIGHT,
                    WPARAM(usize::MAX),
                    LPARAM(px(20) as isize),
                );
            }
        }
        old.dispose();
        let _ = InvalidateRect(hwnd, None, false);
    }
}

unsafe extern "system" fn settings_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        windows::Win32::UI::WindowsAndMessaging::WM_DPICHANGED if lparam.0 != 0 => {
            rescale(
                hwnd,
                *(lparam.0 as *const RECT),
                (wparam.0 & 65535) as f32 / 96.,
            );
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            DIALOG_STATE.with(|s| {
                if let Ok(guard) = s.try_borrow() {
                    if let Some(ref st) = *guard {
                        paint_settings_window(hwnd, st);
                    }
                }
            });
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = HDC(wparam.0 as *mut c_void);
            let ctrl_hwnd = HWND(lparam.0 as *mut c_void);
            DIALOG_STATE.with(|s| {
                if let Ok(guard) = s.try_borrow() {
                    if let Some(ref st) = *guard {
                        let muted = st
                            .controls
                            .iter()
                            .find(|c| c.hwnd == ctrl_hwnd)
                            .is_some_and(|c| c.muted);
                        SetBkMode(hdc, TRANSPARENT);
                        SetBkColor(hdc, COL_CARD);
                        SetTextColor(
                            hdc,
                            if muted {
                                COL_TEXT_MUTED
                            } else {
                                COL_TEXT_PRIMARY
                            },
                        );
                        return LRESULT(st.theme.br_card.0 as isize);
                    }
                }
                LRESULT(0)
            })
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut c_void);
            let ctrl_hwnd = HWND(lparam.0 as *mut c_void);
            DIALOG_STATE.with(|s| {
                if let Ok(guard) = s.try_borrow() {
                    if let Some(ref st) = *guard {
                        let focused = st.focused_edit == Some(ctrl_hwnd);
                        SetBkColor(
                            hdc,
                            if focused {
                                COL_INPUT_FOCUS_BG
                            } else {
                                COL_INPUT_BG
                            },
                        );
                        SetTextColor(hdc, COL_TEXT_PRIMARY);
                        return LRESULT(
                            if focused {
                                st.theme.br_input_focus.0
                            } else {
                                st.theme.br_input.0
                            } as isize,
                        );
                    }
                }
                LRESULT(0)
            })
        }
        WM_CTLCOLORLISTBOX => {
            let hdc = HDC(wparam.0 as *mut c_void);
            DIALOG_STATE.with(|s| {
                if let Ok(guard) = s.try_borrow() {
                    if let Some(ref st) = *guard {
                        SetBkColor(hdc, COL_CARD);
                        SetTextColor(hdc, COL_TEXT_PRIMARY);
                        return LRESULT(st.theme.br_card.0 as isize);
                    }
                }
                LRESULT(0)
            })
        }
        WM_DRAWITEM => {
            let dis = &*(lparam.0 as *const DRAWITEMSTRUCT);
            DIALOG_STATE.with(|s| {
                if let Ok(guard) = s.try_borrow() {
                    if let Some(ref st) = *guard {
                        draw_owner_button(dis, st);
                    }
                }
            });
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let (need_track, redraw_sb_w) = DIALOG_STATE.with(|s| {
                let Ok(mut guard) = s.try_borrow_mut() else {
                    return (false, None);
                };
                let Some(ref mut st) = *guard else {
                    return (false, None);
                };
                let need_track = !st.tracking_mouse;
                if need_track {
                    st.tracking_mouse = true;
                }
                let hit = hit_test_nav(x, y, st.dpi_scale);
                let sb_w = if st.hover_tab != hit {
                    st.hover_tab = hit;
                    Some(((SIDEBAR_W as f32) * st.dpi_scale).round() as i32)
                } else {
                    None
                };
                (need_track, sb_w)
            });
            if need_track {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
            }
            if let Some(sb_w) = redraw_sb_w {
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let sb_rc = RECT {
                    left: 0,
                    top: 0,
                    right: sb_w,
                    bottom: rc.bottom,
                };
                let _ = InvalidateRect(hwnd, Some(&sb_rc), false);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let redraw_sb_w = DIALOG_STATE.with(|s| {
                let Ok(mut guard) = s.try_borrow_mut() else {
                    return None;
                };
                let st = guard.as_mut()?;
                st.tracking_mouse = false;
                if st.hover_tab.take().is_some() {
                    Some(((SIDEBAR_W as f32) * st.dpi_scale).round() as i32)
                } else {
                    None
                }
            });
            if let Some(sb_w) = redraw_sb_w {
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let sb_rc = RECT {
                    left: 0,
                    top: 0,
                    right: sb_w,
                    bottom: rc.bottom,
                };
                let _ = InvalidateRect(hwnd, Some(&sb_rc), false);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let (switched, focus_edit) = DIALOG_STATE.with(|s| {
                let Ok(mut guard) = s.try_borrow_mut() else {
                    return (false, None);
                };
                let Some(ref mut st) = *guard else {
                    return (false, None);
                };
                if let Some(tab) = hit_test_nav(x, y, st.dpi_scale) {
                    if st.active_tab != tab {
                        st.active_tab = tab;
                        st.focused_edit = None;
                        return (true, None);
                    }
                }
                // 点击圆角输入框留白区域时自动聚焦内部 EDIT 控件
                let ocr_idx = get_combobox_idx(&st.controls, ID_CMB_OCR_ENGINE);
                let tr_idx = get_combobox_idx(&st.controls, ID_CMB_TRANS_ENGINE);
                let sc = |v: i32| ((v as f32) * st.dpi_scale).round() as i32;
                let hit_edit = st.controls.iter().find_map(|c| {
                    if !c.is_edit || !is_ctrl_visible(c.group, st.active_tab, ocr_idx, tr_idx) {
                        return None;
                    }
                    let [bx, by, bw, bh] = c.bounds.map(sc);
                    (x >= bx && x <= bx + bw && y >= by && y <= by + bh).then_some(c.hwnd)
                });
                (false, hit_edit)
            });
            if switched {
                sync_visibility_detached(hwnd);
            } else if let Some(edit) = focus_edit {
                let _ = SetFocus(edit);
            }
            LRESULT(0)
        }
        WM_APP_TRANSLATE_READY => {
            let btn = DIALOG_STATE.with(|s| {
                let Ok(mut guard) = s.try_borrow_mut() else {
                    return None;
                };
                let st = guard.as_mut()?;
                st.testing_api = false;
                let btn = find_ctrl(&st.controls, st.test_button);
                if let Some(rx) = st.test_rx.take() {
                    if let Ok(res) = rx.try_recv() {
                        st.pending_box = Some(match res {
                            Ok(ok_msg) => PendingBox {
                                title: "连通性测试成功".to_string(),
                                body: ok_msg,
                                is_err: false,
                            },
                            Err(err) => PendingBox {
                                title: "连通性测试失败".to_string(),
                                body: err,
                                is_err: true,
                            },
                        });
                    }
                }
                Some((btn, st.test_button))
            });
            if let Some((btn, id)) = btn {
                let normal_w = to_wide_null(if id == ID_TEST_OCR {
                    "测试 OCR 接口"
                } else {
                    "测试翻译 API 连通性"
                });
                let _ = SetWindowTextW(btn, PCWSTR(normal_w.as_ptr()));
                let _ = EnableWindow(btn, true);
                let _ = InvalidateRect(btn, None, false);
            }
            LRESULT(0)
        }
        WM_APP_RAPID_DL_EVENT => {
            let (lbl, btn, progress_msg, finished) = DIALOG_STATE.with(|s| {
                let Ok(mut guard) = s.try_borrow_mut() else {
                    return (HWND::default(), HWND::default(), None, false);
                };
                let Some(ref mut st) = *guard else {
                    return (HWND::default(), HWND::default(), None, false);
                };
                let lbl = find_ctrl(&st.controls, ID_LBL_RAPID_STATUS);
                let btn = find_ctrl(&st.controls, ID_BTN_DOWNLOAD_RAPID);
                let mut last_progress = None;
                let mut finished = false;
                if let Some(ref rx) = st.rapid_dl_rx {
                    while let Ok(ev) = rx.try_recv() {
                        match ev {
                            RapidDlEvent::Progress(msg) => {
                                last_progress = Some(msg);
                            }
                            RapidDlEvent::Done(res) => {
                                finished = true;
                                st.downloading_rapid = false;
                                st.pending_box = Some(match res {
                                    Ok(ok_msg) => PendingBox {
                                        title: "RapidOCR 准备就绪".to_string(),
                                        body: ok_msg,
                                        is_err: false,
                                    },
                                    Err(err) => PendingBox {
                                        title: "模型下载失败".to_string(),
                                        body: err,
                                        is_err: true,
                                    },
                                });
                            }
                        }
                    }
                }
                if finished {
                    st.rapid_dl_rx = None;
                }
                (lbl, btn, last_progress, finished)
            });
            if let Some(msg) = progress_msg {
                let w = to_wide_null(&msg);
                let _ = SetWindowTextW(lbl, PCWSTR(w.as_ptr()));
            }
            if finished {
                let _ = EnableWindow(btn, true);
                let normal_w = to_wide_null("检查、下载与修复模型");
                let _ = SetWindowTextW(btn, PCWSTR(normal_w.as_ptr()));
                let _ = InvalidateRect(btn, None, false);
                refresh_rapid_status_label_detached();
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = (wparam.0 & 0xFFFF) as i32;
            let notify_code = ((wparam.0 >> 16) & 0xFFFF) as u32;

            // 输入框聚焦/失焦时局部重绘圆角边框与底色，零闪烁
            if matches!(notify_code, EN_SETFOCUS | EN_KILLFOCUS) {
                let edit_hwnd = HWND(lparam.0 as *mut c_void);
                let dirty_rects: Vec<(RECT, HWND)> = DIALOG_STATE.with(|s| {
                    let Ok(mut guard) = s.try_borrow_mut() else {
                        return Vec::new();
                    };
                    let Some(ref mut st) = *guard else {
                        return Vec::new();
                    };
                    let prev = st.focused_edit;
                    if notify_code == EN_SETFOCUS {
                        st.focused_edit = Some(edit_hwnd);
                    } else if st.focused_edit == Some(edit_hwnd) {
                        st.focused_edit = None;
                    }
                    let sc = |v: i32| ((v as f32) * st.dpi_scale).round() as i32;
                    let mut out = Vec::new();
                    for target in [prev, Some(edit_hwnd)].into_iter().flatten() {
                        if let Some(c) = st.controls.iter().find(|c| c.hwnd == target && c.is_edit) {
                            let [bx, by, bw, bh] = c.bounds.map(sc);
                            out.push((
                                RECT {
                                    left: bx - 2,
                                    top: by - 2,
                                    right: bx + bw + 2,
                                    bottom: by + bh + 2,
                                },
                                c.hwnd,
                            ));
                        }
                    }
                    out
                });
                for (rc, ctrl) in dirty_rects {
                    let _ = InvalidateRect(hwnd, Some(&rc), false);
                    let _ = InvalidateRect(ctrl, None, true);
                }
                return LRESULT(0);
            }

            // 下拉框切换时实时联动显隐与状态文本（在无 RefCell 借用下调用 ShowWindow）
            if notify_code == CBN_SELCHANGE
                && matches!(
                    cmd,
                    ID_CMB_OCR_ENGINE | ID_CMB_RAPID_TIER | ID_CMB_TRANS_ENGINE
                )
            {
                if cmd == ID_CMB_RAPID_TIER {
                    refresh_rapid_status_label_detached();
                }
                sync_visibility_detached(hwnd);
                return LRESULT(0);
            }

            match cmd {
                ID_BTN_CANCEL => {
                    if !discard_changes(hwnd) {
                        return LRESULT(0);
                    }
                    DIALOG_STATE.with(|s| {
                        if let Some(ref mut st) = *s.borrow_mut() {
                            st.outcome = SettingsDialogOutcome::Cancelled;
                            st.done = true;
                        }
                    });
                    return LRESULT(0);
                }
                ID_BTN_EXIT_APP => {
                    if !discard_changes(hwnd) {
                        return LRESULT(0);
                    }
                    DIALOG_STATE.with(|s| {
                        if let Some(ref mut st) = *s.borrow_mut() {
                            st.outcome = SettingsDialogOutcome::ExitApp;
                            st.done = true;
                        }
                    });
                    return LRESULT(0);
                }
                ID_BROWSE => {
                    if let Some(path) = browse_folder(hwnd) {
                        set_value(find_ctrl(&handles(), ID_EDIT_SAVE_DIR), &path);
                    }
                    return LRESULT(0);
                }
                ID_SHOW_TRANS | ID_SHOW_OCR => {
                    let ctrls = handles();
                    let edit = find_ctrl(
                        &ctrls,
                        if cmd == ID_SHOW_TRANS {
                            ID_EDIT_TRANS_KEY
                        } else {
                            ID_EDIT_OCR_KEY
                        },
                    );
                    let masked = SendMessageW(edit, 0x00D2, WPARAM(0), LPARAM(0)).0 != 0;
                    let _ = SendMessageW(
                        edit,
                        0x00CC,
                        WPARAM(if masked { 0 } else { 0x25cf }),
                        LPARAM(0),
                    );
                    let _ = InvalidateRect(edit, None, true);
                    set_value(find_ctrl(&ctrls, cmd), if masked { "隐藏" } else { "显示" });
                    return LRESULT(0);
                }
                ID_RESET_KEYS => {
                    let c = AppConfig::default();
                    let ctrls = handles();
                    for (id, v) in HOTKEYS.into_iter().zip([
                        c.hotkey_capture,
                        c.hotkey_pin,
                        c.hotkey_toggle_pins,
                        c.hotkey_translate,
                        c.hotkey_record,
                        c.hotkey_record_pause,
                    ]) {
                        set_value(find_ctrl(&ctrls, id), &v);
                    }
                    return LRESULT(0);
                }
                ID_BTN_OPEN_SAVE_DIR => {
                    let dir =
                        resolve_default_save_dir(&get_ctrl_text(&handles(), ID_EDIT_SAVE_DIR));
                    if let Err(e) = std::fs::create_dir_all(&dir) {
                        show_msg_box(hwnd, "无法打开目录", &e.to_string(), true);
                    } else {
                        let path = to_wide_null(&dir.to_string_lossy());
                        let _ = ShellExecuteW(
                            hwnd,
                            windows::core::w!("open"),
                            PCWSTR(path.as_ptr()),
                            PCWSTR::null(),
                            PCWSTR::null(),
                            SW_SHOW,
                        );
                    }
                    return LRESULT(0);
                }
                ID_BTN_OPEN_RAPID_DIR => {
                    let dir = default_runtime_dir();
                    let _ = std::fs::create_dir_all(&dir);
                    let verb = to_wide_null("open");
                    let path_w = to_wide_null(&dir.to_string_lossy());
                    let _ = ShellExecuteW(
                        hwnd,
                        PCWSTR(verb.as_ptr()),
                        PCWSTR(path_w.as_ptr()),
                        PCWSTR::null(),
                        PCWSTR::null(),
                        SW_SHOW,
                    );
                    return LRESULT(0);
                }
                ID_BTN_DOWNLOAD_RAPID => {
                    let start = DIALOG_STATE.with(|s| {
                        let Ok(mut guard) = s.try_borrow_mut() else {
                            return None;
                        };
                        let st = guard.as_mut()?;
                        if st.downloading_rapid {
                            return None;
                        }
                        let tier = match get_combobox_idx(&st.controls, ID_CMB_RAPID_TIER) {
                            1 => RapidOcrModelTier::Server,
                            _ => RapidOcrModelTier::Mobile,
                        };
                        st.downloading_rapid = true;
                        let btn = find_ctrl(&st.controls, ID_BTN_DOWNLOAD_RAPID);
                        let (tx, rx) = mpsc::channel();
                        st.rapid_dl_rx = Some(rx);
                        Some((btn, tier, tx))
                    });
                    if let Some((btn, tier, tx)) = start {
                        let _ = EnableWindow(btn, false);
                        let dl_w = to_wide_null("下载中...");
                        let _ = SetWindowTextW(btn, PCWSTR(dl_w.as_ptr()));
                        let _ = InvalidateRect(btn, None, false);
                        let dir = default_runtime_dir();
                        let failed = tx.clone();
                        if let Err(e) = std::thread::Builder::new()
                            .name("lumipin-rapidocr-download".into())
                            .spawn(move || {
                                let res = download_runtime_and_models(&dir, tier, |status| {
                                    let _ = tx.send(RapidDlEvent::Progress(status.to_owned()));
                                    notify_download();
                                });
                                let _ = tx.send(RapidDlEvent::Done(
                                    res.map(|_| format!("PP-OCRv5 {tier:?} 已通过完整性检查。")),
                                ));
                                notify_download();
                            })
                        {
                            let _ = failed.send(RapidDlEvent::Done(Err(e.to_string())));
                            notify_download();
                        }
                    }
                    return LRESULT(0);
                }
                ID_BTN_TEST_TRANS | ID_TEST_OCR => {
                    let ctrls = handles();
                    let kind = match get_combobox_idx(&ctrls, ID_CMB_OCR_ENGINE) {
                        2 => OcrEngineKind::OpenAiVision,
                        _ => OcrEngineKind::CustomHttp,
                    };
                    let [url, model, key] = if cmd == ID_TEST_OCR {
                        [ID_EDIT_OCR_URL, ID_EDIT_OCR_MODEL, ID_EDIT_OCR_KEY]
                    } else {
                        [ID_EDIT_TRANS_URL, ID_EDIT_TRANS_MODEL, ID_EDIT_TRANS_KEY]
                    };
                    let start = DIALOG_STATE.with(|s| {
                        let Ok(mut guard) = s.try_borrow_mut() else {
                            return None;
                        };
                        let st = guard.as_mut()?;
                        if st.testing_api {
                            return None;
                        }
                        let api = CustomApiConfig {
                            base_url: get_ctrl_text(&ctrls, url),
                            model: get_ctrl_text(&ctrls, model),
                            api_key: get_ctrl_text(&ctrls, key),
                            encrypted_api_key: String::new(),
                        };
                        st.testing_api = true;
                        st.test_button = cmd;
                        let btn = find_ctrl(&st.controls, cmd);
                        let (tx, rx) = mpsc::channel();
                        st.test_rx = Some(rx);
                        let ticket = st.jobs.next();
                        Some((btn, api, tx, ticket))
                    });
                    if let Some((btn, api, tx, ticket)) = start {
                        let testing_w = to_wide_null("测试中...");
                        let _ = SetWindowTextW(btn, PCWSTR(testing_w.as_ptr()));
                        let _ = EnableWindow(btn, false);
                        let _ = InvalidateRect(btn, None, false);
                        let notify = hwnd.0 as isize;
                        if let Err(e) = TRANSLATE.latest(&ticket.clone(), move || {
                            let start = std::time::Instant::now();
                            let transport = Arc::new(CurrentTransport(ticket));
                            let res = if cmd == ID_TEST_OCR {
                                use crate::ocr::OcrBackend;
                                let test = crate::win::clipboard::BgraImage::new_solid(
                                    128, 64, 255, 255, 255, 255,
                                );
                                crate::ocr::custom_vision::CustomVisionOcrBackend::new(
                                    kind, api, transport,
                                )
                                .recognize(&test, "auto")
                                .map(|_| "接口已响应测试图".to_string())
                            } else {
                                test_openai_connection(&api, transport)
                            }
                            .map(|text| format!("{text} · {} ms", start.elapsed().as_millis()));
                            let _ = tx.send(res);
                            let _ = PostMessageW(
                                HWND(notify as *mut c_void),
                                WM_APP_TRANSLATE_READY,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }) {
                            DIALOG_STATE.with(|s| {
                                if let Ok(mut guard) = s.try_borrow_mut() {
                                    if let Some(ref mut st) = *guard {
                                        st.testing_api = false;
                                        st.test_rx = None;
                                        st.pending_box = Some(PendingBox {
                                            title: "测试未开始".into(),
                                            body: e,
                                            is_err: true,
                                        });
                                    }
                                }
                            });
                            let _ = EnableWindow(btn, true);
                            let _ = SetWindowTextW(
                                btn,
                                PCWSTR(
                                    to_wide_null(if cmd == ID_TEST_OCR {
                                        "测试 OCR 接口"
                                    } else {
                                        "测试翻译 API 连通性"
                                    })
                                    .as_ptr(),
                                ),
                            );
                            let _ = InvalidateRect(btn, None, false);
                        }
                    }
                    return LRESULT(0);
                }
                ID_BTN_SAVE => {
                    let controls = handles();
                    let Some(mut cfg) = DIALOG_STATE.with(|s| {
                        s.try_borrow()
                            .ok()
                            .and_then(|g| g.as_ref().map(|d| d.initial.clone()))
                    }) else {
                        return LRESULT(0);
                    };
                    let prior_engine = cfg.ocr_engine;
                    let fields = HOTKEYS.map(|id| get_ctrl_text(&controls, id));
                    let specs = fields.each_ref().map(String::as_str);
                    let valid = if specs[..4].contains(&"") {
                        Err("截屏、贴图、显隐和翻译热键不能为空".to_string())
                    } else {
                        crate::win::hotkey::change_keys(&specs, &specs, |_, _| Ok(()))
                    };
                    if let Err(e) = valid {
                        show_msg_box(hwnd, "快捷键设置无效", &e, true);
                        return LRESULT(0);
                    }
                    let [hk_cap, hk_pin, hk_tog, hk_translate, _, _] = fields;
                    cfg.hotkey_record = get_ctrl_text(&controls, ID_RECORD).trim().to_string();
                    cfg.hotkey_record_pause = get_ctrl_text(&controls, ID_PAUSE).trim().to_string();
                    cfg.record_auto_save = get_checkbox(&controls, ID_REC_SAVE);
                    cfg.record_audio = get_checkbox(&controls, 1125);
                    cfg.record_cursor = get_checkbox(&controls, 1126);
                    cfg.record_snapshot_visible = get_checkbox(&controls, 1127);
                    cfg.hotkey_translate = hk_translate;
                    cfg.hotkey_capture = hk_cap;
                    cfg.hotkey_pin = hk_pin;
                    cfg.hotkey_toggle_pins = hk_tog;
                    cfg.auto_start = get_checkbox(&controls, ID_CHK_AUTOSTART);
                    cfg.pin_auto_local_ocr = get_checkbox(&controls, ID_CHK_PIN_LOCAL_OCR);
                    cfg.last_save_dir = get_ctrl_text(&controls, ID_EDIT_SAVE_DIR);

                    let src_i = get_combobox_idx(&controls, ID_CMB_SRC_LANG);
                    let dst_i = get_combobox_idx(&controls, ID_CMB_DST_LANG);
                    if let Some((code, _)) = SOURCE_LANGUAGES.get(src_i) {
                        cfg.source_lang = (*code).to_string();
                    }
                    if let Some((code, _)) = TARGET_LANGUAGES.get(dst_i) {
                        cfg.target_lang = (*code).to_string();
                    }

                    cfg.ocr_engine = match get_combobox_idx(&controls, ID_CMB_OCR_ENGINE) {
                        0 => OcrEngineKind::RapidOcr,
                        2 => OcrEngineKind::OpenAiVision,
                        3 => OcrEngineKind::CustomHttp,
                        _ => OcrEngineKind::WinRt,
                    };
                    let new_tier = match get_combobox_idx(&controls, ID_CMB_RAPID_TIER) {
                        1 => RapidOcrModelTier::Server,
                        _ => RapidOcrModelTier::Mobile,
                    };
                    let new_accel = match get_combobox_idx(&controls, ID_CMB_RAPID_ACCEL) {
                        1 => RapidOcrAccelerator::Cpu,
                        _ => RapidOcrAccelerator::Auto,
                    };
                    if cfg.rapid_ocr_tier != new_tier
                        || cfg.rapid_ocr_accelerator != new_accel
                        || prior_engine == OcrEngineKind::RapidOcr && cfg.ocr_engine != prior_engine
                    {
                        unload_cached_engine();
                    }
                    cfg.rapid_ocr_tier = new_tier;
                    cfg.rapid_ocr_accelerator = new_accel;
                    cfg.vision_ocr_api.base_url = get_ctrl_text(&controls, ID_EDIT_OCR_URL);
                    cfg.vision_ocr_api.model = get_ctrl_text(&controls, ID_EDIT_OCR_MODEL);
                    cfg.vision_ocr_api.api_key = get_ctrl_text(&controls, ID_EDIT_OCR_KEY);

                    cfg.translate_engine = match get_combobox_idx(&controls, ID_CMB_TRANS_ENGINE) {
                        1 => TranslateEngineKind::OpenAiCompat,
                        _ => TranslateEngineKind::FreeMulti,
                    };
                    cfg.translate_fallback_to_free = get_checkbox(&controls, ID_CHK_FALLBACK_FREE);
                    cfg.translate_api.base_url = get_ctrl_text(&controls, ID_EDIT_TRANS_URL);
                    cfg.translate_api.model = get_ctrl_text(&controls, ID_EDIT_TRANS_MODEL);
                    cfg.translate_api.api_key = get_ctrl_text(&controls, ID_EDIT_TRANS_KEY);
                    DIALOG_STATE.with(|s| {
                        let mut state = s.borrow_mut();
                        let Some(st) = state.as_mut() else {
                            return;
                        };
                        st.outcome = SettingsDialogOutcome::Saved(Box::new(cfg));
                        st.done = true;
                    });
                    return LRESULT(0);
                }
                _ => {}
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CLOSE => {
            let _ = PostMessageW(hwnd, WM_COMMAND, WPARAM(ID_BTN_CANCEL as usize), LPARAM(0));
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[test]
#[ignore = "使用隐藏 Win32 设置窗口，验证各页切换与配置往返"]
fn native_settings_roundtrip() {
    use windows::Win32::UI::WindowsAndMessaging::*;
    let cfg = AppConfig {
        translate_engine: TranslateEngineKind::OpenAiCompat,
        ocr_engine: OcrEngineKind::RapidOcr,
        last_save_dir: std::env::temp_dir().to_string_lossy().to_string(),
        ..Default::default()
    };
    let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
    let runner = std::thread::spawn(move || unsafe {
        for _ in 0..150 {
            let cls = to_wide_null(SETTINGS_CLASS);
            if let Ok(h) = FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null()) {
                if GetWindowThreadProcessId(h, None) == tid {
                    for _ in 0..150 {
                        if GetDlgItem(h, ID_BTN_SAVE).is_ok() {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    for i in 0..5 {
                        let _ = PostMessageW(
                            h,
                            WM_LBUTTONDOWN,
                            WPARAM(0),
                            LPARAM(((95 + i * 50) << 16) | 50),
                        );
                    }
                    let _ = PostMessageW(h, WM_COMMAND, WPARAM(ID_BTN_SAVE as usize), LPARAM(0));
                    return;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
    });
    let outcome = show_settings_dialog(HWND::default(), &cfg, false);
    runner.join().unwrap();
    let SettingsDialogOutcome::Saved(saved) = outcome else {
        panic!("未返回设置");
    };
    assert_eq!(saved.hotkey_translate, cfg.hotkey_translate);
    assert_eq!(saved.translate_engine, cfg.translate_engine);
    assert_eq!(saved.ocr_engine, cfg.ocr_engine);
    assert_eq!(saved.record_cursor, cfg.record_cursor);
}
