# LumiPin 48 项审查修复与体验优化清单

本清单记录针对基线提交 `421e7c1` 的全部 **44 项审查问题（4×P0、18×P1、20×P2、2×P3）** 以及 **4 项交互体验新增优化（第 45–48 项）** 的修复实现、源码定位、回归验证方式与实测性能对比。全过程保持零新增第三方依赖、零外部子进程、纯 Rust + Windows 11 原生 API 与单进程轻量化红线。

## 一、质量门禁与性能对比汇总

| 验证项目 | 修复前基线 (`421e7c1`) | 修复后实测 | 结论 |
| :--- | :--- | :--- | :--- |
| `cargo fmt --all -- --check` | 29 文件存在差异 | 0 差异 | 通过 |
| `cargo clippy --all-targets -- -D warnings` | 39 处提示 | 0 警告 | 通过 |
| 单元测试 + 集成回归测试（Debug & Release） | 59 passed（10 项外部复现均失败） | **90 passed / 0 failed**（79 单元 + 11 集成回归全绿） | 通过 |
| 原生隐藏窗口 & D2D 离屏专项测试 | 未覆盖 | Debug & Release 全通过；20 轮含二屏失败压测 USER/GDI `(6,7) → (6,7)` 零泄漏 | 通过 |
| Release 单文件体积 (`target\release\lumipin.exe`) | 831.0 KiB | **892.0 KiB（913,408 字节）**（远低于 1.5–2.5 MB 红线） | 达标 |
| 800×450 纯色笔刷 · 2 点 (Release 中位数) | 4.66–7.28 ms | 1.89–2.43 ms | 提速 ~2–3x |
| 800×450 纯色笔刷 · 32 点 (Release 中位数) | 52.26–83.64 ms | 2.17–2.71 ms | 提速 ~20–30x |
| 800×450 纯色笔刷 · 128 点 (Release 中位数) | 206.35–327.86 ms | 3.14–3.80 ms | 提速 ~55–85x |
| 4K 空标注离屏合成 (Release 中位数) | 26.12–37.15 ms | 17.07–23.62 ms（业务导出层无附加层/纯打码直接跳过 GPU） | 显著优化 |

> 注：局部函数基准与合成快照隐藏窗口测试（Release 提交 P50 9.21 ms / P95 12.69 ms）不能直接替代真实桌面按下 `Ctrl+1` 到首帧冻结的端到端耗时；真实桌面首帧与长期多屏驻留占用建议在目标硬件上实机抽测。

## 二、P0 隐私、安全与内存越界修复（01–04）

| 编号 | 问题 | 修复说明 | 主要源码 | 验证用例 |
| :--- | :--- | :--- | :--- | :--- |
| 01 | 关闭免费翻译回退时，空密钥仍回退免费源 | 先按 `TranslateEngineKind` 分支校验密钥；关闭回退时直接报错不触碰免费源 | `src/translate/mod.rs` | `tests/regressions.rs::no_fallback`、`translate::tests::disabled_fallback_never_sends_missing_key_to_free_provider` |
| 02 | 译文层覆盖安全打码（且需保证打码上方矢量标注不丢失） | 导出管线改为“底图+译文 → 基于纯底图的安全打码掩码覆写 → 顶层矢量标注”；译文块加载与贴图前通过 `overlaps_mask` 过滤重叠块，保证预览与导出一致 | `src/annotate/mod.rs`、`src/annotate/render.rs`、`src/win/overlay.rs`、`src/pin/window.rs` | `tests/regressions.rs::mask_over_translation`、`vector_annotation_survives_over_mask_and_translation` |
| 03 | 主动 OCR / 翻译读取打码前原图 | 截屏 OCR/翻译、贴图主动取字/翻译与本地预 OCR 统一先应用打码快照；贴图后台自动预 OCR 仍强制仅使用本地离线 `WinRtOcrBackend` | `src/win/overlay.rs`、`src/pin/window.rs`、`src/pin/mod.rs` | `pin::window::tests::native_pin_archive_edit_close_restore`、`pin::tests::test_background_pre_ocr_privacy_guard_rejects_cloud` |
| 04 | 剪贴板 UTF-16 文本读取缺长度边界 | 先以 `GlobalSize` 限定拷贝字节数与 256 KiB 上限，在有界偶数切片内按最多 65536 字符查找 NUL 终止符 | `src/win/clipboard.rs` | `win::clipboard::bounded_clipboard_inputs` |

## 三、P1 稳定性、防丢失与核心性能修复（05–22）

| 编号 | 问题 | 修复说明 | 主要源码 | 验证用例 |
| :--- | :--- | :--- | :--- | :--- |
| 05 | 折叠/恢复贴图露出未打码原图 | 折叠态复用打码纹理渲染管线；关闭时导出最终可见合成图入历史；恢复失败时回滚历史项不丢失 | `src/pin/window.rs` | `native_pin_archive_edit_close_restore` |
| 06 | 旋转/翻转后重新翻译破坏标注坐标 | 不再改写底图；仅旋转识别快照，将 OCR/译文坐标通过 `inverse_rect` 映回文档坐标系，渲染时逆矩阵对齐 | `src/pin/window.rs` | `pin::window::tests::inverse_orientation_maps_back` |
| 07 | 换显示器后微调历史选区 panic | 历史选区裁剪后拒绝小于 `2×2` 的矩形，`nudge_selection` 入口前置边界校验 | `src/capture/session.rs` | `tests/regressions.rs::restore_history_after_monitor_change` |
| 08 | 30000px 长图贴图窗口尺寸超限 | `PinDocument::scale_limit` 约束交换链 ≤8192px 且总像素 ≤16M，并按工作区自适应；长图转贴图若异常失败自动兜底保存 PNG 到默认目录防丢失 | `src/pin/mod.rs`、`src/pin/window.rs`、`src/main.rs` | `tests/regressions.rs::long_pin_size` |
| 09 | 超长贴图离屏导出返回 `0x80070057` | `render_tiled_pass` 按 4096px 分带合成并回拼完整原分辨率，无附加层直接跳过 GPU | `src/annotate/render.rs` | `tests/regressions.rs::long_export` |
| 10 | 剪贴板复制失败仍提示成功并退出 | 拒绝空 HWND，锁前完成 PNG/DIB 内存构造并由 `OwnedGlobal` 托管释放，校验 `SetClipboardData` 至少成功一种格式，失败不退出且保留编辑态 | `src/win/clipboard.rs`、`src/win/overlay.rs`、`src/pin/window.rs`、`src/win/scroll_ui.rs` | `win::clipboard::bounded_clipboard_inputs` |
| 11 | 退出翻译或改选区后旧结果污染新导出 | 引入 `Generation`/`Ticket` 取消机制，选区变化或退出翻译立即递增版本并清空状态，预览与导出共用同一可见条件 | `src/win/overlay.rs`、`src/win/jobs.rs` | `win::overlay::native_overlay_grip_and_cancellation` |
| 12 | 模态菜单期间可能丢掉唯一完成通知 | 模态保存/菜单退出后主动排空 `uia_worker` 与 `async_rx` 待处理结果并重绘 | `src/win/overlay.rs` | 代码核查 + 模态路径验证 |
| 13 | 系统 `WM_CLOSE` / `WM_DESTROY` 绕过清理 | 截屏遮罩、贴图窗与长图窗统一收口系统关闭、Esc 与销毁清理，含模态期延迟关闭队列 | `src/win/overlay.rs`、`src/pin/window.rs`、`src/win/scroll_ui.rs` | `native_overlay_grip_and_cancellation`、`native_pin_archive_edit_close_restore` |
| 14 | 遮罩创建半途失败泄漏 HWND | 为每屏窗口建立 `WindowGuard` RAII 守卫，任意步骤失败自动 `DestroyWindow` | `src/win/overlay.rs` | `win::overlay::native_window_resources`（20 次二屏失败压测 USER/GDI 零增长） |
| 15 | DPAPI 密钥解密失败后保存无关配置丢失原密文 | `encode_api_secret` 在密钥不可解码且未重新输入时保留原 `dpapi:` 密文，启动时托盘气泡提醒 | `src/config.rs`、`src/main.rs` | `tests/regressions.rs::keep_undecodable_key` |
| 16 | 长图分块 OCR 部分/全部失败仍报成功并清空剪贴板 | 逐块记录成败，失败保留原剪贴板并支持“重试失败分块”，关闭窗口自动取消剩余块，按钮标明引擎类型 | `src/win/scroll_ui.rs` | `win::scroll_ui::incomplete_ocr_never_reports_success` |
| 17 | 大文件/图像解码长期占用剪贴板 | 剪贴板锁内仅提取原始字节或单文件路径即刻释放，锁外在 `IO` 后台队列按 128 MiB 文件/512 MiB 像素预算与可失败分配解码 | `src/win/clipboard.rs`、`src/main.rs` | `win::clipboard::bounded_clipboard_inputs` |
| 18 | 缩放失败后渲染目标为空或设备丢失无法恢复 | `resize` 失败重绑旧表面并向上返回错误；贴图缩放失败回滚变换；`EndDraw`/`Present` 失败触发共享设备与所有贴图表面统一重建 | `src/win/gpu.rs`、`src/pin/window.rs`、`src/main.rs` | `native_pin_archive_edit_close_restore`（含 `rebind_surfaces`） |
| 19 | 打码笔刷随采样点急剧变慢 | `visit_stroke` 与 `visit_mosaic_stroke_blocks` 改用分段局部包围框扫描；纯色笔刷拖动时增量更新并用 `CopyFromMemory` 仅刷新脏矩形纹理 | `src/annotate/mosaic.rs`、`src/win/overlay.rs` | `segment_mask_matches_reference`、`mosaic_stroke_matches_reference`、`measure` 基准 |
| 20 | 关闭贴图在 UI 线程同步编码 PNG 卡顿 | 关闭时立即销毁窗口，可见图交由有界 `IO` 队列异步 PNG 压缩，立即恢复直接复用内存待压缩图 | `src/pin/window.rs`、`src/pin/mod.rs` | `native_pin_archive_edit_close_restore` |
| 21 | 长图 OCR 峰值像素拷贝过多 | `take_final()` 移交 `body_pixels` 所有权，长图用 `Arc<BgraImage>` 共享，`long_image_chunks` 惰性逐块裁剪释放，512 MiB 预算 + `try_reserve_exact` | `src/capture/scroll.rs`、`src/win/scroll_ui.rs` | `test_chunked_long_image_split_and_ocr_dedup_merge` |
| 22 | 普通贴图重复深拷贝整图像素 | `PinDocument` 以 `Arc<BgraImage>` 共享 `base_image`/`display_image`（仅超限降采样时分配），`WinRtOcrBackend` 未缩放时 `Cow::Borrowed` | `src/pin/mod.rs`、`src/ocr/winrt_ocr.rs` | 单元测试 + 架构核查 |

## 四、P2 性能、交互、设备与安全增强（23–42）

| 编号 | 问题 | 修复说明 | 主要源码 | 验证用例 |
| :--- | :--- | :--- | :--- | :--- |
| 23 | `Ctrl+1` 首帧前同步工作过多 | 先抓屏冻结再枚举顶层窗口，移除未消费标题读取与同步 `EnumChildWindows` 移至后台首帧；单遍 `u32` 复制+置 Alpha；`upload_rows` 按行距直传 GPU | `src/main.rs`、`src/capture/mod.rs`、`src/capture/detect.rs`、`src/win/gpu.rs` | `native_window_resources` |
| 24 | 悬停重绘多屏与重复上传打码纹理 | `Selected` 普通移动返 `None`；缓存每屏 `mask_texture`；移除重复 `DComp::Commit`；以 `mask_signature()` 隔离普通矢量编辑，避免误清译文与击穿纹理缓存 | `src/capture/session.rs`、`src/annotate/mod.rs`、`src/win/overlay.rs`、`src/pin/window.rs`、`src/win/gpu.rs` | `mask_signature_ignores_vector_edits_but_tracks_masks_and_undo` |
| 25 | 无标注/纯打码导出仍经 GPU 往返 | 无译文且无标注直接复用原图；仅有打码无矢量标注走 `bake_annotations_only` 纯 CPU 零 GPU 往返；无旋转翻转 `orient` 零拷贝 | `src/annotate/render.rs`、`src/win/overlay.rs`、`src/pin/window.rs` | `vector_annotation_survives_over_mask_and_translation` |
| 26 | 关闭历史 10 分钟清理依赖下次操作 | 通过 `HISTORY_TIMER` 按最早过期项设定一次性定时器、增加 96 MiB 总字节预算，弹托盘菜单前主动清理确保计数准确 | `src/pin/mod.rs`、`src/pin/window.rs`、`src/main.rs` | `native_pin_archive_edit_close_restore` |
| 27 | 宽度 >8192 时矢量橡皮擦失效 | 按设备最大位图上限分块构建透明橡皮擦图层，消除 8192 硬上限且绝不静默回退忽略橡皮擦 | `src/annotate/render.rs` | `tests/regressions.rs::eraser_on_wide_image` |
| 28 | 取消中文输入法组词删除原选中文字 | `start_ime` 不再提前删选区，仅在确认提交时替换，取消组合完整保留原文 | `src/win/text_input.rs` | `tests/regressions.rs::ime_cancel_keeps_selection_text` |
| 29 | UIA 异步返回重置 `Tab` 选定层级 | 区分异步结果刷新与光标移到新控件，保留当前 `Tab`/滚轮已选父层 | `src/capture/session.rs` | `tests/regressions.rs::hover_refresh_keeps_tab_choice` |
| 30 | OpenAI 兼容翻译漏掉 `text` 仍判成功 | 严格校验数量、id 范围/唯一性与非空译文，异常返回明确错误 | `src/translate/openai_compat.rs` | `tests/regressions.rs::reject_no_text`、`reject_missing_or_duplicate_translation` |
| 31 | 译文划选与绘制使用两套字号/换行 | 抽取 `fitted_layout` 供渲染与 `build_translation_selectable_glyphs` 共享，基于 `HitTestTextPosition` 精准定位字形 | `src/translate/overlay_layout.rs` | `test_translation_glyph_drag_selection_partial_and_cross_block` |
| 32 | COM 初始化缺少对称释放 | 引入 RAII `ComGuard` 统一覆盖 WIC / WinRT / 文件保存框 / UIA，并对 `RPC_E_CHANGED_MODE` 做跨套间安全复用容错 | `src/win/mod.rs`、`src/win/clipboard.rs`、`src/ocr/winrt_ocr.rs`、`src/capture/detect.rs` | `win::tests::com_guard_handles_reentry_and_changed_mode` |
| 33 | 读取 DIB 像素前缺少显式 GDI 同步 | 校验 `SelectObject` 句柄有效并在 `BitBlt` 后执行 `GdiFlush` 再读取 DIB 内存 | `src/capture/mod.rs` | 代码核查 + 快照测试 |
| 34 | 快速切换语言或连续贴图无界创建线程 | 纯标准库实现 `OCR`/`TRANSLATE`/`IO` 有界队列（空闲 15s 自动退出）、只保留最新任务、`CurrentTransport` 联网前取消检查 | `src/win/jobs.rs`、`src/translate/http.rs` | `win::jobs::busy_queue_keeps_last_language`、`superseded_jobs_are_cancelled` |
| 35 | 贴图按 `7` 选文字工具拖动实际画箭头 | 穷尽匹配工具映射，接入 `MultilineTextInput` 与 `WM_IME_COMPOSITION` 实时中文输入预览 | `src/pin/window.rs` | `native_pin_archive_edit_close_restore` |
| 36 | 关闭自动预识别后贴图无法主动取字 | 右键菜单按当前状态显示“复制全部译文 / 复制全部原文 / 本机或自定义 OCR 取字”，无缓存时按需异步识别并复制 | `src/pin/window.rs` | 代码核查 + 贴图交互路径 |
| 37 | 嵌套消息循环积压全局热键 | `HOST_BUSY` 在截屏/设置/菜单期间拦截重入热键与菜单，保留并去重非重入异步事件 | `src/main.rs` | 代码核查 |
| 38 | 跨屏拖动贴图 DPI 滞后与小屏设置窗越界 | 贴图响应 `WM_DPICHANGED` 与拖动切屏重设 DPI；设置窗按工作区自动压缩缩放确保按钮永远可达 | `src/pin/window.rs`、`src/win/settings_dialog.rs` | `native_pin_archive_edit_close_restore`（含 `WM_DPICHANGED`） |
| 39 | 遮罩回调可变引用重入风险 | 模态弹窗外置至消息循环，仅在派发期借出指针并用 `OVERLAY_PTR.replace(null)` + `RestorePtr` 保证互斥 | `src/win/overlay.rs` | `native_overlay_grip_and_cancellation` |
| 40 | 全局热键互换误判冲突与回滚忽略错误 | `apply_hotkeys` 整组校验重复、先注销变更项再注册，失败整组回滚并汇总恢复错误 | `src/win/hotkey.rs`、`src/main.rs` | `win::hotkey::swap_hotkeys_and_rollback` |
| 41 | 自定义接口可通过明文 HTTP 传密钥/图片 | 仅允许回环地址（`localhost` / `127.0.0.1` / `[::1]`）走 HTTP，远端强制 HTTPS；含凭据或请求体禁用自动重定向 | `src/translate/http.rs` | `translate::http::local_http_only` |
| 42 | 切回原图后“复制译文”实为复制原文 | 翻译控制条按 `show_translated` 动态切换按钮文案为“复制译文” / “复制原文” | `src/win/overlay.rs` | 代码核查 |

## 五、P3 工程文档整理与 4 项新增体验优化（43–48）

| 编号 | 事项 | 修复 / 实现说明 | 主要源码 | 验证用例 |
| :--- | :--- | :--- | :--- | :--- |
| 43 | 文档与实际行为同步 | 更新 `README.md` 明确长图 `Space` 停止、便携模式明文风险、贴图自动保存与隐私边界，并补齐本清单消除死链 | `README.md`、`docs/repair-checklist.md` | 文档核查 |
| 44 | 代码格式化与 Clippy 清理 | 全仓库通过 `cargo fmt --all -- --check` 与 `cargo clippy --all-targets -- -D warnings`，补齐 `unsafe` 安全文档与指针写法 | 全仓库 | `cargo fmt` / `cargo clippy` |
| 45 | 序号/箭头等标注意图滚轮调节大小 | `AnnotationDoc::wheel_size` 统一支持序号半径、箭头/线条粗细、字号、打码粒度与橡皮擦尺寸，选中优先改对象并可撤销，附尺寸轻提示 | `src/annotate/mod.rs`、`src/win/overlay.rs`、`src/pin/window.rs` | `annotate::tests::wheel_size_undo_and_limits`、`native_pin_archive_edit_close_restore` |
| 46 | 钉图点击激活后边框渐变区分 | 贴图聚焦态使用 Direct2D 原生线性渐变边框（青蓝 `#38BDF8` → 强调蓝 `#2563EB` → 淡靛紫 `#818CF8` + 内侧柔白高光），失焦恢复低调细框 | `src/pin/window.rs` | `native_pin_archive_edit_close_restore`（`WM_ACTIVATE` 聚焦切换渲染） |
| 47 | 每次新建贴图自动另存 PNG | 新建贴图在后台 `IO` 队列使用 `save_new_png` 独占创建保存可见合成 PNG（含打码/标注/可见译文），恢复关闭历史不重复落盘 | `src/pin/window.rs`、`src/config.rs` | `simultaneous_saves_are_exclusive`、`native_pin_archive_edit_close_restore` |
| 48 | `Ctrl+1` 截图工具条点阵手柄可拖动 | 为左侧 2×3 抓握点注册 `ToolbarBtn::Grip` 命中区与 `IDC_SIZEALL` 光标，支持跨多屏（含负坐标副屏）自由拖动工具条及属性栏，选区保持原位 | `src/win/overlay.rs` | `win::overlay::native_overlay_grip_and_cancellation` |
