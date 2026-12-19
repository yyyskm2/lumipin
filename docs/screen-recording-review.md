# LumiPin 录屏技术评审与本机验证

本文记录开发前的基线实验和方案选择。当前实现和验证范围见[录屏使用指南](screen-recording.md)。

**决策建议**　可以立项。优先跑通真实桌面从框选、音画采集到可缩放预览和文件复制的全过程。暂不对外承诺任意设备 150 ms 起录、必定无黄框、零拷贝、120 fps 或崩溃后完整恢复。产品行为与验收用例见 [录屏 PRD v1.1](screen-recording-prd.md)。

## 1. 影响排期的结论

| 原稿假设 | 评估 | 修订 |
| --- | --- | --- |
| 在 M1 先做静音，再补声音 | 第一阶段就要决定零点、暂停、丢帧和封尾策略，后补音频可能改写整条时间线 | 技术验证先用合成 PCM，首个用户版同时交付系统音与有声回放 |
| Win11 设置一个属性就能隐藏黄框 | 官方路径要求包清单能力及用户同意。用户拒绝后 setter 仍可能成功 | 单文件版默认保留，允许时才提供选项，失败无损降级 |
| 全 GPU 零拷贝、高质量编码、2 秒 GOP 一定可用 | GPU 拷贝、颜色转换和编码器内部缓冲都可能存在。驱动接受的控制项不同 | 硬编主路径要求应用不逐帧读回 CPU，记录实际编码器和关键帧间隔 |
| 任意时刻可静默切软编 | 新编码器可能改变参数集、延迟和性能 | 开始前协商降级，录中故障优先封尾，不把两套编码器强接到同一轨 |
| 每 500 ms 补帧即可解决静止和同步 | 心跳只限制视频空档，不能处理设备时钟偏差、暂停队列和尾包 | 统一时间基准、分段裁切、补静音、校时、回读验证 |
| `IMFSourceReader` 同步读音视频并自行播放 | 还需实现音频时钟、解码调度、拖动冲刷、倍速和设备管理 | 首先验证 `IMFMediaEngine` 帧服务器模式，保留自管播放的回退设计 |
| 临时目录中的旧文件下次都删掉 | 可能删掉仅有的可用成片，复制后的路径也可能失效 | 明确文件归属，复制前持久化，崩溃后区分可恢复与未完成 |

## 2. 本机跑到了哪一步

基线为 `50d3445`、LumiPin v1.2.0，Windows 构建 26300，GTX 1660 Ti，驱动 32.0.16.2147，系统报告 1920 × 1080、144 Hz。原项目 `cargo test --locked --offline` 共 99 项通过、10 项忽略。独立目录 Release 构建无警告，产物 943,104 字节，约 0.90 MiB。项目固定路径的原 exe 未替换。此处的基线不包含录屏功能。

**实验方法**　另建 Rust + windows 0.58 小程序，使用带 BGRA 和 VIDEO_SUPPORT 的单个硬件 D3D11 设备。交替使用两张预制 NV12 亮度测试纹理，按样本时间戳快速提交，目标 H.264 High、12 Mbps，`IMFSinkWriter` 生成 MP4，关闭后用 `IMFSourceReader` 实际解码。声音测试用 48 kHz 双声道 i16 全零 PCM，每包 10 ms。没有读桌面、系统音或麦克风，也没有启动聊天软件。

| 检查 | 实际结果 | 能推出什么 |
| --- | --- | --- |
| 能力枚举 | `IsSupported() = true`，NV12 对应 NVIDIA H.264 和 HEVC 硬件 MFT 各一个 | WGC 接口报告可用。HEVC 只做枚举，未测写入或回放 |
| 1080p60，6 个连续独立文件 | 每个解码 60/60 帧，PTS 严格递增，视频尾约 1,000 ms，Profile 100，实际视频编码变换带硬件标识 | 此机的 NV12 → H.264 High → MP4 → 解码路径可行 |
| 2560 × 1440，60 fps 时间戳 | 解码 60/60，尾约 1,000 ms，封尾 237.86 ms | 支持该测试尺寸。没有测 1440p 桌面实时负载 |
| 1002 × 758，30 fps 时间戳 | 解码 30/30，回读尺寸相同 | 此机可接受一组偶数但非 16 倍数的尺寸 |
| 最长间隔 500 ms，6 个样本覆盖 2 秒 | 解码 6/6，尾约 2,000 ms | 本机解码能保留这组可变间隔。仍需第三方播放器与长片寻址验证 |
| 关闭硬件变换选项做对照 | 变换未见硬件标识，60/60 帧，首帧约 16.67 ms，尾约 1,016.67 ms，封尾 862.15 ms | 需要按路径分别检查起点和尾部，单凭帧数无法判断同步 |
| AAC 192、256 kbps 各一条 | 两条均回读相应标称码率、48 kHz 双声道，解码各 47 包，音频尾约 1,002.67 ms，视频尾约 1,000 ms | 此环境两档均可写。约 2.67 ms 的轨尾差不等同听感偏移，静音素材无法证明真实同步 |
| 仅写入 YUV 矩阵和标称范围属性 | 源读取器原生媒体类型中两项均没有返回值 | 需核查码流 VUI、容器色彩标记和解码像素，不能据此断言文件缺失标记或颜色正确 |

### 2.1 起录预算花在哪里

计时从创建写入属性前开始，设备、纹理和 MF 已就绪。`init` 截止 `BeginWriting` 返回，下一列截止首次 `WriteSample` 返回。封尾为最后一次提交完成后到同步 `Finalize` 返回。单位均为 ms。

| 1080p60 无声硬编 | 初始化 | 首次提交返回，含初始化 | 封尾 |
| --- | ---: | ---: | ---: |
| 当前进程第 1 次 | 352.67 | 352.78 | 150.71 |
| 第 2 次 | 162.05 | 162.09 | 143.99 |
| 第 3 次 | 175.05 | 175.10 | 147.05 |
| 第 4 次 | 222.86 | 222.90 | 159.05 |
| 第 5 次 | 244.82 | 244.88 | 165.28 |
| 第 6 次 | 187.28 | 187.32 | 150.94 |

后五次首次提交返回中位数 **187.32 ms**，六次均超过 150 ms。首个文件从初始化结束到首次提交返回只用了 0.11 ms。最值得验证的优化是将写入器准备提前到用户已经进入录屏、选框稳定之后。没有测实际确认到起录，也没有测真实墙钟节奏下的封尾。快速灌入可能增加积压，这些数值不宜用作正式 SLA。

**建议做 A/B 对照。** A 组确认后全部初始化。B 组选框稳定约 200 ms 后开启后台准备，同一时刻最多一个准备任务，按显示器、输出尺寸、格式、帧率和音轨配置匹配结果。只移动同屏选区且格式未变时复用写入器，改尺寸则使旧结果过期。确认前禁止启动 WGC 帧采集及音频客户端，禁止写入媒体样本。用户立即按下确认时接续正在进行的准备，不能为了报表排除这次慢启动。预备超时或取消时回收空文件和编码会话。

### 2.2 可复现的首帧失败

同一套纹理和编码器，`MFCreateDXGISurfaceBuffer` 返回的缓冲区 `GetCurrentLength()` 为 0。保持默认长度时第 0 帧 `WriteSample` 返回 `0x80070057`。设置有效长度后上述 12 组正向样本全部可回读。建议把这组正反例留作驱动回归试验。

~~~rust
// 只适用于本次已填充完整帧的 NV12 表面。先核实有效数据与容量。
let valid = buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?;
buffer.SetCurrentLength(valid)?;
~~~

参见 [DXGI 表面封装](https://learn.microsoft.com/en-us/windows/win32/api/mfapi/nf-mfapi-mfcreatedxgisurfacebuffer)、[连续图像长度](https://learn.microsoft.com/en-us/windows/win32/api/mfobjects/nf-mfobjects-imf2dbuffer-getcontiguouslength) 和 [有效字节数](https://learn.microsoft.com/en-us/windows/win32/api/mfobjects/nf-mfobjects-imfmediabuffer-setcurrentlength)。不能用缓冲容量替代实际写入长度。

## 3. 接入现有 Rust 工程

以下路径和行号对应基线，建议拆成可独立验证的变更。保留 `src/capture` 负责截图与选择，在 `src/record` 内隔离实时媒体代码。

| 位置 | 现状和建议 |
| --- | --- |
| `src/main.rs:53,99,271,367,723,851` | `AppHost` 有顶层命令队列、`HOST_BUSY` 与去重。框选可以沿用已有循环，录制和预览应为非模态窗口，返回外层消息循环。不要让一段几分钟的录制占住 `process_pending_commands`。停止命令单独保留，暂停/恢复传明确目标状态与序号，避免两次切换被合并 |
| `src/win/overlay.rs:84,459,547,1344,2418,4158` | 用 `OverlayMode::{Capture, QuickTranslate, Record}` 取代继续叠加布尔值。增加 `OverlayOutcome::StartRecording` 只交付几何和设置，沿用 `has_masks()` 防护。释放所有遮罩和快照后才启动采集。常规截图仍走 `src/capture/mod.rs` 的一次性 BitBlt |
| `src/win/mod.rs`、`src/coords.rs` | `MonitorInfo` 只有边界、工作区、DPI、主屏标记。录前重新解析当前 `HMONITOR` 与显示路径，固定本次拓扑版本。桌面坐标减目标屏左上得到纹理坐标。先用有符号数做边界校验，再转无符号 |
| `src/win/hotkey.rs`、`settings_dialog.rs`、`src/config.rs:68` | `apply_hotkeys` 写死四项。改成带 ID、启用条件的列表，区分常驻与会话级注册，校验所有候选键，修改失败回滚。旧配置经 `serde(default)` 补齐。托盘、设置、退出注销和测试同批改 |
| `src/win/scroll_ui.rs:159,395` | 可复用定位、外观、按钮度量。此处忽略排除 API 的返回值，并在内层消息循环处理按键。录屏要检查返回值，按焦点决定裸键，避免复制整段模态循环 |
| `src/win/gpu.rs:69,115,256`、`src/main.rs:148,260,505` | 现有设备只请求 BGRA，D2D 工厂单线程，失败可转 WARP。验证共享设备首选 BGRA 加 VIDEO_SUPPORT，失败保留现有截图创建路径。所有闲置、修剪、重建和退出分支都要检查媒体使用者 |
| `src/win/clipboard.rs:428,563,731`、`src/config.rs:188` | 有 HGLOBAL 管理、读取 `CF_HDROP`、图像保存框和目录解析。补充文件列表写入和 MP4 保存筛选，不能直接套用 PNG 写入。先准备路径及内存，成功打开剪贴板后再清空 |
| `src/pin/mod.rs:296–326`、`src/win/jobs.rs` | 提取工作区和缩放纯函数。避免构造图片贴图文档，以免触发 PNG 保存、OCR 和历史栈。现有普通任务队列上限 4，不向其中逐帧投递 |

原建议键 `Ctrl+Shift+R` 是 [Chrome 强制刷新](https://support.google.com/chrome/answer/157179?hl=en)，`Ctrl+Shift+P` 是 [VS Code 命令面板](https://code.visualstudio.com/docs/editing/getting-started/userinterface#_command-palette)。[RegisterHotKey](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-registerhotkey) 成功并不能排除抢走前台程序快捷键的情况。暂停键注册失败时明确保留控制条和托盘。

## 4. 采集、编码与线程边界

~~~text
UI 线程     AppHost / 框选 / 控制条 / D2D + DComp / 预览呈现
             │ 命令包含会话号、序号、命令发生时间
视频采集    WGC 帧到达 → 检查有效区 → GPU 裁剪、转色 → 有界 NV12 纹理队列
音频采集    WASAPI 包 → 端点时间和标记 → 有界 PCM 环形缓冲
             └─────────────┬────────────────────────┘
媒体线程                 时间线对齐 → 单个 Sink Writer → 封尾 → 关闭
UI 收到结果              静态占位 → 解码首帧 → 播放 / 保存 / 复制
~~~

### 4.1 WGC、控制窗和设备

- `wgc.rs` 用 [CreateForMonitor](https://learn.microsoft.com/en-us/windows/win32/api/windows.graphics.capture.interop/nf-windows-graphics-capture-interop-igraphicscaptureiteminterop-createformonitor) 创建本次显示器对象，使用 [CreateFreeThreaded](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.direct3d11captureframepool.createfreethreaded?view=winrt-26100) 和原生光标选项。两张帧池纹理起测。按每帧 `ContentSize` 检验完整选区，不能采到未定义边缘。及时归还帧，不跨编码等待持有 WGC 表面。参见 [WGC 帧生命周期与 HDR](https://learn.microsoft.com/en-us/windows/apps/develop/media-authoring-processing/screen-capture)。
- 现有 `assets/app.manifest` 是 Win32 清单。微软的[无边框授权说明](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.graphicscapturesession.isborderrequired?view=winrt-26100)要求 `graphicsCaptureWithoutBorder` 包能力与用户同意。当前单 exe 不依赖此能力。只有受支持且已同意的部署才尝试设置，不能仅凭返回成功宣布隐藏。控制条对本进程顶层窗口调用 [SetWindowDisplayAffinity](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowdisplayaffinity)，失败时移出或隐藏。以实际回读画面检查。
- `gpu.rs` 保持全局一套设备。[DXGI 管理器](https://learn.microsoft.com/en-us/windows/win32/api/mfobjects/nf-mfobjects-imfdxgidevicemanager-resetdevice)绑定同一 D3D11 设备。D2D、DComp 和 Present 留在 UI。跨线程只传允许共享的接口，不给整个 `SharedGpu` 添加 `unsafe impl Send/Sync`。对即时上下文启用并验证 [ID3D11Multithread](https://learn.microsoft.com/en-us/windows/win32/api/d3d11_4/nn-d3d11_4-id3d11multithread) 保护，应用提交和 DXGI 呈现遵循[线程约束](https://learn.microsoft.com/en-us/windows/win32/direct3d11/overviews-direct3d-11-render-multi-thread-intro)，优先由呈现线程串行提交短 GPU 命令。不能持图形锁等待写盘或回调。
- `session.rs` 跟踪准备、采集、封尾、预览和导出的设备引用及代次。退出顺序为截断输入、撤销订阅、等待在途回调、关闭帧池与音频、排空有效样本、封尾、释放编码资源。预览结束再释放播放链和窗口表面。最后一个使用者退出交回既有 Trim、工作集和 180 秒深度回收逻辑。设备丢失先通知会话停止，旧代回调不能写新资源。

### 4.2 画质与显存

优先测试 D3D11 Video Processor 直接以选区为源矩形输出 NV12，先查询[输入和输出格式支持](https://learn.microsoft.com/en-us/windows/win32/api/d3d11/nf-d3d11-id3d11videoprocessorenumerator-checkvideoprocessorformat)。帧池资源无法直接绑定时，在 GPU 上用 [CopySubresourceRegion](https://learn.microsoft.com/en-us/windows/win32/api/d3d11/nf-d3d11-id3d11devicecontext-copysubresourceregion) 复制选区到兼容中间纹理，再转 NV12。该复制不能承担 BGRA 到 NV12 的任意格式转换。验证奇数源坐标和驱动取整不会取到边界外像素，必要时先精确复制再转换。

SDR 明确输入 RGB 全范围，输出 BT.709、视频有限范围，转换阶段和[媒体类型色彩属性](https://learn.microsoft.com/en-us/windows/win32/medfound/extended-color-information)一致，防止二次压缩范围。回读黑、白、中灰、彩条和小字，取均匀色块中心而非边缘。建议以中性灰亮度误差 ≤4 个 8 位码值为初筛，保留人工对照。

HDR 识别要映射到实际目标输出。优先 FP16 scRGB 帧池，GPU 完成区域采样、参考白归一化、高光压缩、色域处理及 SDR 输出变换。系统[参考白](https://learn.microsoft.com/en-us/windows/win32/api/wingdi/ns-wingdi-displayconfig_sdr_white_level)换算为 `80 × SDRWhiteLevel / 1000` 尼特。对照不同白点和 HDR 高光，避免只做截断或重复应用传递函数。无可信映射时按 PRD 拦截。

**显存估算**　两张整屏 WGC 表面加三张选区 NV12 的示例下限为 `2 × 显示器像素数 × 输入字节数 + 3 × 选区像素数 × 1.5`。SDR 每像素 4 字节，FP16 为 8。全屏时如下，未计行对齐、中间纹理、驱动、编码器参考帧和预览。

| 全屏 | SDR | FP16 输入 |
| --- | ---: | ---: |
| 1920 × 1080 | 24.7 MiB | 40.5 MiB |
| 2560 × 1440 | 43.9 MiB | 72.1 MiB |
| 3840 × 2160 | 98.9 MiB | 162.2 MiB |

在 4K 屏录很小的区域，光两张整屏 SDR 表面仍约 63.3 MiB。三张 NV12 仅是算例，需按编码器持有量实测。设置单独的队列帧数和总字节上限，禁止用无界缓存吸收慢盘。

### 4.3 编码、背压与封尾

`encoder/mf_mp4.rs` 按需配对 [MFStartup](https://learn.microsoft.com/en-us/windows/win32/api/mfapi/nf-mfapi-mfstartup) 和 MFShutdown，调用线程正确初始化 COM/WinRT。给写入器设置 [MF_SINK_WRITER_D3D_MANAGER](https://learn.microsoft.com/en-us/windows/win32/medfound/mf-sink-writer-d3d-manager) 和[硬件变换开关](https://learn.microsoft.com/en-us/windows/win32/medfound/mf-readwrite-enable-hardware-transforms)。用 [GetTransformForStream](https://learn.microsoft.com/en-us/windows/win32/api/mfreadwrite/nf-mfreadwrite-imfsinkwriterex-gettransformforstream) 获取实际视频编码变换并检查[硬件标识](https://learn.microsoft.com/en-us/windows/win32/medfound/mft-enum-hardware-url-attribute)，不确定时记录未知。枚举和初始化成功都不能替代一段实际编码及回读。

- 首选 H.264 High，受限时尝试 Main，让编码器协商 Level。先从平均码率可控的模式开始。按编码器能力请求约 2 秒关键帧间隔，回读验证。质量 VBR 下不能依赖平均码率控制文件大小，参见 [H.264 编码属性](https://learn.microsoft.com/en-us/windows/win32/medfound/h-264-video-encoder)。HEVC 需验证本机编码、解码、封装和接收端，120 fps 需足够高的源更新率和持续吞吐。
- 视频等待队列建议先限 2 帧，满时仅替换尚未提交的过时帧，保持真实时间。不能覆盖正在编码的表面，`WriteSample` 返回不作为回收通知。验证[受跟踪样本释放回调](https://learn.microsoft.com/en-us/windows/win32/api/mfidl/nf-mfidl-imftrackedsample-setallocator)或等效所有权机制。区分帧池、待写、编码持有、心跳引用，确保编码器延迟时不会耗尽纹理死锁。
- [WriteSample 默认可能阻塞](https://learn.microsoft.com/en-us/windows/win32/api/mfreadwrite/nf-mfreadwrite-imfsinkwriter-writesample)。只在专用媒体线程提交两个流，按时间推进，控制消息不与视频挤队列。持续积压时提示降低帧率，无法恢复则安全停止。软编优先原尺寸 30 fps，超出能力再征求是否降低分辨率，不接受就退出准备。
- [Finalize](https://learn.microsoft.com/en-us/windows/win32/api/mfreadwrite/nf-mfreadwrite-imfsinkwriter-finalize) 无回调时会阻塞，异步则须等 OnFinalize 成功。停止时 UI 独立响应，重复请求幂等。超时继续显示处理状态，不能强杀线程或提前移动文件。

## 5. 音画时间线

`timeline.rs` 统一使用 100 ns 时间单位。WGC [SystemRelativeTime](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.direct3d11captureframe.systemrelativetime?view=winrt-26100) 对应合成时刻。WASAPI [GetBuffer](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudiocaptureclient-getbuffer) 返回的 QPCPosition 已换算为 100 ns。仅对原始 QPC tick 做一次换算，乘法用 128 位中间值。不能用回调抵达时间替代采集时间。

~~~text
原始时钟换算      q100 = ticks × 10_000_000 / frequency
当前段媒体时间    pts = 前面有效段总时长 + q100 − 本段首个有效视频帧时刻
音频边界          samples(t) = floor(t × 48_000 / 10_000_000)
音频包时长        pts(n + count) − pts(n)，其中 pts(n) = floor(n × 10_000_000 / 48_000)
~~~

1. 每段起点为首次开始或恢复后的有效视频帧，段尾为暂停或停止的命令时刻。取半开区间，丢弃越界旧帧，音频跨界包按采样点切开。例如录像 3 秒、暂停 5 秒、继续 2 秒，成片约 5 秒，目标 PCM 为每声道 240,000 个采样帧。暂停中停止直接使用上一段尾。
2. 视频按源时钟限帧，用累计时间求下一边界，避免逐帧四舍五入。保留一张待决画面，用下一有效时间决定 duration。首帧最多等待一个帧周期即提交，静止时重用自有纹理，最长 500 ms 写一个延续样本。停止时用最后一个正时长覆盖到段尾，无有效首帧则取消。不写重复 PTS 或零时长尾帧。验证静态起录、切回运动、暂停后无新帧和播放器拖动。若兼容性不佳，再比较固定帧率方案的功耗和文件大小。
3. `audio/loopback.rs` 采用 [WASAPI 共享模式事件回环](https://learn.microsoft.com/en-us/windows/win32/coreaudio/loopback-recording)。Win11 支持事件模式。无包期间仍由时间线定时推进静音，不能把事件模式等同于持续送包。先验证 [GetMixFormat](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudioclient-getmixformat) 和自动格式转换，不支持时以设备混合格式采集再转换。静音渲染客户端只作为有复现依据的兼容措施。
4. 音频线程收到事件就充分排空端点，按真实包长读取并及时释放。内部统一 48 kHz、双声道，10 ms 即 480 帧是处理单位。区分静音、断续、时间戳不可靠等[缓冲标志](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/ne-audioclient-_audclnt_bufferflags)。以有限等待吸收迟到，按媒体时间填零或裁去重叠样本，不重复写入。持续偏差经平滑估计校正重采样比，设备重连后重置估计。100 ppm 的偏差在 15 分钟会累积到 90 ms，首包对齐不足以保证 <50 ms。
5. 预留约 5 ms 即 240 帧音频尾缓冲，在暂停、恢复、静音切换时做增益斜坡。`clamp` 属于硬裁切，未来混音需预留余量。提交 AAC 前转换为 i16。微软 [AAC 编码器文档](https://learn.microsoft.com/en-us/windows/win32/medfound/aac-encoder)列出的双声道档位最高为 24,000 字节/秒，即 192 kbps。本机 256 实验可行，故按能力开启。首版单音源无需先实现常驻混音器。

## 6. 预览与交付实现

`preview.rs` 先验证 [IMFMediaEngine](https://learn.microsoft.com/en-us/windows/win32/api/mfmediaengine/nn-mfmediaengine-imfmediaengine) 本地文件播放、音量、音画时钟和寻址，使用已有设备管理器，按 [OnVideoStreamTick 和 TransferVideoFrame](https://learn.microsoft.com/en-us/windows/win32/api/mfmediaengine/nf-mfmediaengine-imfmediaengine-transfervideoframe) 提交到可见尺寸的 DXGI 表面。暂停时停止持续绘制，关闭后 Shutdown。验证系统组件加载后单进程、工作集与退出回收。如果该路径不满足约束，再做 SourceReader 后台解码和 WASAPI 音频时钟。拖动使用新请求序号，清空旧缓冲，忽略过期帧。[寻址通常落在目标之前的关键帧](https://learn.microsoft.com/en-us/windows/win32/api/mfreadwrite/nf-mfreadwrite-imfsourcereader-setcurrentposition)，精确导出需继续解码。

`delivery.rs` 写 [DROPFILES](https://learn.microsoft.com/en-us/windows/win32/api/shlobj_core/ns-shlobj_core-dropfiles) 加双空结尾 UTF-16 绝对路径，文件先于剪贴板持久化。拖拽后续使用 STA 线程、OleInitialize、IDataObject、IDropSource 与 [DoDragDrop](https://learn.microsoft.com/en-us/windows/win32/api/ole2/nf-ole2-dodragdrop)，仅 COPY。拖放嵌套消息循环不得持有可变宿主借用。

## 7. 建议交付顺序

| 顺序 | 最小开发成果 | 通过后再往下做 |
| --- | --- | --- |
| 1 | 纯 Rust 会话、时间线、裁剪几何、文件状态、预览比例、热键组 | 单测覆盖奇数和负坐标、100 ppm 漂移、暂停边界、超时回调、连续停止、跨卷失败、复制后关闭 |
| 2 | 单屏 WGC → 共享设备 → 裁剪转色 → H.264 MP4 → 回读 | 真机排查首帧残影、边界彩条、色彩、几分钟静止、纹理回收、贴图并存，测提前准备收益 |
| 3 | 系统音、暂停恢复、控制条、托盘与设置 | 真实闪光和声音脉冲验证 15 分钟同步，断流重连，停止命令不丢失 |
| 4 | 可缩放有声预览、另存、复制、异常文件恢复 | 按 PRD R01–R11 完成发布验收，另测 NVIDIA、Intel、AMD 和软件路径，缺测能力单列 |
| 5 | HDR 完整覆盖、拖拽、倍速、裁剪、GIF、HEVC 或 120 fps | 每项独立验收，按实测体积与收益排序 |

`windows 0.58` 中按阶段增开 `Graphics_Capture`、`Graphics_DirectX_Direct3D11`、`Win32_System_WinRT_Graphics_Capture`、`Win32_System_WinRT_Direct3D11`、`Win32_Media_MediaFoundation`、`Win32_System_Performance`、`Win32_Media_Audio`。其余 feature 按实际符号依赖增补。避免仅因打开功能就增加常驻线程、启动时媒体初始化或不必要的 DLL 加载，核对导入表及进程模块。

每个实现阶段保留可重复测试，桌面、设备和外部客户端冒烟标 `#[ignore]`。PowerShell 运行 Cargo 前按仓库约定设置 PATH。正式功能合入时同步 README、文档和用户设置说明。本轮只评审方案，不改变现有产品行为。
