use super::*;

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
pub(super) fn verify(path: &Path, expected: &Path) -> Result<(), String> {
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

use std::sync::atomic::{AtomicBool, Ordering as CancelOrdering};
fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(CancelOrdering::Acquire) {
        Err("已取消模型下载".into())
    } else {
        Ok(())
    }
}
fn download_with_progress(
    url: &str,
    dest: &Path,
    timeout_ms: u32,
    prefix: &str,
    on_status: &mut impl FnMut(&str),
    cancel: &AtomicBool,
) -> Result<(), String> {
    check_cancel(cancel)?;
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
        check_cancel(cancel)
    })?;
    let result = verify(&tmp, dest)
        .and_then(|_| check_cancel(cancel))
        .and_then(|_| fs::rename(&tmp, dest).map_err(|e| e.to_string()));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// 一键下载并解压 ONNX Runtime（DirectML）以及指定档位的 PP-OCRv5 模型。
pub fn download_runtime_and_models(
    runtime_dir: &Path,
    tier: RapidOcrModelTier,
    on_status: impl FnMut(&str),
) -> Result<(), String> {
    download_cancellable(runtime_dir, tier, &AtomicBool::new(false), on_status)
}

#[test]
fn cancelled_download_does_not_touch_installed_files() {
    let dir = std::env::temp_dir().join(format!("lumipin-cancel-{}", std::process::id()));
    let flag = AtomicBool::new(true);
    let res = download_cancellable(&dir, RapidOcrModelTier::Mobile, &flag, |_| {
        panic!("取消后不可启动网络任务")
    });
    assert_eq!(res.unwrap_err(), "已取消模型下载");
    assert!(!dir.exists());
}
pub(crate) fn download_cancellable(
    runtime_dir: &Path,
    tier: RapidOcrModelTier,
    cancel: &AtomicBool,
    mut on_status: impl FnMut(&str),
) -> Result<(), String> {
    check_cancel(cancel)?;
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
            cancel,
        )?;

        on_status("正在安装已验证的 ONNX Runtime…");
        let extract_res =
            check_cancel(cancel).and_then(|_| extract_ort_dlls_from_zip(&nupkg_path, runtime_dir));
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
            cancel,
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
            cancel,
        )?;
    }

    check_cancel(cancel)?;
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
