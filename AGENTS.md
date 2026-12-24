# LumiPin 项目开发与性能轻量化约束（AGENTS.md）

LumiPin 是纯 **Rust + Windows 11 原生底层 API**（Win32 / D3D11 / DirectComposition / Direct2D / DirectWrite / DWM Acrylic / WinRT OCR / WinHTTP / WIC / DPAPI）构建的单进程极致轻量截图、贴图与原位翻译工具。**本仓库后续所有新功能、重构与优化，必须无条件遵守以下性能与轻量化硬约束。**

## 1. 性能与轻量化铁律

1. **直接调用底层原生 API，严禁引入重型栈**
   - 抓屏、多屏渲染、贴图窗口、中文输入法（IMM32）、图片编解码（WIC）、离线 OCR（WinRT `Windows.Media.Ocr`）、网络请求（WinHTTP）、密钥保护（DPAPI）、UI 吸附（DWM / UIA）一律直接调用 Windows 原生底层 API。
   - `Cargo.toml` 中 `windows` crate 仅按需精确开启最小 `features`；**禁止**引入 Electron、WebView2/Chromium、Qt、OpenCV、Tokio、Reqwest、OpenSSL 或第三方重型 GUI 引擎。
   - 本地高精度离线 OCR 允许通过 `ort`（`load-dynamic` 模式）按需动态加载外置 `ocr_runtime/onnxruntime.dll` 与 PP-OCRv5 模型；冷启动零加载、空闲 60 秒自动卸载并回收工作集，未安装模型时无缝回退 `Windows.Media.Ocr`。
2. **禁止用子进程/脚本胶水实现内置能力**
   - 禁止拉起 `powershell.exe`、`cmd.exe`、`python` 等子进程实现截屏、OCR、翻译或长图拼接。
3. **共享图形上下文与主动内存回收**
   - 全局共享一套 `D3D11 + Direct2D + DirectWrite + DirectComposition` 设备，冷启动懒初始化，保障冷启动静默后台专用工作集 **~6–12 MB**。
   - 退出截屏或关闭贴图后立即销毁全屏快照、SwapChain 与大图纹理，并调用 `IDXGIDevice3::Trim()` + `K32EmptyWorkingSet`，温态工作集回落至 **~10–25 MB**，零句柄/显存泄漏。
   - 贴图后台自动预 OCR **强制限定仅使用本地离线引擎**（`RapidOcrBackend` 就绪时优先，否则回退 `WinRtOcrBackend`），绝不静默上传付费云端 API。
4. **单进程、极速响应与体积红线**
   - 严格 **单进程（1 个）**、单文件零外部运行时依赖。
   - Release 保持 `opt-level = "z"`, `lto = true`, `codegen-units = 1`, `strip = true`, `panic = "abort"`，单可执行文件严格控制在 **~1.5–2.5 MB** 级。
   - 热呼出 `Ctrl + 1`（SDR 桌面、GPU 设备已就绪）冻结响应 **<20 ms**。
5. **默认免管理员权限**
   - 全部核心功能与开机自启（`HKCU\...\Run`）均在普通用户权限下完成。

## 2. 工程与验证约定

- **构建与测试环境**：在 Windows PowerShell 中运行 Cargo 前前置 `$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"`。
- **质量门禁**：每次迭代必须附带可重复单元测试，`cargo test` 全绿且 `cargo build --release` 零警告；涉及公网或实机桌面的冒烟测试标 `#[ignore]`。
- **语言与文档同步**：代码注释、文档字符串与提交信息（`<type>(<scope>): <中文说明>`）默认使用简体中文；功能变更后同步更新 `README.md` 与 `docs/`。

## 3. 本机版本更新约定

- 每次为用户更新本机 LumiPin 时，已获授权停止本项目的旧实例、覆盖程序并启动新版，无需逐次确认。先完成测试和 Release 构建，文件被占用时可用独立构建目录。
- 核对进程路径后优先正常退出旧实例，保留上一版备份，将验证过的新程序替换到仓库的 `target\release\lumipin.exe`。保留用户配置和数据，替换失败时恢复旧版。
- 核对开始菜单快捷方式和已启用的当前用户开机自启项均指向上述固定路径。通过快捷方式启动，核验文件哈希、运行路径和单实例状态。不要让快捷方式或自启项指向临时构建目录。
