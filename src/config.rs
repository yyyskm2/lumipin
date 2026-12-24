//! LumiPin 配置模型、便携模式路径、原子持久化与 Windows 原生 DPAPI 密钥加密保护。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};
use windows::Win32::Storage::FileSystem::{
    MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
};
use windows::Win32::System::SystemInformation::GetLocalTime;

/// OCR 引擎选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OcrEngineKind {
    /// 默认零配置：Win11 原生 Windows.Media.Ocr。
    #[default]
    WinRt,
    /// 本地高精度离线引擎：Rust 原生 RapidOCR（ONNX Runtime + PP-OCRv5，中英混排高精度）。
    RapidOcr,
    /// 可选高精度：OpenAI 兼容多模态 Vision API。
    OpenAiVision,
    /// 可选高精度：LumiPin 统一轻量 JSON HTTP OCR 契约。
    CustomHttp,
}

/// RapidOCR（PP-OCRv5）模型档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RapidOcrModelTier {
    /// 轻量版（约 21 MB，CPU 推理约 150-300 ms，推荐默认）。
    #[default]
    Mobile,
    /// 服务端高精版（约 173 MB，极限精度，推荐配合 DirectML GPU 加速）。
    Server,
}

/// RapidOCR 硬件加速策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RapidOcrAccelerator {
    /// 自动模式：优先 DirectML GPU 加速，不可用时无缝降级 CPU。
    #[default]
    Auto,
    /// 仅使用 CPU 多线程推理。
    Cpu,
}

/// 翻译引擎选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TranslateEngineKind {
    /// 默认零配置：WinHTTP 免费多源自动降级（Bing / Google / 有道）。
    #[default]
    FreeMulti,
    /// 高精度：OpenAI 兼容接口（JSON 批量整图上下文翻译）。
    OpenAiCompat,
}

/// OpenAI 兼容或自定义 HTTP 接口配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomApiConfig {
    pub base_url: String,
    pub model: String,
    /// 内存明文 API Key（落盘时在标准模式下经 DPAPI 加密，不直接序列化明文）。
    #[serde(skip)]
    pub api_key: String,
    /// 磁盘存储字段：标准模式为 `dpapi:<base64>`，便携模式为 `plain:<key>`。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub encrypted_api_key: String,
}

impl Default for CustomApiConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.openai.com/v1".to_string(),
            model: "gpt-4o-mini".to_string(),
            api_key: String::new(),
            encrypted_api_key: String::new(),
        }
    }
}

/// LumiPin 应用持久化配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub hotkey_capture: String,
    pub hotkey_pin: String,
    pub hotkey_translate: String,
    pub hotkey_toggle_pins: String,
    pub hotkey_record: String,
    pub hotkey_record_pause: String,
    pub record_audio: bool,
    pub record_cursor: bool,
    pub record_snapshot_visible: bool,
    pub record_auto_save: bool,
    pub record_fps: u32,
    pub source_lang: String,
    pub target_lang: String,
    pub ocr_engine: OcrEngineKind,
    pub rapid_ocr_tier: RapidOcrModelTier,
    pub rapid_ocr_accelerator: RapidOcrAccelerator,
    pub translate_engine: TranslateEngineKind,
    pub translate_fallback_to_free: bool,
    pub pin_auto_local_ocr: bool,
    pub translate_api: CustomApiConfig,
    pub vision_ocr_api: CustomApiConfig,
    pub last_save_dir: String,
    pub default_annotation_color: String,
    pub default_stroke_level: u8,
    pub default_mosaic_block: u32,
    pub max_scroll_height_px: u32,
    pub auto_start: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            hotkey_capture: "Ctrl+1".to_string(),
            hotkey_pin: "Ctrl+2".to_string(),
            hotkey_translate: "Ctrl+Alt+D".to_string(),
            hotkey_toggle_pins: "Shift+Ctrl+2".to_string(),
            hotkey_record: "Ctrl+Alt+R".into(),
            hotkey_record_pause: "Ctrl+Alt+P".into(),
            record_audio: false,
            record_cursor: true,
            record_snapshot_visible: true,
            record_auto_save: false,
            record_fps: 60,
            source_lang: "auto".to_string(),
            target_lang: "zh-CN".to_string(),
            ocr_engine: OcrEngineKind::WinRt,
            rapid_ocr_tier: RapidOcrModelTier::Mobile,
            rapid_ocr_accelerator: RapidOcrAccelerator::Auto,
            translate_engine: TranslateEngineKind::FreeMulti,
            translate_fallback_to_free: true,
            pin_auto_local_ocr: true,
            translate_api: CustomApiConfig::default(),
            vision_ocr_api: CustomApiConfig::default(),
            last_save_dir: String::new(),
            default_annotation_color: "#EF4444".to_string(),
            default_stroke_level: 1,
            default_mosaic_block: 10,
            max_scroll_height_px: 30_000,
            auto_start: false,
        }
    }
}

/// 数据目录与便携模式解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataPaths {
    pub data_dir: PathBuf,
    pub config_file: PathBuf,
    pub portable: bool,
}

impl DataPaths {
    /// 根据可执行文件目录与 APPDATA 路径解析数据位置（同级存在 `portable.flag` 时走便携模式）。
    pub fn resolve(exe_dir: &Path, appdata_dir: Option<&Path>) -> Self {
        let portable = exe_dir.join("portable.flag").is_file();
        let data_dir = if portable {
            exe_dir.join("data")
        } else if let Some(ad) = appdata_dir {
            ad.join("LumiPin")
        } else {
            exe_dir.join("data")
        };
        let config_file = data_dir.join("config.json");
        Self {
            data_dir,
            config_file,
            portable,
        }
    }

    /// 运行时自动解析当前进程数据路径。
    pub fn detect_runtime() -> Self {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));
        let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
        Self::resolve(&exe_dir, appdata.as_deref())
    }

    /// RapidOCR 外置运行时 DLL 与模型文件统一存放目录。
    pub fn ocr_runtime_dir(&self) -> PathBuf {
        self.data_dir.join("ocr_runtime")
    }
}

/// 解析默认截屏下载目录（优先用户配置；其次若位于项目 `target/release` 或 `target/debug` 下则落在项目目录 `captures\`；否则优先 D 盘 `captures` / `D:\LumiPin_Captures`）。
pub fn resolve_default_save_dir_with(
    configured_dir: &str,
    exe_dir: &Path,
    d_drive_exists: bool,
) -> PathBuf {
    let trimmed = configured_dir.trim();
    if !trimmed.is_empty() {
        return PathBuf::from(trimmed);
    }
    // 若运行的是 cargo 构建产物 `<project>\target\release\lumipin.exe` 或 `target\debug`，直接落在 `<project>\captures`
    if let Some(target_dir) = exe_dir.parent() {
        let exe_name = exe_dir.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let target_name = target_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if target_name.eq_ignore_ascii_case("target")
            && (exe_name.eq_ignore_ascii_case("release") || exe_name.eq_ignore_ascii_case("debug"))
        {
            if let Some(project_root) = target_dir.parent() {
                return project_root.join("captures");
            }
        }
    }
    let exe_str = exe_dir.to_string_lossy();
    if exe_str.starts_with("D:\\") || exe_str.starts_with("d:\\") {
        return exe_dir.join("captures");
    }
    if d_drive_exists {
        return PathBuf::from(r"D:\LumiPin_Captures");
    }
    exe_dir.join("captures")
}

/// 运行时解析当前有效的默认一键保存目录。
pub fn resolve_default_save_dir(configured_dir: &str) -> PathBuf {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let d_exists = Path::new(r"D:\").exists();
    resolve_default_save_dir_with(configured_dir, &exe_dir, d_exists)
}

fn capture_paths(dir: &Path) -> Result<impl Iterator<Item = PathBuf> + '_, String> {
    fs::create_dir_all(dir).map_err(|e| format!("创建保存目录失败 ({}): {e}", dir.display()))?;
    let st = unsafe { GetLocalTime() };
    let base = format!(
        "LumiPin_{:04}{:02}{:02}_{:02}{:02}{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    );
    Ok((0..10000).map(move |seq| {
        if seq == 0 {
            dir.join(format!("{base}.png"))
        } else {
            dir.join(format!("{base}_{seq}.png"))
        }
    }))
}

/// 生成带本地时间戳的默认长截图文件名（避免连续保存覆盖同名文件）。
pub fn default_long_capture_filename() -> String {
    let st = unsafe { GetLocalTime() };
    format!(
        "LumiPin_Long_{:04}{:02}{:02}_{:02}{:02}{:02}.png",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}

/// 生成候选名供显示。写入新文件必须使用独占创建。
pub fn next_capture_file_path(dir: &Path) -> Result<PathBuf, String> {
    capture_paths(dir)?
        .find(|p| !p.exists())
        .ok_or_else(|| "同名文件过多".into())
}

/// 以独占创建方式保存，确保快速连拍、并发贴图不会覆盖已有 PNG。
pub fn save_new_png(dir: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
    use std::io::Write;
    for path in capture_paths(dir)? {
        let mut f = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("无法新建 {} {e}", path.display())),
        };
        if let Err(e) = f.write_all(bytes) {
            drop(f);
            let _ = fs::remove_file(&path);
            return Err(format!("写入失败 {e}"));
        }
        return Ok(path);
    }
    Err("同名文件过多".into())
}

/// 使用 Windows 原生 DPAPI 加密当前用户密钥（输出 `dpapi:<base64>`）。
pub fn protect_secret_dpapi(plain: &str) -> Result<String, String> {
    if plain.is_empty() {
        return Ok(String::new());
    }
    let mut input = plain.as_bytes().to_vec();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: input.len() as u32,
        pbData: input.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(
            &in_blob,
            PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
        .map_err(|e| format!("DPAPI 加密失败: {e}"))?;
        let encrypted = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        let encoded = format!("dpapi:{}", base64_encode(encrypted));
        let _ = LocalFree(HLOCAL(out_blob.pbData as *mut _));
        Ok(encoded)
    }
}

/// 解密 DPAPI 或便携明文密钥字符串。
pub fn unprotect_secret_dpapi(stored: &str) -> Result<String, String> {
    if stored.is_empty() {
        return Ok(String::new());
    }
    if let Some(plain) = stored.strip_prefix("plain:") {
        return Ok(plain.to_string());
    }
    let Some(b64) = stored.strip_prefix("dpapi:") else {
        // 兼容直接填写的旧明文
        return Ok(stored.to_string());
    };
    let mut raw = base64_decode(b64)?;
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: raw.len() as u32,
        pbData: raw.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(
            &in_blob,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
        .map_err(|e| format!("DPAPI 解密失败: {e}"))?;
        let bytes = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        let text =
            String::from_utf8(bytes.to_vec()).map_err(|e| format!("密钥 UTF-8 无效: {e}"))?;
        let _ = LocalFree(HLOCAL(out_blob.pbData as *mut _));
        Ok(text)
    }
}

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// 标准 Base64 编码（无外部依赖）。
pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(B64_TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// 标准 Base64 解码（无外部依赖）。
pub fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !cleaned.len().is_multiple_of(4) {
        return Err("Base64 长度无效".to_string());
    }
    let mut out = Vec::with_capacity(cleaned.len() / 4 * 3);
    for chunk in cleaned.as_chunks::<4>().0 {
        let mut vals = [0u8; 4];
        let mut pad = 0usize;
        for (i, &c) in chunk.iter().enumerate() {
            if c == b'=' {
                pad += 1;
                vals[i] = 0;
            } else {
                vals[i] = match c {
                    b'A'..=b'Z' => c - b'A',
                    b'a'..=b'z' => c - b'a' + 26,
                    b'0'..=b'9' => c - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => return Err(format!("非法 Base64 字符: {}", c as char)),
                };
            }
        }
        let triple = ((vals[0] as u32) << 18)
            | ((vals[1] as u32) << 12)
            | ((vals[2] as u32) << 6)
            | (vals[3] as u32);
        out.push(((triple >> 16) & 0xFF) as u8);
        if pad < 2 {
            out.push(((triple >> 8) & 0xFF) as u8);
        }
        if pad < 1 {
            out.push((triple & 0xFF) as u8);
        }
    }
    Ok(out)
}

fn encode_api_secret(api: &mut CustomApiConfig, portable: bool) -> Result<(), String> {
    if api.api_key.is_empty() {
        if api.encrypted_api_key.starts_with("dpapi:")
            && unprotect_secret_dpapi(&api.encrypted_api_key).is_err()
        {
            return Ok(());
        }
        api.encrypted_api_key.clear();
        return Ok(());
    }
    api.encrypted_api_key = if portable {
        format!("plain:{}", api.api_key)
    } else {
        protect_secret_dpapi(&api.api_key)?
    };
    Ok(())
}

fn decode_api_secret(api: &mut CustomApiConfig) {
    if !api.encrypted_api_key.is_empty() {
        if let Ok(plain) = unprotect_secret_dpapi(&api.encrypted_api_key) {
            api.api_key = plain;
        }
    }
}

pub fn key_unavailable(api: &CustomApiConfig) -> bool {
    api.api_key.is_empty()
        && api.encrypted_api_key.starts_with("dpapi:")
        && unprotect_secret_dpapi(&api.encrypted_api_key).is_err()
}

/// 原子写入配置文件（按便携/标准模式自动处理密钥加密）。
pub fn save_config(paths: &DataPaths, cfg: &AppConfig) -> Result<(), String> {
    fs::create_dir_all(&paths.data_dir).map_err(|e| format!("创建配置目录失败: {e}"))?;
    let mut to_save = cfg.clone();
    encode_api_secret(&mut to_save.translate_api, paths.portable)?;
    encode_api_secret(&mut to_save.vision_ocr_api, paths.portable)?;

    let json =
        serde_json::to_string_pretty(&to_save).map_err(|e| format!("序列化配置失败: {e}"))?;
    let tmp = paths.config_file.with_extension("json.tmp");
    fs::write(&tmp, json.as_bytes()).map_err(|e| format!("写入临时配置失败: {e}"))?;
    // 使用 Windows 原生 MoveFileExW 原子覆盖替换，杜绝先删后改导致崩溃丢配置。
    let src_w: Vec<u16> = tmp
        .to_string_lossy()
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let dst_w: Vec<u16> = paths
        .config_file
        .to_string_lossy()
        .encode_utf16()
        .chain(Some(0))
        .collect();
    unsafe {
        MoveFileExW(
            PCWSTR(src_w.as_ptr()),
            PCWSTR(dst_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
        .map_err(|e| format!("原子替换配置文件失败: {e}"))?;
    }
    Ok(())
}

/// 读取配置文件（损坏时自动备份并返回默认值，同时解密 API Key 到内存）。
pub fn load_config(paths: &DataPaths) -> AppConfig {
    let Ok(raw) = fs::read_to_string(&paths.config_file) else {
        return AppConfig::default();
    };
    match serde_json::from_str::<AppConfig>(&raw) {
        Ok(mut cfg) => {
            decode_api_secret(&mut cfg.translate_api);
            decode_api_secret(&mut cfg.vision_ocr_api);
            cfg
        }
        Err(_) => {
            let bak = paths.config_file.with_extension("json.corrupt.bak");
            let _ = fs::copy(&paths.config_file, bak);
            AppConfig::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn translation_key_defaults_for_old_configs_and_respects_custom_bindings() {
        let old: AppConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(old.hotkey_translate, "Ctrl+Alt+D");
        assert!(old.record_snapshot_visible);
        let hidden: AppConfig =
            serde_json::from_str(r#"{"record_snapshot_visible":false}"#).unwrap();
        assert!(!hidden.record_snapshot_visible);
        let custom: AppConfig = serde_json::from_str(r#"{"hotkey_translate":"Alt+F8"}"#).unwrap();
        assert_eq!(custom.hotkey_translate, "Alt+F8");
    }

    fn make_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("lumipin_test_{tag}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_base64_roundtrip() {
        for raw in [b"".as_slice(), b"f", b"fo", b"foo", b"LumiPin-Key-123!@#"] {
            let enc = base64_encode(raw);
            let dec = base64_decode(&enc).unwrap();
            assert_eq!(dec, raw);
        }
    }

    #[test]
    fn test_dpapi_secret_roundtrip() {
        let secret = "sk-lumipin-test-secret-key-987654";
        let protected = protect_secret_dpapi(secret).unwrap();
        assert!(protected.starts_with("dpapi:"));
        assert!(!protected.contains(secret));
        let restored = unprotect_secret_dpapi(&protected).unwrap();
        assert_eq!(restored, secret);
    }

    #[test]
    fn test_portable_and_standard_config_persistence() {
        let exe_dir = make_temp_dir("portable");
        let appdata = make_temp_dir("appdata");

        let std_paths = DataPaths::resolve(&exe_dir, Some(&appdata));
        assert!(!std_paths.portable);
        assert_eq!(std_paths.data_dir, appdata.join("LumiPin"));

        let mut cfg = AppConfig::default();
        cfg.translate_api.api_key = "sk-secret-standard".to_string();
        save_config(&std_paths, &cfg).unwrap();
        let raw_json = fs::read_to_string(&std_paths.config_file).unwrap();
        assert!(
            !raw_json.contains("sk-secret-standard"),
            "标准模式禁止明文落盘"
        );
        assert!(raw_json.contains("dpapi:"));
        let loaded = load_config(&std_paths);
        assert_eq!(loaded.translate_api.api_key, "sk-secret-standard");

        fs::write(exe_dir.join("portable.flag"), b"").unwrap();
        let port_paths = DataPaths::resolve(&exe_dir, Some(&appdata));
        assert!(port_paths.portable);
        assert_eq!(port_paths.data_dir, exe_dir.join("data"));
        let mut cfg2 = AppConfig::default();
        cfg2.translate_api.api_key = "sk-portable-key".to_string();
        save_config(&port_paths, &cfg2).unwrap();
        let loaded2 = load_config(&port_paths);
        assert_eq!(loaded2.translate_api.api_key, "sk-portable-key");

        let _ = fs::remove_dir_all(&exe_dir);
        let _ = fs::remove_dir_all(&appdata);
    }

    #[test]
    fn simultaneous_saves_are_exclusive() {
        let dir = std::env::temp_dir().join(format!(
            "LumiPin-exclusive-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|id| {
                    let dir = &dir;
                    s.spawn(move || save_new_png(dir, &[id]).unwrap())
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        for (id, path) in paths.iter().enumerate() {
            assert_eq!(fs::read(path).unwrap(), [id as u8]);
            fs::remove_file(path).unwrap();
        }
        fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn test_default_save_dir_prefers_project_captures_and_d_drive() {
        let proj_release = PathBuf::from(r"D:\Project\lumipin\target\release");
        assert_eq!(
            resolve_default_save_dir_with("", &proj_release, true),
            PathBuf::from(r"D:\Project\lumipin\captures")
        );
        let c_dir = PathBuf::from(r"C:\Apps\LumiPin");
        assert_eq!(
            resolve_default_save_dir_with("", &c_dir, true),
            PathBuf::from(r"D:\LumiPin_Captures")
        );
        assert_eq!(
            resolve_default_save_dir_with(r"D:\MyShots", &c_dir, true),
            PathBuf::from(r"D:\MyShots")
        );
    }
}
