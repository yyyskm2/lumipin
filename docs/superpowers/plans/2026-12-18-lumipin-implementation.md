# LumiPin 完整实施方案（M1–M5）

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 从零构建纯 Rust + Windows 11 原生底层 API 截图、贴图、标注、OCR、原位覆盖翻译与滚动长截图单文件应用 `LumiPin`（`lumipin.exe`）。

**Architecture:** 单进程共享一套 `D3D11 + Direct2D + DirectWrite + DirectComposition` 图形上下文，按显示器独立创建 Per-Monitor V2 DPI 截屏遮罩窗，统一使用虚拟桌面物理像素坐标系（`VirtualScreenPx`）串联截屏、可二次编辑矢量标注、多贴图窗口、本地离线 WinRT / 可插拔 Vision OCR、WinHTTP 免费多源与 OpenAI 兼容高精度原位翻译，以及纯 Rust 特征行 SAD/NCC 滚动长截图拼接。

**Tech Stack:** Rust 2021、`windows 0.58`（最小按需 features）、`serde` / `serde_json`、`rqrr`（纯 Rust 轻量二维码解码）、Windows 原生 WIC / DPAPI / WinHTTP / WinRT `Windows.Media.Ocr` / DWM Acrylic / IMM32 / UI Automation。

**Spec:** `docs/superpowers/specs/2026-12-18-lumipin-design.md`

## Global Constraints

- 严格单进程（1 个），禁止 Electron、WebView2/Chromium、Qt、OpenCV、ONNX Runtime、Tokio、Reqwest、OpenSSL 或跨平台重型 GUI 框架。
- 禁止用 `powershell.exe` / `cmd.exe` / `python` 等外部子进程实现内置能力。
- Release 构建：`opt-level = "z"`, `lto = true`, `codegen-units = 1`, `strip = true`, `panic = "abort"`；单文件目标 **~1.5–2.5 MB**，零 warnings。
- 分层内存红线：冷启动静默 ~6–12 MB；使用过 GPU/OCR 且关闭全部贴图后通过释放大位图/SwapChain + `IDXGIDevice3::Trim()` + `K32EmptyWorkingSet` 回落至 ~10–25 MB，零持续泄漏。
- 默认免管理员权限；API Key 在标准模式下经 Windows 原生 DPAPI 加密持久化，便携模式（存在 `portable.flag`）读写同目录 `data\`。
- 贴图后台自动预 OCR **强制限定仅用本地离线 `WinRtOcrBackend`**，绝不静默上传付费云端 API。
- 代码注释与 Git 提交信息均使用简体中文（`<type>(<scope>): <中文说明>`）。

## Review Focus

1. **多屏混拼 DPI 与负坐标副屏**：副屏位于主屏左侧（`x < 0`）且缩放分别为 100% 与 150% 时，选区、放大镜取色坐标、标注回写和工具条屏幕夹紧不得偏移或越界。
2. **矢量标注二次编辑与命令栈一致性**：移动/变形/改属性/双击改字/橡皮擦删除后连续 `Ctrl+Z` / `Ctrl+Y`，以及删除序号气泡后新气泡序号递增，不能出现状态错乱或索引越界。
3. **贴图交叉状态安全边界**：贴图带标注 + 原位译文 + 旋转 90°/翻转后，`Tab` 切换原图/译图、划词复制（译图复制译文/原图复制原文）及配置了云端 Vision OCR 时后台预 OCR 绝不发公网请求。
4. **免费多源合批翻译分隔符遭破坏降级 & 乱序防抖**：某翻译源吞掉或改写合批分隔符时必须无损降级为逐块翻译，且高并发切换语言时旧 `request_id` 不得覆盖新译文。
5. **滚动长截图固定顶栏/底栏与滚动过快保护**：存在固定导航栏和底部栏的页面拼接不得重复粘连顶栏；连续两帧无重叠时必须报错提示“滚动过快”而不污染画布；高度逼近 30,000 px 时平滑封顶。

---

### Task 1 (M1): 工程骨架、配置/DPAPI、双坐标系与共享图形底座

**Files:**
- Create: `Cargo.toml`, `build.rs`, `assets/app.manifest`, `assets/lumipin.rc`, `assets/lumipin.ico`, `AGENTS.md`, `src/lib.rs`, `src/coords.rs`, `src/config.rs`, `src/win/mod.rs`, `src/win/gpu.rs`, `src/win/hotkey.rs`, `src/win/tray.rs`, `src/win/clipboard.rs`

**Interfaces:**
- Produces:
  - `coords::{PointPx, RectPx, RectDip, MonitorInfo, VirtualDesktop, clamp_floating_rect}`
  - `config::{AppConfig, DataPaths, CustomApiConfig, VisionOcrMode, OcrEngineKind, TranslateEngineKind, load_config, save_config, protect_secret_dpapi, unprotect_secret_dpapi}`
  - `win::gpu::{SharedGpu, TrimMemory}`
  - `win::hotkey::{parse_hotkey, format_hotkey, register_global_hotkey, unregister_global_hotkey, set_auto_start, is_auto_start_enabled}`
  - `win::tray::{TrayIcon, TrayAction, show_tray_menu, create_app_icon}`
  - `win::clipboard::{BgraImage, copy_image_to_clipboard, read_clipboard_content, ClipboardContent, save_image_wic, encode_png_wic}`

- [ ] **Step 1:** 编写 `coords` 与 `config` + `hotkey` 单元测试（含负坐标副屏、跨 100%/150% DPI 映射、工具条边界夹紧、DPAPI 加解密往返、便携模式路径切换、热键解析与冲突回滚），验证 RED。
- [ ] **Step 2:** 创建最小按需 features `Cargo.toml`、`build.rs`、`assets/`（自动生成多分辨率 `lumipin.ico` + manifest + rc）并实现 `coords.rs`、`config.rs`、`win/gpu.rs`、`win/hotkey.rs`、`win/tray.rs`、`win/clipboard.rs`（基于 Windows 原生 WIC 进行零额外依赖 PNG/JPG/BMP 编解码）。
- [ ] **Step 3:** 运行 `cargo test` 验证全部测试 GREEN，提交 M1 底座。

---

### Task 2 (M1): 桌面冻结快照、DWM+UIA 智能吸附与多屏截屏交互状态机

**Files:**
- Create: `src/capture/mod.rs`, `src/capture/detect.rs`, `src/capture/session.rs`, `src/win/overlay.rs`

**Interfaces:**
- Consumes: `coords::*`, `win::gpu::SharedGpu`, `win::clipboard::BgraImage`
- Produces:
  - `capture::{DesktopSnapshot, capture_virtual_desktop, sample_pixel_rgb, format_color}`
  - `capture::detect::{WindowRect, collect_visible_window_rects, hit_test_window_rect, UiaProbeWorker}`
  - `capture::session::{CaptureSession, CapturePhase, SelectionHandle, MagnifierState, CaptureAction}`
  - `win::overlay::{OverlayManager, OverlayCommand}`

- [ ] **Step 1:** 编写截屏状态机、像素取色（HEX/RGB 切换）、窗口 Z-Order 吸附、1px 方向键微调、右键回退/退出、多屏负坐标采样与选区裁剪测试，验证 RED。
- [ ] **Step 2:** 实现 `capture/mod.rs`（高速多屏 32bpp DIB 快照 + HDR 状态检测与 DXGI 回退）、`capture/detect.rs`（DWM 扩展边界枚举过滤 Cloaked 窗 + 后台 UIA 单线程探测）、`capture/session.rs`、`win/overlay.rs`（按显示器独立 Per-Monitor V2 DPI Overlay 窗 + Lumina 通透浅色磨砂放大镜/尺寸徽章）。
- [ ] **Step 3:** 运行 `cargo test` 验证 GREEN，提交 M1 截屏模块。

---

### Task 3 (M2): 非破坏性矢量标注、局部马赛克/模糊、IMM32 文字与事后二次编辑

**Files:**
- Create: `src/annotate/mod.rs`, `src/annotate/mosaic.rs`, `src/win/text_input.rs`
- Modify: `src/capture/session.rs`, `src/win/overlay.rs`

**Interfaces:**
- Consumes: `coords::*`, `win::clipboard::BgraImage`
- Produces:
  - `annotate::{AnnotationTool, AnnotationStyle, AnnotationItem, AnnotationKind, AnnotationDoc, EditHandle, AnnotationCommand}`
  - `annotate::mosaic::{apply_mosaic_blocks, apply_box_blur_region}`
  - `win::text_input::{MultilineTextInput, TextEditAction}`

- [ ] **Step 1:** 编写 9 类矢量标注创建、事后命中测试（矩形/椭圆/箭头/折线/画笔/荧光笔/马赛克/文字/序号气泡）、选中移动/拖拽控制点缩放/属性回写/双击改字、橡皮擦删除、序号气泡删后重算、命令式 Undo/Redo 全流程、以及马赛克/模糊与 IMM32 多行中文输入单元测试，验证 RED。
- [ ] **Step 2:** 实现 `annotate/mod.rs`、`annotate/mosaic.rs`、`win/text_input.rs`，并在 `win/overlay.rs` 集成 Lumina 磨砂悬浮主工具条、二级属性条、矢量标注 D2D 渲染、控制手柄渲染与最终图像无损合成导出（`render_annotated_image`）。
- [ ] **Step 3:** 运行 `cargo test` 验证 GREEN，提交 M2 标注模块。

---

### Task 4 (M3): 灵魂贴图（Pin）体系与贴图本地离线划词 OCR

**Files:**
- Create: `src/ocr/mod.rs`, `src/ocr/winrt_ocr.rs`, `src/pin/mod.rs`, `src/pin/window.rs`

**Interfaces:**
- Consumes: `coords::*`, `annotate::AnnotationDoc`, `win::gpu::SharedGpu`, `win::clipboard::*`, `win::text_input::MultilineTextInput`
- Produces:
  - `ocr::{OcrWord, OcrLine, OcrBlock, OcrDocument, OcrBackend, OcrRequest, cluster_lines_to_blocks}`
  - `ocr::winrt_ocr::{WinRtOcrBackend, list_installed_ocr_languages}`
  - `pin::{PinId, PinTransform, PinDocument, PinManager, PinHitZone, PinHistoryEntry}`
  - `pin::window::{PinWindow, PinWindowAction}`

- [ ] **Step 1:** 编写贴图数据模型与交互单测（缩放 10%–500% 夹紧、透明度 15%–100%、`Ctrl+R`/翻转正逆坐标变换、译图态划词复制译文 vs 原图态划词复制原文、划词区 vs 空白区拖动防冲突、`Alt` 强制拖动、最近关闭 3 张历史栈、以及确保贴图后台预 OCR 绝不触发云端后端的隐私边界测试），验证 RED。
- [ ] **Step 2:** 实现 `ocr/mod.rs`（核心数据结构与段落聚类）、`ocr/winrt_ocr.rs`（Win11 原生 `Windows.Media.Ocr` 零落盘内存 `SoftwareBitmap` 识别 + 语言包查询）、`pin/mod.rs`（剪贴板图片/色卡/文本卡片转贴图、生命周期管理、恢复栈）与 `pin/window.rs`（共享 D3D/D2D/DComp 悬浮贴图窗、缩放、透明、鼠标穿透 `F3`、双击缩略折叠、原地二次标注、右键完整菜单、后台离线预 OCR + `I-Beam` 划词复制）。
- [ ] **Step 3:** 运行 `cargo test` 验证 GREEN，提交 M3 贴图与本地 OCR 模块。

---

### Task 5 (M4): 原位覆盖翻译、双引擎（免费合批 + OpenAI 兼容）、预留视觉 OCR 与二维码解码

**Files:**
- Create: `src/ocr/custom_vision.rs`, `src/ocr/qrcode.rs`, `src/translate/mod.rs`, `src/translate/http.rs`, `src/translate/free_multi.rs`, `src/translate/openai_compat.rs`, `src/translate/overlay_layout.rs`
- Modify: `src/win/overlay.rs`, `src/pin/window.rs`

**Interfaces:**
- Consumes: `ocr::{OcrDocument, OcrBlock, OcrBackend}`, `config::*`, `win::clipboard::BgraImage`
- Produces:
  - `ocr::custom_vision::{CustomVisionOcrBackend, parse_vision_ocr_json, parse_custom_http_ocr_json}`
  - `ocr::qrcode::{QrDetection, detect_qr_codes}`
  - `translate::{LangCode, TranslateBackend, TranslateRequest, TranslateResult, TranslationOverlay, TranslateDispatcher}`
  - `translate::http::{HttpTransport, WinHttpTransport}`
  - `translate::free_multi::FreeMultiTranslateBackend`
  - `translate::openai_compat::OpenAiCompatTranslateBackend`
  - `translate::overlay_layout::{OverlayBlockLayout, BackgroundStyle, layout_translation_overlay, sample_block_background, contrast_text_color}`

- [ ] **Step 1:** 编写单元测试：段落聚类不误合左右分栏、边缘背景主色/方差采样与纯色 vs 复杂底块判定、WCAG 对比度文字选色、自适应字号防重叠扩框、免费合批分隔符完整解析与分隔符遭破坏时自动逐块降级、OpenAI JSON 批量解析与失败回退免费源、单调 `request_id` 乱序丢弃、自定义 Vision / 轻量 JSON OCR 契约解析、以及合成二维码真实解码测试，验证 RED。
- [ ] **Step 2:** 实现上述全部模块，并在 `win/overlay.rs` 与 `pin/window.rs` 中打通截屏取字浮层、二维码定位框与动作条、原位翻译双层渲染（`Tab` 对比原图/译图、源/目标语种下拉切换重译、单块/全文复制、译图直接保存/复制/无损双层贴图）。
- [ ] **Step 3:** 运行 `cargo test` 验证 GREEN，提交 M4 原位翻译与双引擎模块。

---

### Task 6 (M5): 滚动长截图引擎、原生设置中心与主程序全链路闭环

**Files:**
- Create: `src/capture/scroll.rs`, `src/win/settings_dialog.rs`, `src/main.rs`
- Modify: `src/win/overlay.rs`, `src/pin/mod.rs`

**Interfaces:**
- Consumes: 全部已构建模块
- Produces:
  - `capture::scroll::{ScrollStitchConfig, ScrollStitcher, StitchFrameOutcome, split_long_image_chunks, merge_chunked_ocr_text}`
  - `win::settings_dialog::{SettingsDialogResult, show_settings_dialog}`
  - `main.rs`：单实例互斥锁、主消息窗、全局热键分发、托盘菜单调度、截屏/贴图/长截图/设置完整闭环与内存修剪。

- [ ] **Step 1:** 编写滚动长截图核心单测：标准位移拼接精度（误差 0px）、固定顶栏与底部栏防重复拼接、无变化触底判定、滚动过快无重叠告警且不污染画布、30,000 px 高度封顶保护、以及超长图重叠分块 OCR 去重合并测试，验证 RED。
- [ ] **Step 2:** 实现 `capture/scroll.rs`（固定头尾差分掩码 + 梯度特征行 SAD/NCC 拼接 + 自动滚轮与手动滚动双模控制条）、`win/settings_dialog.rs`（按需创建/销毁原生 4 页设置中心，含热键编辑、API Key/Endpoint 配置与连通测试按钮）与 `src/main.rs` 完整消息驱动闭环。
- [ ] **Step 3:** 运行 `cargo test` 与 `cargo build --release`，验证零警告、所有单测通过、Release 单文件体积极致达标，提交 M5。

---

### Task 7: 独立全仓库代码审查、问题修复、文档同步与最终验收

**Files:**
- Create: `README.md`
- Modify: 审查发现的任何 Critical/Important 修复点

- [ ] **Step 1:** 派发独立 Fresh Subagent 对整个 `d:\Project\lumipin` 代码库与 Review Focus 执行全面代码审查。
- [ ] **Step 2:** 对审查发现的所有 Critical / Important 问题按 TDD（先补复现单测 RED → 修复 → GREEN）一次性修复。
- [ ] **Step 3:** 补全 `README.md`（功能一览、PixPin 对齐快捷键表、安装与便携模式、实测体积与测试命令），运行完整 `cargo test` + `cargo build --release` + `lumipin.exe` 体积/启动核验并完成最终提交。
