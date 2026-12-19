//! 全局热键解析、注册管理、冲突回滚与当前用户开机自启（HKCU\...\Run）。

use crate::win::to_wide_null;
use std::path::Path;
use windows::core::PCWSTR;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_SZ,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MOD_WIN, VK_ESCAPE, VK_F1, VK_F12, VK_OEM_3, VK_RETURN, VK_SNAPSHOT, VK_SPACE,
    VK_TAB,
};

const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE_NAME: &str = "LumiPin";

pub const HOTKEY_ID_RECORD: i32 = 5;
pub const HOTKEY_ID_PAUSE: i32 = 6;
pub const HOTKEY_ID_CAPTURE: i32 = 1;
pub const HOTKEY_ID_PIN: i32 = 2;
pub const HOTKEY_ID_TRANSLATE: i32 = 4;
pub const HOTKEY_ID_TOGGLE_PINS: i32 = 3;

/// 将可读热键文本（如 `"Ctrl+1"`、`"Shift+Ctrl+2"`）解析为 `(modifiers, vk)`。
pub fn parse_hotkey(spec: &str) -> Result<(u32, u32), String> {
    let mut mods: u32 = 0;
    let mut vk: Option<u32> = None;

    for raw in spec.split('+') {
        let token = raw.trim();
        if token.is_empty() {
            continue;
        }
        match token.to_ascii_lowercase().as_str() {
            "alt" => mods |= MOD_ALT.0,
            "ctrl" | "control" => mods |= MOD_CONTROL.0,
            "shift" => mods |= MOD_SHIFT.0,
            "win" | "super" | "meta" => mods |= MOD_WIN.0,
            other => {
                if vk.is_some() {
                    return Err(format!("热键包含多个主键: {spec}"));
                }
                vk = Some(parse_vk(other)?);
            }
        }
    }

    let key = vk.ok_or_else(|| format!("热键缺少主键: {spec}"))?;
    let is_single_allowed =
        key == VK_SNAPSHOT.0 as u32 || (VK_F1.0 as u32..=VK_F12.0 as u32).contains(&key);
    if mods == 0 && !is_single_allowed {
        return Err("全局热键至少需要包含一个修饰键（或使用 F1–F12 / PrintScreen）".to_string());
    }
    Ok((mods | MOD_NOREPEAT.0, key))
}

fn parse_vk(key: &str) -> Result<u32, String> {
    match key {
        "space" => Ok(VK_SPACE.0 as u32),
        "tab" => Ok(VK_TAB.0 as u32),
        "enter" | "return" => Ok(VK_RETURN.0 as u32),
        "esc" | "escape" => Ok(VK_ESCAPE.0 as u32),
        "printscreen" | "prtsc" | "snapshot" => Ok(VK_SNAPSHOT.0 as u32),
        "`" | "backtick" | "tilde" => Ok(VK_OEM_3.0 as u32),
        s if s.len() == 1 => {
            let b = s.as_bytes()[0].to_ascii_uppercase();
            if b.is_ascii_uppercase() || b.is_ascii_digit() {
                Ok(b as u32)
            } else {
                Err(format!("不支持的热键字符: {key}"))
            }
        }
        s if s.starts_with('f') => {
            let num: u32 = s[1..]
                .parse()
                .map_err(|_| format!("不支持的功能键: {key}"))?;
            if (1..=12).contains(&num) {
                Ok(VK_F1.0 as u32 + (num - 1))
            } else {
                Err(format!("不支持的功能键: {key}"))
            }
        }
        _ => Err(format!("未知热键主键: {key}")),
    }
}

/// 将 `(modifiers, vk)` 格式化为可读热键文本。
pub fn format_hotkey(modifiers: u32, vk: u32) -> String {
    let mut parts = Vec::new();
    if (modifiers & MOD_SHIFT.0) != 0 {
        parts.push("Shift".to_string());
    }
    if (modifiers & MOD_CONTROL.0) != 0 {
        parts.push("Ctrl".to_string());
    }
    if (modifiers & MOD_ALT.0) != 0 {
        parts.push("Alt".to_string());
    }
    if (modifiers & MOD_WIN.0) != 0 {
        parts.push("Win".to_string());
    }
    parts.push(format_vk(vk));
    parts.join("+")
}

fn format_vk(vk: u32) -> String {
    if vk == VK_SPACE.0 as u32 {
        "Space".to_string()
    } else if vk == VK_TAB.0 as u32 {
        "Tab".to_string()
    } else if vk == VK_RETURN.0 as u32 {
        "Enter".to_string()
    } else if vk == VK_ESCAPE.0 as u32 {
        "Esc".to_string()
    } else if vk == VK_SNAPSHOT.0 as u32 {
        "PrintScreen".to_string()
    } else if vk == VK_OEM_3.0 as u32 {
        "`".to_string()
    } else if (b'A' as u32..=b'Z' as u32).contains(&vk) || (b'0' as u32..=b'9' as u32).contains(&vk)
    {
        (vk as u8 as char).to_string()
    } else if (VK_F1.0 as u32..=VK_F12.0 as u32).contains(&vk) {
        format!("F{}", vk - VK_F1.0 as u32 + 1)
    } else {
        format!("0x{vk:X}")
    }
}

/// 为指定窗口注册全局热键；冲突时返回清晰中文提示。
pub fn register_global_hotkey(hwnd: HWND, id: i32, spec: &str) -> Result<(), String> {
    let (mods, vk) = parse_hotkey(spec)?;
    unsafe {
        let _ = UnregisterHotKey(hwnd, id);
        RegisterHotKey(hwnd, id, HOT_KEY_MODIFIERS(mods), vk).map_err(|_| {
            format!("全局热键 {spec} 注册失败（可能已被 PixPin 或其他软件占用），可在设置中更换")
        })
    }
}

/// 事务性切换热键：若新热键注册失败则自动尝试恢复旧热键。
pub fn apply_hotkey_change_with<F>(
    old_spec: &str,
    new_spec: &str,
    mut register_fn: F,
) -> Result<String, (String, String)>
where
    F: FnMut(&str) -> Result<(), String>,
{
    match register_fn(new_spec) {
        Ok(()) => Ok(new_spec.to_string()),
        Err(err) => {
            let _ = register_fn(old_spec);
            Err((old_spec.to_string(), err))
        }
    }
}

/// 先校验整组并释放所有变更项，允许多项互换。
pub fn apply_hotkeys(
    old: [&str; 4],
    new: [&str; 4],
    mut apply: impl FnMut(i32, Option<&str>) -> Result<(), String>,
) -> Result<(), String> {
    change_keys(&old, &new, &mut apply)
}

pub fn change_keys(
    old: &[&str],
    new: &[&str],
    mut apply: impl FnMut(i32, Option<&str>) -> Result<(), String>,
) -> Result<(), String> {
    let all = [
        HOTKEY_ID_CAPTURE,
        HOTKEY_ID_PIN,
        HOTKEY_ID_TOGGLE_PINS,
        HOTKEY_ID_TRANSLATE,
        HOTKEY_ID_RECORD,
        HOTKEY_ID_PAUSE,
    ];
    if old.len() != new.len() || new.len() > all.len() {
        return Err("热键配置项数量不符".into());
    }
    let ids = &all[..new.len()];
    let parsed = new
        .iter()
        .map(|s| {
            if s.is_empty() {
                Ok(None)
            } else {
                parse_hotkey(s).map(Some)
            }
        })
        .collect::<Result<Vec<_>, String>>()?;
    let mut changed = Vec::new();
    for i in 0..ids.len() {
        if parsed[i].is_some() && parsed[..i].contains(&parsed[i]) {
            return Err(format!("热键重复 {}", new[i]));
        }
        if old[i] != new[i] {
            changed.push(i);
        }
    }
    for &i in &changed {
        apply(ids[i], None)?;
    }
    for &i in &changed {
        if new[i].is_empty() {
            continue;
        }
        if let Err(mut err) = apply(ids[i], Some(new[i])) {
            for &j in &changed {
                let _ = apply(ids[j], None);
            }
            for &j in &changed {
                if old[j].is_empty() || ids[j] == HOTKEY_ID_PAUSE {
                    continue;
                }
                if let Err(e) = apply(ids[j], Some(old[j])) {
                    err.push_str(&format!("，恢复失败 {e}"))
                }
            }
            return Err(err);
        }
    }
    if ids.contains(&HOTKEY_ID_PAUSE) {
        apply(HOTKEY_ID_PAUSE, None)?;
    }
    Ok(())
}
#[test]
fn optional_record_keys_validate_before_registration() {
    let old = [
        "Ctrl+1",
        "Ctrl+2",
        "Ctrl+3",
        "Ctrl+Alt+D",
        "Ctrl+Alt+R",
        "Ctrl+Alt+P",
    ];
    let mut new = old;
    new[5] = "Alt+Ctrl+R";
    assert!(change_keys(&old, &new, |_, _| panic!("冲突前不应注销现有键")).is_err());
    new[5] = "Ctrl+Alt+F9";
    new[4] = "";
    let mut calls = Vec::new();
    change_keys(&old, &new, |id, spec| {
        calls.push((id, spec.is_some()));
        Ok(())
    })
    .unwrap();
    assert_eq!(
        calls,
        vec![
            (HOTKEY_ID_RECORD, false),
            (HOTKEY_ID_PAUSE, false),
            (HOTKEY_ID_PAUSE, true),
            (HOTKEY_ID_PAUSE, false)
        ]
    );
}

#[test]
fn swap_hotkeys_and_rollback() {
    let old = ["Ctrl+1", "Ctrl+2", "Ctrl+3", "Ctrl+Alt+D"];
    let mut slots = std::collections::HashMap::from([
        (HOTKEY_ID_CAPTURE, old[0].to_owned()),
        (HOTKEY_ID_PIN, old[1].to_owned()),
        (HOTKEY_ID_TOGGLE_PINS, old[2].to_owned()),
        (HOTKEY_ID_TRANSLATE, old[3].to_owned()),
    ]);
    let swapped = [old[1], old[0], old[2], old[3]];
    let mut apply = |id, spec: Option<&str>| {
        if let Some(s) = spec {
            if s == "Ctrl+9" || slots.values().any(|v| v == s) {
                return Err("占用".into());
            }
            slots.insert(id, s.to_owned());
        } else {
            slots.remove(&id);
        }
        Ok(())
    };
    apply_hotkeys(old, swapped, &mut apply).unwrap();
    assert!(apply_hotkeys(swapped, ["Ctrl+5", "Ctrl+9", old[2], old[3]], &mut apply).is_err());
    assert!(apply_hotkeys(swapped, ["Ctrl+5", "ctrl+5", old[2], old[3]], &mut apply).is_err());
    assert!(apply_hotkeys(swapped, [old[1], old[0], old[2], "Ctrl+9"], &mut apply).is_err());
    assert_eq!(slots[&HOTKEY_ID_TRANSLATE], old[3]);
    assert_eq!(slots[&HOTKEY_ID_CAPTURE], swapped[0]);
    assert_eq!(slots[&HOTKEY_ID_PIN], swapped[1]);
}

/// 注销全局热键。
pub fn unregister_global_hotkey(hwnd: HWND, id: i32) {
    unsafe {
        let _ = UnregisterHotKey(hwnd, id);
    }
}

/// 设置或取消当前用户开机自启（无需管理员权限）。
pub fn set_auto_start(enabled: bool, exe_path: &Path) -> Result<(), String> {
    let path_w = to_wide_null(RUN_KEY_PATH);
    let name_w = to_wide_null(RUN_VALUE_NAME);
    let mut hkey = HKEY::default();
    unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(path_w.as_ptr()),
            0,
            KEY_WRITE,
            &mut hkey,
        )
        .ok()
        .map_err(|e| format!("打开注册表 Run 键失败: {e}"))?;

        let result = if enabled {
            let cmd = format!("\"{}\"", exe_path.display());
            let cmd_w = to_wide_null(&cmd);
            let bytes = std::slice::from_raw_parts(
                cmd_w.as_ptr() as *const u8,
                cmd_w.len() * std::mem::size_of::<u16>(),
            );
            RegSetValueExW(hkey, PCWSTR(name_w.as_ptr()), 0, REG_SZ, Some(bytes))
                .ok()
                .map_err(|e| format!("写入开机自启项失败: {e}"))
        } else {
            let _ = RegDeleteValueW(hkey, PCWSTR(name_w.as_ptr()));
            Ok(())
        };

        let _ = RegCloseKey(hkey);
        result
    }
}

/// 查询当前用户开机自启是否已启用。
pub fn is_auto_start_enabled() -> bool {
    let path_w = to_wide_null(RUN_KEY_PATH);
    let name_w = to_wide_null(RUN_VALUE_NAME);
    let mut hkey = HKEY::default();
    unsafe {
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(path_w.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let exists =
            RegQueryValueExW(hkey, PCWSTR(name_w.as_ptr()), None, None, None, None).is_ok();
        let _ = RegCloseKey(hkey);
        exists
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, VK_F1, VK_SNAPSHOT,
    };

    #[test]
    fn test_parse_pixpin_default_hotkeys() {
        let (m1, vk1) = parse_hotkey("Ctrl+1").unwrap();
        assert_eq!(m1, MOD_CONTROL.0 | MOD_NOREPEAT.0);
        assert_eq!(vk1, b'1' as u32);
        assert_eq!(format_hotkey(m1, vk1), "Ctrl+1");

        let (m2, vk2) = parse_hotkey("Shift+Ctrl+2").unwrap();
        assert_eq!(m2, MOD_SHIFT.0 | MOD_CONTROL.0 | MOD_NOREPEAT.0);
        assert_eq!(vk2, b'2' as u32);
        assert_eq!(format_hotkey(m2, vk2), "Shift+Ctrl+2");

        let (m3, vk3) = parse_hotkey("F1").unwrap();
        assert_eq!(m3, MOD_NOREPEAT.0);
        assert_eq!(vk3, VK_F1.0 as u32);

        let (_, vk4) = parse_hotkey("PrintScreen").unwrap();
        assert_eq!(vk4, VK_SNAPSHOT.0 as u32);

        assert!(parse_hotkey("A").is_err(), "普通单键缺少修饰键必须拒绝");
    }

    #[test]
    fn test_hotkey_conflict_rollback() {
        let mut calls = Vec::new();
        let res = apply_hotkey_change_with("Ctrl+1", "Ctrl+2", |s| {
            calls.push(s.to_string());
            if s == "Ctrl+2" {
                Err("冲突".to_string())
            } else {
                Ok(())
            }
        });
        assert_eq!(res, Err(("Ctrl+1".to_string(), "冲突".to_string())));
        assert_eq!(calls, vec!["Ctrl+2", "Ctrl+1"]);
    }
}
