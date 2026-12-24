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
    default_runtime_dir, download_cancellable, inspect_status, unload_cached_engine,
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
const ID_CANCEL_DOWNLOAD: i32 = 1148;
static CANCEL_DOWNLOAD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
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
            let _ = EnableWindow(
                find_ctrl(&handles(), ID_CANCEL_DOWNLOAD),
                !CANCEL_DOWNLOAD.load(std::sync::atomic::Ordering::Acquire),
            );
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

mod controls;
use controls::*;

mod paint;
use paint::*;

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
                        return LRESULT(if focused {
                            st.theme.br_input_focus.0
                        } else {
                            st.theme.br_input.0
                        } as isize);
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
                                if CANCEL_DOWNLOAD.load(std::sync::atomic::Ordering::Acquire)
                                    && res.is_err()
                                {
                                    continue;
                                }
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
                let _ = EnableWindow(find_ctrl(&handles(), ID_CANCEL_DOWNLOAD), false);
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
                        if let Some(c) = st.controls.iter().find(|c| c.hwnd == target && c.is_edit)
                        {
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
                ID_CANCEL_DOWNLOAD => {
                    CANCEL_DOWNLOAD.store(true, std::sync::atomic::Ordering::Release);
                    let h = handles();
                    let _ = EnableWindow(find_ctrl(&h, ID_CANCEL_DOWNLOAD), false);
                    set_value(find_ctrl(&h, ID_BTN_DOWNLOAD_RAPID), "正在取消…");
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
                        CANCEL_DOWNLOAD.store(false, std::sync::atomic::Ordering::Release);
                        let _ = EnableWindow(find_ctrl(&handles(), ID_CANCEL_DOWNLOAD), true);
                        let dl_w = to_wide_null("下载中...");
                        let _ = SetWindowTextW(btn, PCWSTR(dl_w.as_ptr()));
                        let _ = InvalidateRect(btn, None, false);
                        let dir = default_runtime_dir();
                        let failed = tx.clone();
                        if let Err(e) = std::thread::Builder::new()
                            .name("lumipin-rapidocr-download".into())
                            .spawn(move || {
                                let res =
                                    download_cancellable(&dir, tier, &CANCEL_DOWNLOAD, |status| {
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
