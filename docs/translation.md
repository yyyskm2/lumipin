# 原位翻译与导出

## 使用方法

1. 按 `Ctrl + Alt + D` 后拖动框选，松开鼠标即开始识别和翻译。也可点击自动吸附的窗口来翻译该区域。快捷键被占用时，在设置的「框选翻译热键」中修改。
2. 通过语言菜单调整源语言和目标语言。按 `Tab` 对照原图，按 `Esc` 返回普通截图。框选翻译使用当前配置，默认由本机 OCR 识别，再向在线翻译服务发送文本。选择自定义视觉 OCR 时会向配置的服务发送选区图像。敏感页面请用普通截图先遮盖再翻译。
3. 译图上点「复制译图」或按 `Enter`，然后在聊天窗口粘贴。点「保存译图」或按 `Ctrl + S` 可另存为 PNG。导出的是当前显示的图层，包含已提交的标注，不带工具条、选框或划词高亮。切回原图后快捷键导出原图。划选文字时 `Ctrl + C` 优先复制文字。
4. 若只想复制译文，请点击「复制译文」。识别失败时可重新框选，或明确指定已安装的 OCR 语言。中文识别包可能漏掉英文单词或误读技术名词。

## 模型配置与恢复

在设置中选择 OpenAI 兼容翻译，填写服务的基础地址、模型名和密钥。基础地址可以是本机回环地址的 `/v1` 路径，程序自动追加 `/chat/completions`。本机回环请求直连，非本机服务必须使用 HTTPS。在标准模式下，LumiPin 使用当前 Windows 账户的 DPAPI 加密保存密钥。

开启自动回退后，模型连接失败、超时、返回错误状态或译文格式无效时，LumiPin 立即将待译文字发送给默认免费多源翻译。免费源不会收到模型密钥。处理敏感文本时请关闭回退，并确认本机反代的实际上游。

- 截图和贴图在同一次运行中共享连续失败次数。模型翻译成功会清零，取消任务不计入。没有待译文字时也不计数。
- 连续 3 次模型失败后，LumiPin 跳过模型，在返回主窗口消息循环后通过托盘提示并将免费多源保存为默认选项。即使免费源也不可用，仍会记录本次模型失败。
- 恢复服务后，在设置中选回 OpenAI 兼容翻译，点「测试翻译 API 连通性」，确认示例译文正确后保存。原有地址、模型和密钥均会保留。关闭自动回退时，仅请求指定模型。

## 本地高精度 RapidOCR（PP-OCRv5）

在全新 Lumina 暗色设置中心的「OCR 文字识别」页可将主动引擎切换为 **RapidOCR (PP-OCRv5)**：

- **单模型中英混排高精度**：原生支持中英混排、简繁体、代码符号与深色界面，准确率远超系统默认 `Windows.Media.Ocr`，同时输出精确的逐词像素坐标以支撑贴图自由划词与原位覆盖翻译。
- **一键下载与平滑降级**：支持在设置中心一键流式下载 ONNX Runtime (DirectML) 与 PP-OCRv5 模型（`Mobile` 约 21 MB 极速推荐 / `Server` 约 173 MB 极限精度），统一存放在 `<data_dir>/ocr_runtime/`。未下载模型或运行时异常时自动回退至 `Windows.Media.Ocr`。
- **硬件加速与内存控制**：默认优先尝试 Windows 原生 DirectML GPU 加速，不可用时自动降级 CPU 多线程；冷启动零加载，空闲 60 秒后自动释放 ONNX Session 并回收工作集。贴图后台自动预识别在模型就绪时同样优先使用 RapidOCR（纯本地离线，不上传云端）。

## Windows 中英文自动识别

使用本机 Windows OCR 并把源语言设为「自动」。系统默认语言是中文或英文且装有简体中文和英语 OCR 包时，LumiPin 先用中文包定位文字。发现英文候选行或首轮没有识别到文字时，复用原位图运行英语识别。英文页在文字覆盖充分时采用英语结果。混排页只替换位置匹配的独立英文行，同一行中的中英文仍保留中文引擎的结果。第二次识别会增加耗时。

手动指定源语言时仅使用对应的已安装语言包。自动模式缺少英语包或英语复核失败时保留首轮结果。该策略适用于截图、贴图及滚动截图的本机 OCR，不会改变目标语言，也不会切换到云端 OCR。贴图后台预识别始终在本机执行。

- Windows 语言组件依赖可参考 [Microsoft 的语言按需功能说明](https://learn.microsoft.com/windows-hardware/manufacture/desktop/features-on-demand-language-fod?view=windows-11)。英语 OCR 与英语基础组件可独立于系统显示语言安装。
- 使用 [Windows.Media.Ocr.OcrEngine](https://learn.microsoft.com/uwp/api/windows.media.ocr.ocrengine) 查询已安装识别器。运行 `cargo test --lib enumerate_decode_then_repeat_local_ocr -- --ignored` 复测本机语言枚举、PNG 解码与连续识别。

## 排版与测试

- 按原文字形高度与行数估计字号，单行短标题只向右侧同色留白延伸。译文换行后若放不下，先检查下方留白和下一段边界，再缩小字号。极端狭窄的框在最小字号下仍可能裁切。
- 后台使用 DirectWrite 的 [SetLineSpacing](https://learn.microsoft.com/windows/win32/api/dwrite/nf-dwrite-idwritetextformat-setlinespacing) 和 [GetMetrics](https://learn.microsoft.com/windows/win32/api/dwrite/nf-dwrite-idwritetextlayout-getmetrics) 测量实际布局。预览、划词和导出采用同一字号与行距。
- 依据 OCR 词框间距尝试修复拉丁单词断裂。针对含命令选项的独立行和紧邻的参数片段，保留原图像素。该规则不能识别所有代码。
- `cargo test` 覆盖标题与正文层级、段落换行、命令行、单词间距及热键冲突回滚。Windows 上可额外运行 `cargo test --lib native_overlay_grip -- --ignored`，使用隐藏窗口与合成图验证框选、译图按钮、原图切换和 PNG 像素往返，不调用在线翻译。
