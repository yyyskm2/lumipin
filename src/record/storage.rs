//! 每个会话独占一个暂存目录。只处理自己创建的文件，恢复时绝不扫删目录树。
use std::{
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};
use windows::{
    core::HSTRING,
    Win32::{Storage::FileSystem::*, System::Com::CoCreateGuid},
};

pub(super) fn root() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("LumiPin")
        .join("Recordings")
}

pub(super) fn reserve() -> Result<PathBuf, String> {
    let root = root();
    fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let id = unsafe { CoCreateGuid() }.map_err(|e| e.to_string())?;
    let dir = root.join(format!("session-{id:?}"));
    fs::create_dir(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join("recording.mp4"))
}
pub(super) fn available(path: &Path) -> windows::core::Result<u64> {
    let mut bytes = 0;
    unsafe {
        GetDiskFreeSpaceExW(
            &HSTRING::from(path.parent().unwrap_or(path).as_os_str()),
            Some(&mut bytes),
            None,
            None,
        )?;
    }
    Ok(bytes)
}
pub(super) fn discard(path: &Path) {
    if path.file_name() != Some("recording.mp4".as_ref()) {
        return;
    }
    if let Some(dir) = path.parent() {
        if dir.parent() != Some(root().as_path()) || !owned(dir) {
            return;
        }
        let _ = fs::remove_file(path);
        let _ = fs::remove_dir(dir);
    }
}
fn owned(dir: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    let Some(name) = dir
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix("session-"))
    else {
        return false;
    };
    name.len() == 36
        && name.chars().enumerate().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
        && fs::symlink_metadata(dir)
            .is_ok_and(|m| m.is_dir() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0)
}
pub fn pending() -> Vec<PathBuf> {
    use std::os::windows::fs::MetadataExt;
    let mut files = Vec::new();
    if let Ok(items) = fs::read_dir(root()) {
        for item in items.flatten() {
            let dir = item.path();
            if !owned(&dir) {
                continue;
            }
            let path = dir.join("recording.mp4");
            if let Ok(m) = fs::symlink_metadata(&path) {
                if !m.is_file() || m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                    continue;
                }
                if m.len() == 0 {
                    discard(&path)
                } else {
                    files.push(path)
                }
            } else {
                let _ = fs::remove_dir(dir);
            }
        }
    }
    files.sort_by_key(|p| std::cmp::Reverse(fs::metadata(p).and_then(|m| m.modified()).ok()));
    files
}

pub(super) fn default_name() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "LumiPin_{:04}{:02}{:02}_{:02}{:02}{:02}_{:03}.mp4",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}
pub(super) fn save(src: &Path, dst: &Path, overwrite: bool) -> io::Result<PathBuf> {
    let folder = dst.parent().ok_or(ErrorKind::InvalidInput)?;
    fs::create_dir_all(folder)?;
    // 暂存目录永远不能充当成片目录。
    if let Ok(staging) = root().canonicalize() {
        if folder.canonicalize()?.starts_with(staging) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "请选择暂存目录以外的位置",
            ));
        }
    }
    let temp = folder.join(format!(
        ".lumipin-{:?}.part",
        unsafe { CoCreateGuid() }.map_err(io::Error::other)?
    ));
    let mut output = fs::File::create_new(&temp)?;
    let result = (|| {
        let mut input = fs::File::open(src)?;
        let len = input.metadata()?.len();
        if len == 0 || io::copy(&mut input, &mut output)? != len {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        output.sync_all()?;
        drop(output);
        let flags = if overwrite {
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH
        } else {
            MOVEFILE_WRITE_THROUGH
        };
        unsafe {
            MoveFileExW(
                &HSTRING::from(temp.as_os_str()),
                &HSTRING::from(dst.as_os_str()),
                flags,
            )
        }
        .map_err(io::Error::other)?;
        Ok(dst.to_owned())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[test]
fn failed_publish_preserves_both_files() {
    let dir = std::env::temp_dir().join(format!(
        "lumipin-record-test-{:?}",
        unsafe { CoCreateGuid() }.unwrap()
    ));
    fs::create_dir(&dir).unwrap();
    let (src, dst) = (dir.join("源.mp4"), dir.join("成片.mp4"));
    fs::write(&src, b"source").unwrap();
    fs::write(&dst, b"prior").unwrap();
    assert!(save(&src, &dst, false).is_err());
    assert_eq!(fs::read(&src).unwrap(), b"source");
    assert_eq!(fs::read(&dst).unwrap(), b"prior");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    save(&src, &dst, true).unwrap();
    assert_eq!(fs::read(&dst).unwrap(), b"source");
    fs::remove_file(src).unwrap();
    fs::remove_file(dst).unwrap();
    fs::remove_dir(dir).unwrap();
}
