//! 按需创建、关闭即销毁的原生轻量设置中心（不占静默后台内存）。
//! 涵盖：全局热键与开机自启、默认语种、双轨 OCR / 自定义 Vision 接口、双轨翻译 / OpenAI 兼容接口与一键测试连接。

use crate::config::{AppConfig, CustomApiConfig, OcrEngineKind, TranslateEngineKind};
use crate::translate::http::WinHttpTransport;
use crate::translate::openai_compat::test_openai_connection;
use crate::translate::{SOURCE_LANGUAGES, TARGET_LANGUAGES};
use crate::win::hotkey::parse_hotkey;
use crate::win::to_wide_null;
use std::cell::RefCell;
use std::sync::Arc;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, GetStockObject, HFONT, HGDIOBJ, WHITE_BRUSH,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowTextLengthW, GetWindowTextW, IsDialogMessageW, LoadCursorW, MessageBoxW,
    RegisterClassW, SendMessageW, SetWindowTextW, ShowWindow, TranslateMessage, BM_GETCHECK,
    BM_SETCHECK, BS_AUTOCHECKBOX, BS_PUSHBUTTON, CBS_DROPDOWNLIST, CB_ADDSTRING, CB_GETCURSEL,
    CB_SETCURSEL, ES_AUTOHSCROLL, ES_PASSWORD, HMENU, IDC_ARROW, MB_ICONERROR, MB_ICONINFORMATION,
    MB_OK, MSG, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_SETFONT,
    WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};

const SETTINGS_CLASS: &str = "LumiPin_SettingsDialogClass";

const ID_EDIT_HK_CAP: i32 = 1001;
const ID_EDIT_HK_PIN: i32 = 1002;
const ID_EDIT_HK_TOGGLE: i32 = 1003;
const ID_CHK_AUTOSTART: i32 = 1004;
const ID_CHK_PIN_LOCAL_OCR: i32 = 1005;

const ID_CMB_SRC_LANG: i32 = 1010;
const ID_CMB_DST_LANG: i32 = 1011;

const ID_CMB_OCR_ENGINE: i32 = 1020;
const ID_EDIT_OCR_URL: i32 = 1021;
const ID_EDIT_OCR_MODEL: i32 = 1022;
const ID_EDIT_OCR_KEY: i32 = 1023;

const ID_CMB_TRANS_ENGINE: i32 = 1030;
const ID_CHK_FALLBACK_FREE: i32 = 1031;
const ID_EDIT_TRANS_URL: i32 = 1032;
const ID_EDIT_TRANS_MODEL: i32 = 1033;
const ID_EDIT_TRANS_KEY: i32 = 1034;
const ID_BTN_TEST_TRANS: i32 = 1035;

const ID_BTN_SAVE: i32 = 1090;
const ID_BTN_CANCEL: i32 = 1091;

struct DialogState {
    initial: AppConfig,
    result: Option<AppConfig>,
    done: bool,
    portable: bool,
    controls: Vec<(i32, HWND)>,
}

thread_local! {
    static DIALOG_STATE: RefCell<Option<DialogState>> = const { RefCell::new(None) };
}

/// 打开模态设置窗口；保存返回 `Some(AppConfig)`，取消返回 `None`；退出前销毁全部窗口句柄。
pub fn show_settings_dialog(
    owner: HWND,
    current: &AppConfig,
    portable: bool,
) -> Option<AppConfig> {
    let class_w = to_wide_null(SETTINGS_CLASS);
    let title = if portable {
        "LumiPin 设置中心（便携模式：API Key 明文保存于 data\\config.json）"
    } else {
        "LumiPin 设置中心（标准模式：API Key 经 Windows DPAPI 加密保护）"
    };
    let title_w = to_wide_null(title);

    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(settings_wnd_proc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH(GetStockObject(WHITE_BRUSH).0),
            lpszClassName: PCWSTR(class_w.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            260,
            120,
            620,
            640,
            owner,
            None,
            hinst,
            None,
        )
        .ok()?;

        let font_name = to_wide_null("Microsoft YaHei UI");
        let hfont: HFONT = CreateFontW(
            -14,
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            1,
            0,
            0,
            5,
            0,
            PCWSTR(font_name.as_ptr()),
        );

        let mut controls = Vec::new();
        build_settings_controls(hwnd, hinst, hfont, current, &mut controls);

        DIALOG_STATE.with(|s| {
            *s.borrow_mut() = Some(DialogState {
                initial: current.clone(),
                result: None,
                done: false,
                portable,
                controls,
            });
        });

        let _ = ShowWindow(hwnd, SW_SHOW);
        let mut msg = MSG::default();
        loop {
            let done = DIALOG_STATE.with(|s| s.borrow().as_ref().is_none_or(|d| d.done));
            if done {
                break;
            }
            let r = GetMessageW(&mut msg, HWND::default(), 0, 0);
            if r.0 <= 0 {
                break;
            }
            if !IsDialogMessageW(hwnd, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        let out = DIALOG_STATE.with(|s| s.borrow_mut().take().and_then(|d| d.result));
        let _ = DestroyWindow(hwnd);
        if !hfont.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(hfont.0));
        }
        out
    }
}

unsafe fn add_ctrl(
    parent: HWND,
    hinst: HINSTANCE,
    hfont: HFONT,
    cls: &str,
    text: &str,
    style: WINDOW_STYLE,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: i32,
    controls: &mut Vec<(i32, HWND)>,
) -> HWND {
    let cls_w = to_wide_null(cls);
    let txt_w = to_wide_null(text);
    let ctrl = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        PCWSTR(cls_w.as_ptr()),
        PCWSTR(txt_w.as_ptr()),
        WS_CHILD | WS_VISIBLE | style,
        x,
        y,
        w,
        h,
        parent,
        HMENU(id as isize as *mut _),
        hinst,
        None,
    )
    .unwrap_or_default();
    let _ = SendMessageW(ctrl, WM_SETFONT, WPARAM(hfont.0 as usize), LPARAM(1));
    if id > 0 {
        controls.push((id, ctrl));
    }
    ctrl
}

unsafe fn build_settings_controls(
    hwnd: HWND,
    hinst: HINSTANCE,
    hfont: HFONT,
    cfg: &AppConfig,
    controls: &mut Vec<(i32, HWND)>,
) {
    let mut y = 16;
    let label = |y: i32, x: i32, w: i32, t: &str, ctrls: &mut Vec<(i32, HWND)>| {
        add_ctrl(hwnd, hinst, hfont, "STATIC", t, WINDOW_STYLE(0), x, y + 3, w, 22, 0, ctrls);
    };

    // 1. 快捷键与常规
    label(y, 20, 560, "【常规与全局热键（默认对齐 PixPin）】", controls);
    y += 28;
    label(y, 20, 88, "截屏热键：", controls);
    add_ctrl(
        hwnd, hinst, hfont, "EDIT", &cfg.hotkey_capture,
        WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        108, y, 100, 24, ID_EDIT_HK_CAP, controls,
    );
    label(y, 224, 88, "贴图热键：", controls);
    add_ctrl(
        hwnd, hinst, hfont, "EDIT", &cfg.hotkey_pin,
        WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        312, y, 100, 24, ID_EDIT_HK_PIN, controls,
    );
    label(y, 424, 70, "显隐贴图：", controls);
    add_ctrl(
        hwnd, hinst, hfont, "EDIT", &cfg.hotkey_toggle_pins,
        WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        494, y, 96, 24, ID_EDIT_HK_TOGGLE, controls,
    );

    y += 32;
    let chk_auto = add_ctrl(
        hwnd, hinst, hfont, "BUTTON", "登录 Windows 时开机自启（普通用户权限）",
        WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
        20, y, 290, 24, ID_CHK_AUTOSTART, controls,
    );
    let _ = SendMessageW(chk_auto, BM_SETCHECK, WPARAM(usize::from(cfg.auto_start)), LPARAM(0));

    let chk_pre_ocr = add_ctrl(
        hwnd, hinst, hfont, "BUTTON", "贴图后台自动本地离线预 OCR（支撑直接划词）",
        WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
        315, y, 280, 24, ID_CHK_PIN_LOCAL_OCR, controls,
    );
    let _ = SendMessageW(
        chk_pre_ocr,
        BM_SETCHECK,
        WPARAM(usize::from(cfg.pin_auto_local_ocr)),
        LPARAM(0),
    );

    // 2. 默认翻译语种
    y += 38;
    label(y, 20, 560, "【默认识别与翻译语种】", controls);
    y += 28;
    label(y, 20, 88, "源语言：", controls);
    let cmb_src = add_ctrl(
        hwnd, hinst, hfont, "COMBOBOX", "",
        WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
        108, y, 160, 220, ID_CMB_SRC_LANG, controls,
    );
    let mut src_idx = 0usize;
    for (i, (code, name)) in SOURCE_LANGUAGES.iter().enumerate() {
        let w = to_wide_null(name);
        let _ = SendMessageW(cmb_src, CB_ADDSTRING, WPARAM(0), LPARAM(w.as_ptr() as isize));
        if cfg.source_lang.eq_ignore_ascii_case(code) {
            src_idx = i;
        }
    }
    let _ = SendMessageW(cmb_src, CB_SETCURSEL, WPARAM(src_idx), LPARAM(0));

    label(y, 300, 88, "目标语言：", controls);
    let cmb_dst = add_ctrl(
        hwnd, hinst, hfont, "COMBOBOX", "",
        WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
        390, y, 180, 220, ID_CMB_DST_LANG, controls,
    );
    let mut dst_idx = 0usize;
    for (i, (code, name)) in TARGET_LANGUAGES.iter().enumerate() {
        let w = to_wide_null(name);
        let _ = SendMessageW(cmb_dst, CB_ADDSTRING, WPARAM(0), LPARAM(w.as_ptr() as isize));
        if cfg.target_lang.eq_ignore_ascii_case(code) {
            dst_idx = i;
        }
    }
    let _ = SendMessageW(cmb_dst, CB_SETCURSEL, WPARAM(dst_idx), LPARAM(0));

    // 3. OCR 引擎与预留高精度接口
    y += 40;
    label(y, 20, 560, "【OCR 文字识别引擎（默认零配置 Win11 离线 OCR，可切自定义视觉接口）】", controls);
    y += 28;
    label(y, 20, 88, "主动引擎：", controls);
    let cmb_ocr = add_ctrl(
        hwnd, hinst, hfont, "COMBOBOX", "",
        WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
        108, y, 320, 140, ID_CMB_OCR_ENGINE, controls,
    );
    for lbl in [
        "Windows 11 系统离线 OCR（免费免配置，推荐）",
        "OpenAI 兼容多模态 Vision API（高精度多语种）",
        "自定义轻量 JSON HTTP OCR 服务（RapidOCR/Umi-OCR）",
    ] {
        let w = to_wide_null(lbl);
        let _ = SendMessageW(cmb_ocr, CB_ADDSTRING, WPARAM(0), LPARAM(w.as_ptr() as isize));
    }
    let ocr_idx = match cfg.ocr_engine {
        OcrEngineKind::WinRt => 0,
        OcrEngineKind::OpenAiVision => 1,
        OcrEngineKind::CustomHttp => 2,
    };
    let _ = SendMessageW(cmb_ocr, CB_SETCURSEL, WPARAM(ocr_idx), LPARAM(0));

    y += 32;
    label(y, 20, 88, "OCR 地址：", controls);
    add_ctrl(
        hwnd, hinst, hfont, "EDIT", &cfg.vision_ocr_api.base_url,
        WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        108, y, 480, 24, ID_EDIT_OCR_URL, controls,
    );
    y += 30;
    label(y, 20, 88, "OCR 模型：", controls);
    add_ctrl(
        hwnd, hinst, hfont, "EDIT", &cfg.vision_ocr_api.model,
        WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        108, y, 180, 24, ID_EDIT_OCR_MODEL, controls,
    );
    label(y, 300, 74, "API Key：", controls);
    add_ctrl(
        hwnd, hinst, hfont, "EDIT", &cfg.vision_ocr_api.api_key,
        WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32 | ES_PASSWORD as u32),
        374, y, 214, 24, ID_EDIT_OCR_KEY, controls,
    );

    // 4. 翻译引擎与高精度 OpenAI 兼容配置
    y += 40;
    label(y, 20, 560, "【原位截图翻译引擎（支持零配置免费多源 & 高精度大模型合批）】", controls);
    y += 28;
    label(y, 20, 88, "翻译引擎：", controls);
    let cmb_tr = add_ctrl(
        hwnd, hinst, hfont, "COMBOBOX", "",
        WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32),
        108, y, 270, 120, ID_CMB_TRANS_ENGINE, controls,
    );
    for lbl in [
        "免配置免费多源（Bing/Google/有道）",
        "高精度 OpenAI 兼容 API（DeepSeek/豆包/Gemini/GPT）",
    ] {
        let w = to_wide_null(lbl);
        let _ = SendMessageW(cmb_tr, CB_ADDSTRING, WPARAM(0), LPARAM(w.as_ptr() as isize));
    }
    let tr_idx = match cfg.translate_engine {
        TranslateEngineKind::FreeMulti => 0,
        TranslateEngineKind::OpenAiCompat => 1,
    };
    let _ = SendMessageW(cmb_tr, CB_SETCURSEL, WPARAM(tr_idx), LPARAM(0));

    let chk_fb = add_ctrl(
        hwnd, hinst, hfont, "BUTTON", "失败自动回退免费源",
        WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
        392, y, 196, 24, ID_CHK_FALLBACK_FREE, controls,
    );
    let _ = SendMessageW(
        chk_fb,
        BM_SETCHECK,
        WPARAM(usize::from(cfg.translate_fallback_to_free)),
        LPARAM(0),
    );

    y += 32;
    label(y, 20, 88, "Base URL：", controls);
    add_ctrl(
        hwnd, hinst, hfont, "EDIT", &cfg.translate_api.base_url,
        WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        108, y, 480, 24, ID_EDIT_TRANS_URL, controls,
    );
    y += 30;
    label(y, 20, 88, "Model：", controls);
    add_ctrl(
        hwnd, hinst, hfont, "EDIT", &cfg.translate_api.model,
        WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
        108, y, 180, 24, ID_EDIT_TRANS_MODEL, controls,
    );
    label(y, 300, 74, "API Key：", controls);
    add_ctrl(
        hwnd, hinst, hfont, "EDIT", &cfg.translate_api.api_key,
        WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32 | ES_PASSWORD as u32),
        374, y, 214, 24, ID_EDIT_TRANS_KEY, controls,
    );

    y += 34;
    add_ctrl(
        hwnd, hinst, hfont, "BUTTON", "测试翻译 API 连通性",
        WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
        108, y, 170, 28, ID_BTN_TEST_TRANS, controls,
    );

    // 底部操作栏
    y += 56;
    add_ctrl(
        hwnd, hinst, hfont, "BUTTON", "保存并生效",
        WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
        380, y, 100, 32, ID_BTN_SAVE, controls,
    );
    add_ctrl(
        hwnd, hinst, hfont, "BUTTON", "取消",
        WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
        492, y, 96, 32, ID_BTN_CANCEL, controls,
    );
}

unsafe fn find_ctrl(ctrls: &[(i32, HWND)], id: i32) -> HWND {
    ctrls
        .iter()
        .find(|(cid, _)| *cid == id)
        .map(|(_, h)| *h)
        .unwrap_or_default()
}

unsafe fn get_ctrl_text(ctrls: &[(i32, HWND)], id: i32) -> String {
    let h = find_ctrl(ctrls, id);
    let len = GetWindowTextLengthW(h);
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    let n = GetWindowTextW(h, &mut buf) as usize;
    String::from_utf16_lossy(&buf[..n]).trim().to_string()
}

unsafe fn get_checkbox(ctrls: &[(i32, HWND)], id: i32) -> bool {
    let h = find_ctrl(ctrls, id);
    SendMessageW(h, BM_GETCHECK, WPARAM(0), LPARAM(0)).0 != 0
}

unsafe fn get_combobox_idx(ctrls: &[(i32, HWND)], id: i32) -> usize {
    let h = find_ctrl(ctrls, id);
    let idx = SendMessageW(h, CB_GETCURSEL, WPARAM(0), LPARAM(0)).0;
    if idx < 0 { 0 } else { idx as usize }
}

unsafe fn show_msg_box(owner: HWND, title: &str, body: &str, is_err: bool) {
    let t = to_wide_null(title);
    let b = to_wide_null(body);
    let _ = MessageBoxW(
        owner,
        PCWSTR(b.as_ptr()),
        PCWSTR(t.as_ptr()),
        MB_OK | if is_err { MB_ICONERROR } else { MB_ICONINFORMATION },
    );
}

unsafe extern "system" fn settings_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let cmd = (wparam.0 & 0xFFFF) as i32;
            match cmd {
                ID_BTN_CANCEL => {
                    DIALOG_STATE.with(|s| {
                        if let Some(ref mut st) = *s.borrow_mut() {
                            st.result = None;
                            st.done = true;
                        }
                    });
                    return LRESULT(0);
                }
                ID_BTN_TEST_TRANS => {
                    let api = DIALOG_STATE.with(|s| {
                        s.borrow().as_ref().map(|st| CustomApiConfig {
                            base_url: get_ctrl_text(&st.controls, ID_EDIT_TRANS_URL),
                            model: get_ctrl_text(&st.controls, ID_EDIT_TRANS_MODEL),
                            api_key: get_ctrl_text(&st.controls, ID_EDIT_TRANS_KEY),
                            encrypted_api_key: String::new(),
                        })
                    });
                    if let Some(api) = api {
                        let btn = DIALOG_STATE.with(|s| {
                            s.borrow()
                                .as_ref()
                                .map(|st| find_ctrl(&st.controls, ID_BTN_TEST_TRANS))
                                .unwrap_or_default()
                        });
                        let testing_w = to_wide_null("测试中...");
                        let _ = SetWindowTextW(btn, PCWSTR(testing_w.as_ptr()));
                        let _ = EnableWindow(btn, false);
                        let res = test_openai_connection(&api, Arc::new(WinHttpTransport));
                        let normal_w = to_wide_null("测试翻译 API 连通性");
                        let _ = SetWindowTextW(btn, PCWSTR(normal_w.as_ptr()));
                        let _ = EnableWindow(btn, true);
                        match res {
                            Ok(ok_msg) => show_msg_box(hwnd, "连通性测试成功", &ok_msg, false),
                            Err(err) => show_msg_box(hwnd, "连通性测试失败", &err, true),
                        }
                    }
                    return LRESULT(0);
                }
                ID_BTN_SAVE => {
                    let collected = DIALOG_STATE.with(|s| {
                        let guard = s.borrow();
                        let st = guard.as_ref()?;
                        let hk_cap = get_ctrl_text(&st.controls, ID_EDIT_HK_CAP);
                        let hk_pin = get_ctrl_text(&st.controls, ID_EDIT_HK_PIN);
                        let hk_tog = get_ctrl_text(&st.controls, ID_EDIT_HK_TOGGLE);
                        if let Err(e) = parse_hotkey(&hk_cap) {
                            return Some(Err(format!("截屏热键无效：{e}")));
                        }
                        if let Err(e) = parse_hotkey(&hk_pin) {
                            return Some(Err(format!("贴图热键无效：{e}")));
                        }
                        if let Err(e) = parse_hotkey(&hk_tog) {
                            return Some(Err(format!("显隐贴图热键无效：{e}")));
                        }
                        let mut cfg = st.initial.clone();
                        cfg.hotkey_capture = hk_cap;
                        cfg.hotkey_pin = hk_pin;
                        cfg.hotkey_toggle_pins = hk_tog;
                        cfg.auto_start = get_checkbox(&st.controls, ID_CHK_AUTOSTART);
                        cfg.pin_auto_local_ocr = get_checkbox(&st.controls, ID_CHK_PIN_LOCAL_OCR);

                        let src_i = get_combobox_idx(&st.controls, ID_CMB_SRC_LANG);
                        let dst_i = get_combobox_idx(&st.controls, ID_CMB_DST_LANG);
                        if let Some((code, _)) = SOURCE_LANGUAGES.get(src_i) {
                            cfg.source_lang = (*code).to_string();
                        }
                        if let Some((code, _)) = TARGET_LANGUAGES.get(dst_i) {
                            cfg.target_lang = (*code).to_string();
                        }

                        cfg.ocr_engine = match get_combobox_idx(&st.controls, ID_CMB_OCR_ENGINE) {
                            1 => OcrEngineKind::OpenAiVision,
                            2 => OcrEngineKind::CustomHttp,
                            _ => OcrEngineKind::WinRt,
                        };
                        cfg.vision_ocr_api.base_url = get_ctrl_text(&st.controls, ID_EDIT_OCR_URL);
                        cfg.vision_ocr_api.model = get_ctrl_text(&st.controls, ID_EDIT_OCR_MODEL);
                        cfg.vision_ocr_api.api_key = get_ctrl_text(&st.controls, ID_EDIT_OCR_KEY);

                        cfg.translate_engine =
                            match get_combobox_idx(&st.controls, ID_CMB_TRANS_ENGINE) {
                                1 => TranslateEngineKind::OpenAiCompat,
                                _ => TranslateEngineKind::FreeMulti,
                            };
                        cfg.translate_fallback_to_free =
                            get_checkbox(&st.controls, ID_CHK_FALLBACK_FREE);
                        cfg.translate_api.base_url =
                            get_ctrl_text(&st.controls, ID_EDIT_TRANS_URL);
                        cfg.translate_api.model =
                            get_ctrl_text(&st.controls, ID_EDIT_TRANS_MODEL);
                        cfg.translate_api.api_key = get_ctrl_text(&st.controls, ID_EDIT_TRANS_KEY);
                        let _ = st.portable;
                        Some(Ok(cfg))
                    });
                    match collected {
                        Some(Ok(new_cfg)) => {
                            DIALOG_STATE.with(|s| {
                                if let Some(ref mut st) = *s.borrow_mut() {
                                    st.result = Some(new_cfg);
                                    st.done = true;
                                }
                            });
                        }
                        Some(Err(msg)) => {
                            show_msg_box(hwnd, "配置校验失败", &msg, true);
                        }
                        None => {}
                    }
                    return LRESULT(0);
                }
                _ => {}
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CLOSE => {
            DIALOG_STATE.with(|s| {
                if let Some(ref mut st) = *s.borrow_mut() {
                    st.result = None;
                    st.done = true;
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
