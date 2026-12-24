use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn add_ctrl(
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

pub(super) unsafe fn build_settings_controls(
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
    let cancel_button = add_ctrl(
        hwnd,
        hinst,
        theme.font_body,
        dpi_scale,
        "BUTTON",
        "取消下载",
        WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
        cx + 410,
        y,
        108,
        30,
        ID_CANCEL_DOWNLOAD,
        CtrlGroup::OcrRapid,
        false,
        controls,
    );
    let _ = EnableWindow(cancel_button, false);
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
