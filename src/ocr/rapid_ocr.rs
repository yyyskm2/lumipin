//! Rust 原生 RapidOCR（ONNX Runtime + PP-OCRv5）离线高精度 OCR 引擎。
//!
//! - 零 Python、零 OpenCV、零子进程，单进程内基于 `ort`（动态加载 `onnxruntime.dll`）直接推理。
//! - 优先尝试 Windows 原生 DirectML GPU 加速，不可用时自动无缝降级到 CPU 多线程。
//! - 懒加载 + 空闲 60 秒自动释放 ONNX Session 并回收工作集内存。
//! - 支持一键下载 ONNX Runtime (DirectML) 与 ModelScope 官方 PP-OCRv5 模型。

use crate::config::{DataPaths, RapidOcrAccelerator, RapidOcrModelTier};
use crate::coords::RectPx;
use crate::ocr::{cluster_lines_to_blocks, OcrBackend, OcrDocument, OcrLine, OcrWord};
use crate::translate::http::download_file_to_path;
use crate::win::clipboard::BgraImage;
use ort::environment::Environment;
use ort::session::Session;
use ort::value::Tensor;
use std::collections::VecDeque;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// 空闲超过该时长后自动卸载 ONNX Session，释放内存。
const IDLE_UNLOAD_SECS: u64 = 60;

/// NuGet 官方 CDN Microsoft.ML.OnnxRuntime.DirectML 包（固定版本，DirectML 由系统或独立运行时提供）。
const ORT_DIRECTML_NUGET_URL: &str =
    "https://globalcdn.nuget.org/packages/microsoft.ml.onnxruntime.directml.1.22.1.nupkg";

/// ModelScope 官方 RapidAI/RapidOCR PP-OCRv5 模型直链。
const MODELSCOPE_BASE: &str =
    "https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/master/onnx/PP-OCRv5";

/// RapidOCR 模型与运行时的本地就绪状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RapidOcrStatus {
    pub runtime_dir: PathBuf,
    pub runtime_dll_ready: bool,
    pub mobile_ready: bool,
    pub server_ready: bool,
}

impl RapidOcrStatus {
    /// 指定档位是否已全部就绪（运行时 DLL + det + rec）。
    pub fn is_tier_ready(&self, tier: RapidOcrModelTier) -> bool {
        self.runtime_dll_ready
            && match tier {
                RapidOcrModelTier::Mobile => self.mobile_ready,
                RapidOcrModelTier::Server => self.server_ready,
            }
    }

    /// 面向 UI 展示的简短中文状态摘要。
    pub fn summary_text(&self, tier: RapidOcrModelTier) -> String {
        let tier_name = match tier {
            RapidOcrModelTier::Mobile => "PP-OCRv5 Mobile",
            RapidOcrModelTier::Server => "PP-OCRv5 Server",
        };
        if self.is_tier_ready(tier) {
            let latest = LAST_RUN.lock().ok().and_then(|s| {
                s.as_ref()
                    .filter(|(t, _)| *t == tier)
                    .map(|(_, s)| s.clone())
            });
            format!(
                "{tier_name} · {}",
                latest.as_deref().unwrap_or("已安装，加载时校验")
            )
        } else if !self.runtime_dll_ready {
            "未就绪：缺少 ONNX Runtime，点击下方按钮一键下载（约 39 MB）".to_string()
        } else {
            format!("未就绪：缺少 {tier_name} 模型，点击下方按钮一键下载")
        }
    }
}

/// 返回 RapidOCR 运行时根目录（`<data_dir>/ocr_runtime`）。
pub fn default_runtime_dir() -> PathBuf {
    DataPaths::detect_runtime().ocr_runtime_dir()
}

/// 查询指定档位的 `(det_path, rec_path)`。
pub fn model_paths(runtime_dir: &Path, tier: RapidOcrModelTier) -> (PathBuf, PathBuf) {
    let model_dir = runtime_dir.join("models").join("ppocr_v5");
    match tier {
        RapidOcrModelTier::Mobile => (
            model_dir.join("ch_PP-OCRv5_det_mobile.onnx"),
            model_dir.join("ch_PP-OCRv5_rec_mobile.onnx"),
        ),
        RapidOcrModelTier::Server => (
            model_dir.join("ch_PP-OCRv5_det_server.onnx"),
            model_dir.join("ch_PP-OCRv5_rec_server.onnx"),
        ),
    }
}

// 固定官方发行件的字节数和摘要，远端版本变化需先复核清单。
fn manifest(path: &Path) -> Option<(u64, &'static str)> {
    Some(match path.file_name()?.to_str()? {
        "onnxruntime.dll" => (
            16468024,
            "f722dd91a311b9fa4b7f2341d22c379a72fb7bc5b639df18b64821f23cdde14b",
        ),
        "ort_directml.nupkg" => (
            17564884,
            "210823f9932f81f222e2d05d04531d948a4d75dbf527dfb94195ad61371ab728",
        ),
        "ch_PP-OCRv5_det_mobile.onnx" => (
            4819576,
            "4d97c44a20d30a81aad087d6a396b08f786c4635742afc391f6621f5c6ae78ae",
        ),
        "ch_PP-OCRv5_rec_mobile.onnx" => (
            16631306,
            "5825fc7ebf84ae7a412be049820b4d86d77620f204a041697b0494669b1742c5",
        ),
        "ch_PP-OCRv5_det_server.onnx" => (
            88118768,
            "0f8846b1d4bba223a2a2f9d9b44022fbc22cc019051a602b41a7fda9667e4cad",
        ),
        "ch_PP-OCRv5_rec_server.onnx" => (
            84577022,
            "e09385400eaaaef34ceff54aeb7c4f0f1fe014c27fa8b9905d4709b65746562a",
        ),
        _ => return None,
    })
}
fn non_empty_file(path: &Path) -> bool {
    manifest(path)
        .is_some_and(|(len, _)| fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == len))
}
fn verify(path: &Path, expected: &Path) -> Result<(), String> {
    let (size, hash) = manifest(expected).ok_or("没有对应的模型清单")?;
    if fs::metadata(path).map_err(|e| e.to_string())?.len() != size {
        return Err("文件大小异常，请检查并修复模型".into());
    }
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let mut digest = [0u8; 32];
    let mut n = 32;
    unsafe {
        windows::Win32::Security::Cryptography::CryptHashCertificate2(
            windows::core::w!("SHA256"),
            0,
            None,
            Some(&bytes),
            Some(digest.as_mut_ptr()),
            &mut n,
        )
    }
    .map_err(|e| e.to_string())?;
    let actual: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    if actual != hash {
        return Err(format!(
            "{} 完整性校验失败，请检查并修复模型",
            expected.display()
        ));
    }
    Ok(())
}

#[test]
fn reject_truncated_runtime() {
    let file = std::env::temp_dir().join(format!("lumipin-test-{}.tmp", std::process::id()));
    fs::write(&file, [0; 2048]).unwrap();
    assert!(verify(&file, Path::new("onnxruntime.dll")).is_err());
    fs::remove_file(file).unwrap();
}

/// 检查本地运行时与模型文件是否就绪。
pub fn inspect_status(runtime_dir: &Path) -> RapidOcrStatus {
    let (m_det, m_rec) = model_paths(runtime_dir, RapidOcrModelTier::Mobile);
    let (s_det, s_rec) = model_paths(runtime_dir, RapidOcrModelTier::Server);
    RapidOcrStatus {
        runtime_dir: runtime_dir.to_path_buf(),
        runtime_dll_ready: non_empty_file(&runtime_dir.join("onnxruntime.dll")),
        mobile_ready: non_empty_file(&m_det) && non_empty_file(&m_rec),
        server_ready: non_empty_file(&s_det) && non_empty_file(&s_rec),
    }
}

fn download_with_progress(
    url: &str,
    dest: &Path,
    timeout_ms: u32,
    prefix: &str,
    on_status: &mut impl FnMut(&str),
) -> Result<(), String> {
    let mut last_pct = u64::MAX;
    let tmp = dest.with_extension("verified-download");
    download_file_to_path(url, &tmp, timeout_ms, |done, total| {
        if let Some(pct) = total.and_then(|tot| (done * 100).checked_div(tot)) {
            let pct = pct.min(100);
            if pct != last_pct && (pct % 5 == 0 || pct == 100) {
                last_pct = pct;
                on_status(&format!("{prefix} ({pct}%)…"));
            }
        }
    })?;
    let result = verify(&tmp, dest).and_then(|_| fs::rename(&tmp, dest).map_err(|e| e.to_string()));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// 一键下载并解压 ONNX Runtime（DirectML）以及指定档位的 PP-OCRv5 模型。
pub fn download_runtime_and_models(
    runtime_dir: &Path,
    tier: RapidOcrModelTier,
    mut on_status: impl FnMut(&str),
) -> Result<(), String> {
    static DOWNLOAD: Mutex<()> = Mutex::new(());
    let _guard = DOWNLOAD
        .try_lock()
        .map_err(|_| "已有模型正在下载，请稍后检查进度")?;
    on_status("正在检查文件完整性…");
    fs::create_dir_all(runtime_dir).map_err(|e| format!("创建 ocr_runtime 目录失败: {e}"))?;

    let ort_dll = runtime_dir.join("onnxruntime.dll");
    if verify(&ort_dll, &ort_dll).is_err() {
        on_status("正在下载 ONNX Runtime (DirectML) 运行时…");
        let nupkg_path = runtime_dir.join("ort_directml.nupkg");
        download_with_progress(
            ORT_DIRECTML_NUGET_URL,
            &nupkg_path,
            120_000,
            "正在下载 ONNX Runtime 运行时",
            &mut on_status,
        )?;

        on_status("正在安装已验证的 ONNX Runtime…");
        let extract_res = extract_ort_dlls_from_zip(&nupkg_path, runtime_dir);
        let _ = fs::remove_file(&nupkg_path);
        extract_res?;
    }

    let (det_path, rec_path) = model_paths(runtime_dir, tier);
    let (det_url, rec_url, label) = match tier {
        RapidOcrModelTier::Mobile => (
            format!("{MODELSCOPE_BASE}/det/ch_PP-OCRv5_det_mobile.onnx"),
            format!("{MODELSCOPE_BASE}/rec/ch_PP-OCRv5_rec_mobile.onnx"),
            "PP-OCRv5 Mobile",
        ),
        RapidOcrModelTier::Server => (
            format!("{MODELSCOPE_BASE}/det/ch_PP-OCRv5_det_server.onnx"),
            format!("{MODELSCOPE_BASE}/rec/ch_PP-OCRv5_rec_server.onnx"),
            "PP-OCRv5 Server",
        ),
    };

    if verify(&det_path, &det_path).is_err() {
        let msg = format!("正在下载 {label} 检测模型 (det)…");
        on_status(&msg);
        download_with_progress(
            &det_url,
            &det_path,
            180_000,
            &format!("正在下载 {label} 检测模型"),
            &mut on_status,
        )?;
    }

    if verify(&rec_path, &rec_path).is_err() {
        let msg = format!("正在下载 {label} 识别模型 (rec)…");
        on_status(&msg);
        download_with_progress(
            &rec_url,
            &rec_path,
            300_000,
            &format!("正在下载 {label} 识别模型"),
            &mut on_status,
        )?;
    }

    if let Ok(mut s) = LAST_RUN.lock() {
        *s = Some((tier, "已验证 SHA-256".to_string()));
    }
    on_status(&format!("{label} 运行时与模型已准备就绪"));
    Ok(())
}

fn extract_ort_dlls_from_zip(zip_path: &Path, target_dir: &Path) -> Result<(), String> {
    let file = fs::File::open(zip_path).map_err(|e| format!("打开运行时压缩包失败: {e}"))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("解析运行时压缩包失败: {e}"))?;

    let mut found_ort = false;
    let mut found_dml = false;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("读取压缩包条目失败: {e}"))?;
        let name = entry.name().replace('\\', "/");
        let lower = name.to_ascii_lowercase();
        let target_name =
            if lower.ends_with("/win-x64/native/onnxruntime.dll") || lower == "onnxruntime.dll" {
                found_ort = true;
                Some("onnxruntime.dll")
            } else if lower.ends_with("/win-x64/native/directml.dll") || lower == "directml.dll" {
                found_dml = true;
                Some("DirectML.dll")
            } else {
                None
            };

        if let Some(out_name) = target_name {
            let out_path = target_dir.join(out_name);
            let tmp_path = out_path.with_extension("part");
            let mut buf = Vec::with_capacity(entry.size() as usize);
            entry
                .read_to_end(&mut buf)
                .map_err(|e| format!("解压 {out_name} 失败: {e}"))?;
            fs::write(&tmp_path, &buf).map_err(|e| format!("写入 {out_name} 失败: {e}"))?;
            if out_name == "onnxruntime.dll" {
                verify(&tmp_path, &out_path)?;
            }
            fs::rename(&tmp_path, &out_path).map_err(|e| format!("替换 {out_name} 失败: {e}"))?;
        }
    }

    if !found_ort {
        return Err("压缩包中未找到 win-x64 onnxruntime.dll".to_string());
    }
    if !found_dml {
        // DirectML.dll 缺失时仍可降级 CPU，不作为硬失败
    }
    Ok(())
}

/// RapidOCR 本地离线后端（实现 `OcrBackend`）。
#[derive(Debug, Clone)]
pub struct RapidOcrBackend {
    pub runtime_dir: PathBuf,
    pub tier: RapidOcrModelTier,
    pub accelerator: RapidOcrAccelerator,
}

impl RapidOcrBackend {
    pub fn from_config(tier: RapidOcrModelTier, accelerator: RapidOcrAccelerator) -> Self {
        Self {
            runtime_dir: default_runtime_dir(),
            tier,
            accelerator,
        }
    }

    pub fn is_ready(&self) -> bool {
        inspect_status(&self.runtime_dir).is_tier_ready(self.tier)
    }
}

impl OcrBackend for RapidOcrBackend {
    fn is_local_offline(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "RapidOCR (PP-OCRv5)"
    }

    fn recognize(&self, image: &BgraImage, _source_lang: &str) -> Result<OcrDocument, String> {
        if image.width == 0 || image.height == 0 {
            return Ok(OcrDocument::default());
        }
        let result = run_rapid_ocr(image, &self.runtime_dir, self.tier, self.accelerator);
        if result.is_err() {
            if let Ok(mut s) = LAST_RUN.lock() {
                *s = Some((self.tier, "加载或识别异常，请检查模型".into()));
            }
        }
        result
    }
}

// ====================== 全局懒加载与空闲卸载缓存 ======================

struct LoadedEngine {
    runtime_dir: PathBuf,
    tier: RapidOcrModelTier,
    accelerator: RapidOcrAccelerator,
    det: Session,
    rec: Session,
    charset: Vec<String>,
    backend: &'static str,
    last_used: Instant,
}

static ORT_ENV: OnceLock<Environment> = OnceLock::new();
static ENGINE_CACHE: OnceLock<Mutex<Option<LoadedEngine>>> = OnceLock::new();
static LAST_RUN: Mutex<Option<(RapidOcrModelTier, String)>> = Mutex::new(None);
static WATCHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn engine_cache() -> &'static Mutex<Option<LoadedEngine>> {
    ENGINE_CACHE.get_or_init(|| Mutex::new(None))
}

fn ensure_idle_watcher() {
    use std::sync::atomic::Ordering;
    if WATCHING.swap(true, Ordering::AcqRel) {
        return;
    }
    if std::thread::Builder::new()
        .name("lumipin-rapidocr-idle".into())
        .spawn(|| {
            let timeout = Duration::from_secs(IDLE_UNLOAD_SECS);
            let mut wait = timeout;
            loop {
                std::thread::sleep(wait);
                let Ok(mut guard) = engine_cache().lock() else {
                    WATCHING.store(false, Ordering::Release);
                    return;
                };
                if let Some(engine) = guard.as_ref() {
                    wait = timeout.saturating_sub(engine.last_used.elapsed());
                    if !wait.is_zero() {
                        continue;
                    }
                }
                let old = guard.take();
                WATCHING.store(false, Ordering::Release);
                drop(guard);
                if old.is_some() {
                    drop(old);
                    trim_process_working_set();
                }
                return;
            }
        })
        .is_err()
    {
        WATCHING.store(false, Ordering::Release);
    }
}

fn trim_process_working_set() {
    unsafe {
        let proc = windows::Win32::System::Threading::GetCurrentProcess();
        let _ = windows::Win32::System::ProcessStatus::K32EmptyWorkingSet(proc);
    }
}

/// 主动释放已加载的 ONNX Session（例如切换模型档位或退出清理时）。
pub fn unload_cached_engine() {
    // 不在窗口消息中等候推理锁或释放大型会话。
    let _ = crate::win::jobs::IO.submit(|| {
        if let Ok(mut guard) = engine_cache().lock() {
            *guard = None;
        }
        trim_process_working_set();
    });
}

fn ensure_ort_initialized(runtime_dir: &Path) -> Result<&'static Environment, String> {
    static INIT: Mutex<()> = Mutex::new(());
    let _init = INIT.lock().map_err(|_| "运行时初始化失败")?;
    if let Some(env) = ORT_ENV.get() {
        return Ok(env);
    }
    let ort_path = runtime_dir.join("onnxruntime.dll");
    verify(&ort_path, &ort_path)?;
    {
        let dml_dll = runtime_dir.join("DirectML.dll");
        if dml_dll.is_file() {
            let _ = ort::util::preload_dylib(&dml_dll);
        }
        let ort_dll = runtime_dir.join("onnxruntime.dll");
        if !ort_dll.is_file() {
            return Err(format!("未找到 ONNX Runtime 动态库：{}", ort_dll.display()));
        }
        let env = ort::init_from(&ort_dll)
            .map_err(|e| format!("加载 onnxruntime.dll 失败: {e}"))?
            .with_name("LumiPinRapidOCR")
            .build()
            .map_err(|e| format!("初始化 ONNX Runtime 环境失败: {e}"))?;
        Ok(ORT_ENV.get_or_init(|| env))
    }
}

fn build_session(
    env: &Environment,
    model_path: &Path,
    accelerator: RapidOcrAccelerator,
) -> Result<(Session, bool), String> {
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 6))
        .unwrap_or(4);

    if accelerator == RapidOcrAccelerator::Auto {
        let try_dml: ort::Result<Session> = (|| {
            let b = Session::builder(env)?;
            let b = b.with_memory_pattern(false)?;
            let b = b.with_parallel_execution(false)?;
            let b = b.with_intra_threads(threads)?;
            let mut b = b.with_execution_providers([
                ort::ep::DirectML::default().build().error_on_failure(),
                ort::ep::CPU::default().build(),
            ])?;
            b.commit_from_file(model_path)
        })();
        if let Ok(sess) = try_dml {
            return Ok((sess, true));
        }
    }

    (|| -> ort::Result<Session> {
        let b = Session::builder(env)?;
        let b = b.with_intra_threads(threads)?;
        let mut b = b.with_execution_providers([ort::ep::CPU::default().build()])?;
        b.commit_from_file(model_path)
    })()
    .map(|s| (s, false))
    .map_err(|e| format!("加载 ONNX 模型失败 {}: {e}", model_path.display()))
}

fn load_charset_for_rec(rec: &Session, runtime_dir: &Path) -> Result<Vec<String>, String> {
    // 1. 优先从 RapidOCR ONNX 模型内置的 metadata("character") 读取
    let raw_dict = if let Ok(meta) = rec.metadata() {
        meta.custom("character")
    } else {
        None
    };

    let text = if let Some(s) = raw_dict {
        s
    } else {
        // 2. 回退读取同目录下的外置字典文件
        let model_dir = runtime_dir.join("models").join("ppocr_v5");
        let candidates = [
            model_dir.join("ppocrv5_dict.txt"),
            model_dir.join("dict.txt"),
            runtime_dir.join("ppocrv5_dict.txt"),
        ];
        let mut loaded = None;
        for p in &candidates {
            if let Ok(content) = fs::read_to_string(p) {
                if !content.trim().is_empty() {
                    loaded = Some(content);
                    break;
                }
            }
        }
        loaded.ok_or_else(|| {
            "识别模型中未包含内置字符表，且目录中缺少 ppocrv5_dict.txt".to_string()
        })?
    };

    Ok(parse_ctc_charset(&text))
}

/// 解析 PP-OCR 字典文本：索引 0 固定为 CTC blank，之后为字典每一行，末尾补空格。
pub(crate) fn parse_ctc_charset(raw: &str) -> Vec<String> {
    let mut charset = Vec::with_capacity(18_400);
    charset.push(String::new()); // index 0 = blank
    for line in raw.lines() {
        let ch = line.trim_end_matches('\r');
        charset.push(ch.to_string());
    }
    // PaddleOCR / RapidOCR 约定：末尾额外附加空格字符
    charset.push(" ".to_string());
    charset
}

fn run_rapid_ocr(
    image: &BgraImage,
    runtime_dir: &Path,
    tier: RapidOcrModelTier,
    accelerator: RapidOcrAccelerator,
) -> Result<OcrDocument, String> {
    let started = Instant::now();
    let status = inspect_status(runtime_dir);
    if !status.is_tier_ready(tier) {
        return Err(status.summary_text(tier));
    }

    let env = ensure_ort_initialized(runtime_dir)?;

    let mut guard = engine_cache()
        .lock()
        .map_err(|_| "RapidOCR 引擎锁异常".to_string())?;

    let need_reload = match guard.as_ref() {
        Some(eng) => {
            eng.runtime_dir != runtime_dir || eng.tier != tier || eng.accelerator != accelerator
        }
        None => true,
    };

    if need_reload {
        *guard = None;
        let (det_path, rec_path) = model_paths(runtime_dir, tier);
        verify(&det_path, &det_path)?;
        verify(&rec_path, &rec_path)?;
        let (det, det_gpu) = build_session(env, &det_path, accelerator)?;
        let (rec, rec_gpu) = build_session(env, &rec_path, accelerator)?;
        let charset = load_charset_for_rec(&rec, runtime_dir)?;
        *guard = Some(LoadedEngine {
            runtime_dir: runtime_dir.to_path_buf(),
            tier,
            accelerator,
            det,
            rec,
            charset,
            backend: match (det_gpu, rec_gpu) {
                (true, true) => "DirectML",
                (false, false) => "CPU",
                _ => "DirectML + CPU",
            },
            last_used: Instant::now(),
        });
    }

    let eng = guard
        .as_mut()
        .ok_or_else(|| "RapidOCR 引擎初始化失败".to_string())?;
    let result = (|| {
        // 1. 检测文本行包围盒
        let boxes = detect_text_boxes(&mut eng.det, image)?;
        if boxes.is_empty() {
            return Ok(OcrDocument::default());
        }

        // 2. 批量识别每一行并反算词框坐标
        let lines = recognize_boxes(&mut eng.rec, &eng.charset, image, &boxes)?;
        let blocks = cluster_lines_to_blocks(&lines);

        Ok(OcrDocument {
            blocks,
            lines,
            detected_language: None,
        })
    })();
    eng.last_used = Instant::now();
    ensure_idle_watcher();
    if let Ok(mut s) = LAST_RUN.lock() {
        *s = Some((
            tier,
            format!(
                "最近 {} · {} ms",
                eng.backend,
                started.elapsed().as_millis()
            ),
        ));
    }
    result
}

// ====================== DBNet 文本检测（纯 Rust 前后处理） ======================

const DET_LIMIT_SIDE_LEN: u32 = 1280;
const DET_PAD_PX: u32 = 16;
const DET_THRESH: f32 = 0.30;
const DET_BOX_THRESH: f32 = 0.50;
const DET_UNCLIP_RATIO: f32 = 1.55;

/// 给局部小图四周加浅色/边缘色留白，防止紧贴边缘的文字漏检。
fn pad_bgra_image(src: &BgraImage, pad: u32) -> BgraImage {
    let w = src.width;
    let h = src.height;
    let pw = w + pad * 2;
    let ph = h + pad * 2;
    let mut out = vec![0u8; (pw as usize) * (ph as usize) * 4];
    for y in 0..ph {
        let sy = y.saturating_sub(pad).min(h - 1);
        let src_row = (sy as usize) * (w as usize) * 4;
        let dst_row = (y as usize) * (pw as usize) * 4;
        for x in 0..pw {
            let sx = x.saturating_sub(pad).min(w - 1);
            let si = src_row + (sx as usize) * 4;
            let di = dst_row + (x as usize) * 4;
            out[di..di + 4].copy_from_slice(&src.pixels[si..si + 4]);
        }
    }
    BgraImage {
        width: pw,
        height: ph,
        pixels: out,
    }
}

/// 双线性采样 BGRA 图像并生成 NCHW f32 张量。
fn resize_bgra_to_nchw(
    src: &BgraImage,
    dst_w: usize,
    dst_h: usize,
    mean: [f32; 3],
    std: [f32; 3],
) -> Vec<f32> {
    let sw = src.width as f32;
    let sh = src.height as f32;
    let sw_i = src.width as usize;
    let sh_i = src.height as usize;
    let plane = dst_w * dst_h;
    let mut tensor = vec![0.0_f32; 3 * plane];

    let scale_x = sw / dst_w as f32;
    let scale_y = sh / dst_h as f32;

    for dy in 0..dst_h {
        let fy = ((dy as f32 + 0.5) * scale_y - 0.5).clamp(0.0, (sh - 1.0).max(0.0));
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh_i - 1);
        let wy = fy - y0 as f32;
        let wy0 = 1.0 - wy;

        for dx in 0..dst_w {
            let fx = ((dx as f32 + 0.5) * scale_x - 0.5).clamp(0.0, (sw - 1.0).max(0.0));
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(sw_i - 1);
            let wx = fx - x0 as f32;
            let wx0 = 1.0 - wx;

            let i00 = (y0 * sw_i + x0) * 4;
            let i10 = (y0 * sw_i + x1) * 4;
            let i01 = (y1 * sw_i + x0) * 4;
            let i11 = (y1 * sw_i + x1) * 4;

            let idx = dy * dst_w + dx;
            // BGRA 像素前 3 通道即 B, G, R，直接对应 PaddleOCR / RapidOCR 的 BGR 输入顺序
            for c in 0..3 {
                let v00 = src.pixels[i00 + c] as f32;
                let v10 = src.pixels[i10 + c] as f32;
                let v01 = src.pixels[i01 + c] as f32;
                let v11 = src.pixels[i11 + c] as f32;
                let top = v00 * wx0 + v10 * wx;
                let bot = v01 * wx0 + v11 * wx;
                let val = (top * wy0 + bot * wy) / 255.0;
                tensor[c * plane + idx] = (val - mean[c]) / std[c];
            }
        }
    }
    tensor
}

fn round_up_32(v: u32) -> usize {
    (v.max(32).div_ceil(32) * 32) as usize
}

fn detect_text_boxes(det: &mut Session, src: &BgraImage) -> Result<Vec<RectPx>, String> {
    let padded = pad_bgra_image(src, DET_PAD_PX);
    let max_side = padded.width.max(padded.height);
    let ratio = if max_side > DET_LIMIT_SIDE_LEN {
        DET_LIMIT_SIDE_LEN as f32 / max_side as f32
    } else {
        1.0
    };
    let dst_w = round_up_32((padded.width as f32 * ratio).round() as u32);
    let dst_h = round_up_32((padded.height as f32 * ratio).round() as u32);

    // RapidOCR / PaddleOCR DBNet 标准均值与方差
    let input_data = resize_bgra_to_nchw(
        &padded,
        dst_w,
        dst_h,
        [0.485, 0.456, 0.406],
        [0.229, 0.224, 0.225],
    );

    let input_tensor = Tensor::from_array(([1usize, 3, dst_h, dst_w], input_data))
        .map_err(|e| format!("构造检测输入张量失败: {e}"))?;

    let outputs = det
        .run(ort::inputs![input_tensor])
        .map_err(|e| format!("DBNet 文本检测推理失败: {e}"))?;

    let (shape, prob_map) = outputs[0]
        .try_extract_tensor::<f32>()
        .map_err(|e| format!("提取检测概率图失败: {e}"))?;

    // 输出形状通常为 [1, 1, H, W]
    let (out_h, out_w) = match shape.len() {
        4 => (shape[2] as usize, shape[3] as usize),
        3 => (shape[1] as usize, shape[2] as usize),
        2 => (shape[0] as usize, shape[1] as usize),
        _ => return Err(format!("未知检测输出维度: {shape:?}")),
    };

    let scale_x = padded.width as f32 / out_w.max(1) as f32;
    let scale_y = padded.height as f32 / out_h.max(1) as f32;

    let raw_boxes = extract_db_boxes(
        prob_map,
        out_w,
        out_h,
        DET_THRESH,
        DET_BOX_THRESH,
        DET_UNCLIP_RATIO,
    );

    let mut boxes = Vec::with_capacity(raw_boxes.len());
    let pad_i = DET_PAD_PX as i32;
    let orig_w = src.width as i32;
    let orig_h = src.height as i32;

    for (x0, y0, x1, y1) in raw_boxes {
        let l = (x0 * scale_x).floor() as i32 - pad_i;
        let t = (y0 * scale_y).floor() as i32 - pad_i;
        let r = (x1 * scale_x).ceil() as i32 - pad_i;
        let b = (y1 * scale_y).ceil() as i32 - pad_i;

        let l = l.clamp(0, orig_w);
        let t = t.clamp(0, orig_h);
        let r = r.clamp(0, orig_w);
        let b = b.clamp(0, orig_h);

        if r - l >= 4 && b - t >= 4 {
            boxes.push(RectPx::new(l, t, r, b));
        }
    }

    // 按视觉阅读顺序排序（先按行中心 y 分桶，再按 x 排序）
    boxes.sort_by_key(|r| {
        let cy = (r.top + r.bottom) / 2;
        (cy / 12, r.left)
    });

    Ok(boxes)
}

/// 纯 Rust DBNet 概率图后处理：4-邻域连通域提取 + 框均值过滤 + DBNet Unclip 扩张。
pub(crate) fn extract_db_boxes(
    prob: &[f32],
    w: usize,
    h: usize,
    thresh: f32,
    box_thresh: f32,
    unclip_ratio: f32,
) -> Vec<(f32, f32, f32, f32)> {
    if w == 0 || h == 0 || prob.len() < w * h {
        return Vec::new();
    }

    let mut visited = vec![false; w * h];
    let mut queue: VecDeque<usize> = VecDeque::new();
    let mut boxes = Vec::new();

    for y in 0..h {
        for x in 0..w {
            let start = y * w + x;
            if visited[start] || prob[start] <= thresh {
                continue;
            }

            visited[start] = true;
            queue.clear();
            queue.push_back(start);

            let mut min_x = x;
            let mut max_x = x;
            let mut min_y = y;
            let mut max_y = y;
            let mut count = 0usize;
            let mut prob_sum = 0.0_f32;

            while let Some(idx) = queue.pop_front() {
                let cx = idx % w;
                let cy = idx / w;
                count += 1;
                prob_sum += prob[idx];
                if cx < min_x {
                    min_x = cx;
                }
                if cx > max_x {
                    max_x = cx;
                }
                if cy < min_y {
                    min_y = cy;
                }
                if cy > max_y {
                    max_y = cy;
                }

                if cx > 0 {
                    let ni = idx - 1;
                    if !visited[ni] && prob[ni] > thresh {
                        visited[ni] = true;
                        queue.push_back(ni);
                    }
                }
                if cx + 1 < w {
                    let ni = idx + 1;
                    if !visited[ni] && prob[ni] > thresh {
                        visited[ni] = true;
                        queue.push_back(ni);
                    }
                }
                if cy > 0 {
                    let ni = idx - w;
                    if !visited[ni] && prob[ni] > thresh {
                        visited[ni] = true;
                        queue.push_back(ni);
                    }
                }
                if cy + 1 < h {
                    let ni = idx + w;
                    if !visited[ni] && prob[ni] > thresh {
                        visited[ni] = true;
                        queue.push_back(ni);
                    }
                }
            }

            let bw = (max_x - min_x + 1) as f32;
            let bh = (max_y - min_y + 1) as f32;
            if bw < 3.0 || bh < 3.0 || count < 6 {
                continue;
            }

            // 计算连通域内平均概率分（与 DBNet fast box score 等价）
            let mean_score = prob_sum / count as f32;
            if mean_score < box_thresh {
                continue;
            }

            // DBNet Unclip 扩张距离：d = area * unclip_ratio / perimeter
            let box_area = bw * bh;
            let perimeter = 2.0 * (bw + bh);
            let d = (box_area * unclip_ratio / perimeter).max(1.0);
            // 水平方向适当多留 10% 保护首尾字母，垂直方向按 d 扩张
            let dx = d * 1.1;
            let dy = d * 0.95;

            let x0 = (min_x as f32 - dx).clamp(0.0, w as f32);
            let y0 = (min_y as f32 - dy).clamp(0.0, h as f32);
            let x1 = (max_x as f32 + 1.0 + dx).clamp(0.0, w as f32);
            let y1 = (max_y as f32 + 1.0 + dy).clamp(0.0, h as f32);
            if x1 - x0 >= 3.0 && y1 - y0 >= 3.0 {
                boxes.push((x0, y0, x1, y1));
            }
        }
    }

    boxes
}

// ====================== SVTR 文本识别与 CTC 解码 ======================

const REC_IMG_HEIGHT: usize = 48;
const REC_MAX_WIDTH: usize = 1280;
const REC_BATCH_SIZE: usize = 6;
const REC_MIN_SCORE: f32 = 0.45;

fn crop_bgra(src: &BgraImage, rect: RectPx) -> BgraImage {
    let l = rect.left.clamp(0, src.width as i32) as u32;
    let t = rect.top.clamp(0, src.height as i32) as u32;
    let r = rect.right.clamp(0, src.width as i32) as u32;
    let b = rect.bottom.clamp(0, src.height as i32) as u32;
    let w = r.saturating_sub(l).max(1);
    let h = b.saturating_sub(t).max(1);
    let mut pixels = vec![0u8; (w as usize) * (h as usize) * 4];
    for y in 0..h {
        let sy = (t + y).min(src.height - 1);
        let src_start = ((sy * src.width + l) as usize) * 4;
        let dst_start = ((y * w) as usize) * 4;
        let row_bytes = (w as usize) * 4;
        if src_start + row_bytes <= src.pixels.len() {
            pixels[dst_start..dst_start + row_bytes]
                .copy_from_slice(&src.pixels[src_start..src_start + row_bytes]);
        }
    }
    BgraImage {
        width: w,
        height: h,
        pixels,
    }
}

fn recognize_boxes(
    rec: &mut Session,
    charset: &[String],
    src: &BgraImage,
    boxes: &[RectPx],
) -> Result<Vec<OcrLine>, String> {
    // 为减少 Batch 内右侧零填充浪费，先按宽高比排序推理，再恢复原始顺序
    let mut indices: Vec<usize> = (0..boxes.len()).collect();
    indices.sort_by(|&a, &b| {
        let ra = boxes[a].width() as f32 / boxes[a].height().max(1) as f32;
        let rb = boxes[b].width() as f32 / boxes[b].height().max(1) as f32;
        ra.total_cmp(&rb)
    });

    let mut results: Vec<Option<OcrLine>> = vec![None; boxes.len()];

    for chunk in indices.chunks(REC_BATCH_SIZE) {
        let batch_n = chunk.len();
        let mut crops = Vec::with_capacity(batch_n);
        let mut target_ws = Vec::with_capacity(batch_n);
        let mut max_w = 32usize;

        for &idx in chunk {
            let rect = boxes[idx];
            let crop = crop_bgra(src, rect);
            let aspect = crop.width as f32 / crop.height.max(1) as f32;
            let tw = ((REC_IMG_HEIGHT as f32 * aspect).ceil() as usize).clamp(16, REC_MAX_WIDTH);
            if tw > max_w {
                max_w = tw;
            }
            crops.push((idx, rect, crop));
            target_ws.push(tw);
        }

        // 对齐到 8 的倍数
        let batch_w = max_w.div_ceil(8) * 8;
        let plane = REC_IMG_HEIGHT * batch_w;
        let mut batch_data = vec![0.0_f32; batch_n * 3 * plane];

        for (bi, ((_, _, crop), &tw)) in crops.iter().zip(target_ws.iter()).enumerate() {
            let single =
                resize_bgra_to_nchw(crop, tw, REC_IMG_HEIGHT, [0.5, 0.5, 0.5], [0.5, 0.5, 0.5]);
            let single_plane = REC_IMG_HEIGHT * tw;
            let dst_batch_base = bi * 3 * plane;
            for c in 0..3 {
                for y in 0..REC_IMG_HEIGHT {
                    let src_row = c * single_plane + y * tw;
                    let dst_row = dst_batch_base + c * plane + y * batch_w;
                    batch_data[dst_row..dst_row + tw]
                        .copy_from_slice(&single[src_row..src_row + tw]);
                }
            }
        }

        let input_tensor = Tensor::from_array(([batch_n, 3, REC_IMG_HEIGHT, batch_w], batch_data))
            .map_err(|e| format!("构造识别输入张量失败: {e}"))?;

        let outputs = rec
            .run(ort::inputs![input_tensor])
            .map_err(|e| format!("SVTR 文本识别推理失败: {e}"))?;

        let (shape, logits) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("提取识别输出张量失败: {e}"))?;

        if shape.len() != 3 || shape[0] != batch_n as i64 || shape[1] <= 0 || shape[2] <= 0 {
            return Err(format!("未知识别输出维度: {shape:?}"));
        }
        let seq_len = shape[1] as usize;
        let num_classes = shape[2] as usize;

        for (bi, &(orig_idx, rect, _)) in crops.iter().enumerate() {
            let sample_offset = bi * seq_len * num_classes;
            let sample_slice = &logits[sample_offset..sample_offset + seq_len * num_classes];
            // 有效时间步仅覆盖实际内容宽度 tw 对应的比例
            let valid_ratio = (target_ws[bi] as f32 / batch_w.max(1) as f32).clamp(0.05, 1.0);
            let valid_steps = ((seq_len as f32 * valid_ratio).ceil() as usize).clamp(1, seq_len);
            if let Some(line) =
                decode_ctc_line(sample_slice, valid_steps, num_classes, charset, rect)
            {
                results[orig_idx] = Some(line);
            }
        }
    }

    Ok(results.into_iter().flatten().collect())
}

/// CTC Greedy 解码，并根据时间步比例切分精准的 `OcrWord` 坐标框。
pub(crate) fn decode_ctc_line(
    logits: &[f32],
    seq_len: usize,
    num_classes: usize,
    charset: &[String],
    rect: RectPx,
) -> Option<OcrLine> {
    if seq_len == 0 || num_classes == 0 {
        return None;
    }

    let mut tokens: Vec<(String, usize)> = Vec::new();
    let mut prev_idx: usize = 0;
    let mut score_sum = 0.0_f32;
    let mut score_cnt = 0usize;

    for t in 0..seq_len {
        let row = &logits[t * num_classes..(t + 1) * num_classes];
        let mut best_i = 0usize;
        let mut best_v = f32::NEG_INFINITY;
        for (i, &v) in row.iter().enumerate() {
            if v > best_v {
                best_v = v;
                best_i = i;
            }
        }
        if best_i != 0 && best_i != prev_idx {
            if let Some(ch) = charset.get(best_i) {
                if !ch.is_empty() {
                    tokens.push((ch.clone(), t));
                    // 某些模型输出已是 softmax 概率，某些输出是 logits；兼容两者
                    let prob = if (0.0..=1.0001).contains(&best_v) {
                        best_v
                    } else {
                        1.0 / (1.0 + (-best_v).exp())
                    };
                    score_sum += prob;
                    score_cnt += 1;
                }
            }
        }
        prev_idx = best_i;
    }

    if tokens.is_empty() {
        return None;
    }
    let avg_score = score_sum / score_cnt.max(1) as f32;
    if avg_score < REC_MIN_SCORE {
        return None;
    }

    let full_text: String = tokens.iter().map(|(s, _)| s.as_str()).collect();
    let trimmed = full_text.trim();
    if trimmed.is_empty() {
        return None;
    }

    // 按空格切分为 OcrWord，并按时间步线性映射每个词的水平像素范围
    let mut words = Vec::new();
    let mut cur_text = String::new();
    let mut cur_start_t: Option<usize> = None;
    let mut cur_end_t: usize = 0;

    let flush_word = |words: &mut Vec<OcrWord>,
                      cur_text: &mut String,
                      cur_start_t: &mut Option<usize>,
                      cur_end_t: usize| {
        if let Some(st) = cur_start_t.take() {
            let t_text = cur_text.trim();
            if !t_text.is_empty() {
                let span_x = rect.width() as f32;
                let x0 = rect.left + ((st as f32 / seq_len as f32) * span_x).floor() as i32;
                let x1 =
                    rect.left + (((cur_end_t + 1) as f32 / seq_len as f32) * span_x).ceil() as i32;
                let l = x0.clamp(rect.left, rect.right.saturating_sub(1));
                let r = x1.clamp(l + 1, rect.right);
                words.push(OcrWord {
                    rect_px: RectPx::new(l, rect.top, r, rect.bottom),
                    text: t_text.to_string(),
                });
            }
        }
        cur_text.clear();
    };

    for (tok, t) in tokens {
        if tok.chars().all(char::is_whitespace) {
            flush_word(&mut words, &mut cur_text, &mut cur_start_t, cur_end_t);
        } else {
            if cur_start_t.is_none() {
                cur_start_t = Some(t);
            }
            cur_end_t = t;
            cur_text.push_str(&tok);
        }
    }
    flush_word(&mut words, &mut cur_text, &mut cur_start_t, cur_end_t);

    if words.is_empty() {
        words.push(OcrWord {
            rect_px: rect,
            text: trimmed.to_string(),
        });
    }

    Some(OcrLine {
        rect_px: rect,
        text: trimmed.to_string(),
        words,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_ctc_charset_adds_blank_and_space() {
        let cs = parse_ctc_charset("A\nB\r\n中\n");
        assert_eq!(cs[0], "");
        assert_eq!(cs[1], "A");
        assert_eq!(cs[2], "B");
        assert_eq!(cs[3], "中");
        assert_eq!(cs[4], " ");
    }

    #[test]
    fn test_extract_db_boxes_finds_connected_text_region() {
        let w = 64;
        let h = 32;
        let mut prob = vec![0.0_f32; w * h];
        // 在 (10..40, 8..16) 放置一个高概率文本块
        for y in 8..16 {
            for x in 10..40 {
                prob[y * w + x] = 0.92;
            }
        }
        let boxes = extract_db_boxes(&prob, w, h, 0.3, 0.5, 1.5);
        assert_eq!(boxes.len(), 1);
        let (x0, y0, x1, y1) = boxes[0];
        // Unclip 扩张后应比原核略大
        assert!(x0 < 10.0 && x1 > 40.0);
        assert!(y0 < 8.0 && y1 > 16.0);
    }

    #[test]
    fn test_decode_ctc_line_collapses_repeats_and_splits_words() {
        let charset = parse_ctc_charset("H\ni\n中\n文");
        // charset: 0="", 1="H", 2="i", 3="中", 4="文", 5=" "
        let num_classes = charset.len();
        // 序列: H, H, blank, i, space, 中, 文
        let seq = [1usize, 1, 0, 2, 5, 3, 4];
        let mut logits = vec![0.01_f32; seq.len() * num_classes];
        for (t, &cls) in seq.iter().enumerate() {
            logits[t * num_classes + cls] = 0.96;
        }
        let line = decode_ctc_line(
            &logits,
            seq.len(),
            num_classes,
            &charset,
            RectPx::new(0, 0, 140, 24),
        )
        .expect("应成功解码");
        assert_eq!(line.text, "Hi 中文");
        assert_eq!(line.words.len(), 2);
        assert_eq!(line.words[0].text, "Hi");
        assert_eq!(line.words[1].text, "中文");
        assert!(line.words[0].rect_px.right <= line.words[1].rect_px.left + 1);
    }

    #[test]
    fn test_inspect_status_missing_dir_reports_not_ready() {
        let dir = std::env::temp_dir().join("lumipin_test_nonexistent_ocr_dir_9981");
        let st = inspect_status(&dir);
        assert!(!st.is_tier_ready(RapidOcrModelTier::Mobile));
        assert!(!st.is_tier_ready(RapidOcrModelTier::Server));
    }

    #[test]
    #[ignore]
    fn smoke_download_and_compare_rapid_vs_winrt() {
        let dir = default_runtime_dir();
        println!("Runtime dir: {}", dir.display());
        download_runtime_and_models(&dir, RapidOcrModelTier::Mobile, |msg| {
            println!("[DL] {msg}");
        })
        .expect("下载运行时与模型失败");

        let img_path = std::env::var("LUMIPIN_TEST_OCR_IMG")
            .unwrap_or_else(|_| "captures/LumiPin_20261219_002635.png".to_string());
        let raw = fs::read(&img_path).expect("读取测试图失败");
        let img = crate::win::clipboard::decode_image_wic(&raw).expect("WIC 解码测试图失败");

        let t0 = Instant::now();
        let winrt_doc = crate::ocr::winrt_ocr::WinRtOcrBackend
            .recognize(&img, "auto")
            .unwrap_or_default();
        let t_winrt = t0.elapsed();

        let rapid =
            RapidOcrBackend::from_config(RapidOcrModelTier::Mobile, RapidOcrAccelerator::Auto);
        let t1 = Instant::now();
        let rapid_doc = rapid
            .recognize(&img, "auto")
            .expect("RapidOCR 首轮识别失败");
        let t_rapid_cold = t1.elapsed();

        let t2 = Instant::now();
        let rapid_doc2 = rapid.recognize(&img, "auto").expect("RapidOCR 热识别失败");
        let t_rapid_warm = t2.elapsed();

        println!("=== WinRT ({t_winrt:?}) ===\n{}\n", winrt_doc.full_text());
        println!(
            "=== RapidOCR (cold {t_rapid_cold:?}, warm {t_rapid_warm:?}, lines={}) ===\n{}\n",
            rapid_doc.lines.len(),
            rapid_doc.full_text()
        );
        assert!(!rapid_doc.is_empty(), "RapidOCR 不应返回空结果");
        assert_eq!(rapid_doc.lines.len(), rapid_doc2.lines.len());
    }
}
